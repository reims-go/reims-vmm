//! Windows Hypervisor Platform (WHP) x86_64 Linux VM runner.

use std::collections::HashSet;
use std::ffi::c_void;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::{
    ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetConsoleMode,
};
use windows_sys::Win32::System::Hypervisor::*;

use crate::boot::{
    BootLayout, CODE64_SELECTOR, DATA_SELECTOR, HIGH_RAM_START, MMIO_HOLE_START, load_linux,
};
use crate::devices::ioapic::IoApic;
use crate::devices::serial::{COM1_IRQ, Serial16550};
use crate::devices::{DeviceBus, GuestAction};
use crate::memory::GuestMemory;

/// Exit codes / reasons reported by `run_linux_vm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmExitReason {
    PowerOff,
    Reboot,
    Halted,
    UserEscape,
    Timeout,
    ExpectedMatched,
}

/// Scripted input action: wait `delay`, then inject `bytes` into COM1 RX.
#[derive(Debug, Clone)]
pub struct ScriptedInput {
    pub after_expect: Option<String>,
    pub delay: Duration,
    pub bytes: Vec<u8>,
}

/// Configuration for booting a Linux guest.
pub struct LinuxVmConfig {
    pub bzimage: Vec<u8>,
    pub initrd: Option<Vec<u8>>,
    pub cmdline: String,
    pub memory_mib: usize,
    pub timeout: Option<Duration>,
    pub expect: Option<String>,
    pub scripted_inputs: Vec<ScriptedInput>,
    pub interactive: bool,
    pub verbose: bool,
}

/// Summary returned after the VM stops cleanly.
#[derive(Debug)]
pub struct VmRunReport {
    pub reason: VmExitReason,
    pub elapsed: Duration,
    pub exit_count: u64,
    pub captured_output: String,
}

fn check_hr(op: &str, hr: i32) -> Result<(), String> {
    if hr < 0 {
        Err(format!("{op} failed HRESULT=0x{hr:08x}"))
    } else {
        Ok(())
    }
}

/// Owned handle to a WHP partition + mapped memory + vCPU 0 + WinHvEmulation handle.
struct WhpPartition {
    handle: WHV_PARTITION_HANDLE,
    emulator: *mut c_void,
    memory: Option<GuestMemory>,
    mapped_low: u64,
    mapped_high: u64,
    vcpu_created: bool,
}

impl WhpPartition {
    fn create() -> Result<Self, String> {
        let mut handle = 0;
        // SAFETY: WHP writes a valid partition handle on success.
        check_hr("WHvCreatePartition", unsafe {
            WHvCreatePartition(&mut handle)
        })?;
        Ok(Self {
            handle,
            emulator: std::ptr::null_mut(),
            memory: None,
            mapped_low: 0,
            mapped_high: 0,
            vcpu_created: false,
        })
    }

    fn setup(&mut self, memory: GuestMemory, layout: &BootLayout) -> Result<(), String> {
        let h = self.handle;
        let vcpu_count = 1u32;
        let apic_mode = WHvX64LocalApicEmulationModeXApic;
        // Bit 0: X64CpuidExit | Bit 1: X64MsrExit
        let extended_exits = WHV_EXTENDED_VM_EXITS {
            AsUINT64: (1 << 0) | (1 << 1),
        };
        let cpuid_exits: [u32; 8] = [
            0x0000_0001,
            0x0000_0006,
            0x0000_0007,
            0x0000_000A,
            0x0000_000B,
            0x0000_001F,
            0x4000_0000,
            0x4000_0001,
        ];

        // SAFETY: All property buffers match their documented WHP types and sizes.
        unsafe {
            check_hr(
                "set processor count",
                WHvSetPartitionProperty(
                    h,
                    WHvPartitionPropertyCodeProcessorCount,
                    (&raw const vcpu_count).cast(),
                    size_of_val(&vcpu_count) as u32,
                ),
            )?;
            check_hr(
                "enable xAPIC",
                WHvSetPartitionProperty(
                    h,
                    WHvPartitionPropertyCodeLocalApicEmulationMode,
                    (&raw const apic_mode).cast(),
                    size_of_val(&apic_mode) as u32,
                ),
            )?;
            check_hr(
                "set extended vm exits",
                WHvSetPartitionProperty(
                    h,
                    WHvPartitionPropertyCodeExtendedVmExits,
                    (&raw const extended_exits).cast(),
                    size_of_val(&extended_exits) as u32,
                ),
            )?;
            check_hr(
                "set cpuid exit list",
                WHvSetPartitionProperty(
                    h,
                    WHvPartitionPropertyCodeCpuidExitList,
                    cpuid_exits.as_ptr().cast(),
                    size_of_val(&cpuid_exits) as u32,
                ),
            )?;
            check_hr("WHvSetupPartition", WHvSetupPartition(h))?;
        }

        // Map guest memory (splitting around 3 GiB MMIO hole if RAM > 3 GiB).
        let total = memory.size() as u64;
        let low_size = total.min(MMIO_HOLE_START);
        let high_size = total.saturating_sub(MMIO_HOLE_START);
        let base_ptr = memory.as_ptr();
        self.memory = Some(memory);

        let flags = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute;
        // SAFETY: `self.memory` stays alive and pinned until unmapped in `close`/`Drop`.
        unsafe {
            check_hr(
                "map low RAM",
                WHvMapGpaRange(h, base_ptr.cast(), 0, low_size, flags),
            )?;
            self.mapped_low = low_size;

            if high_size > 0 {
                let high_ptr = base_ptr.add(MMIO_HOLE_START as usize);
                check_hr(
                    "map high RAM",
                    WHvMapGpaRange(h, high_ptr.cast(), HIGH_RAM_START, high_size, flags),
                )?;
                self.mapped_high = high_size;
            }

            check_hr("create vCPU 0", WHvCreateVirtualProcessor(h, 0, 0))?;
            self.vcpu_created = true;
        }

        // Create WinHvEmulation instance for x86_64 I/O and MMIO instruction decoding.
        let callbacks = WHV_EMULATOR_CALLBACKS {
            Size: size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
            Reserved: 0,
            WHvEmulatorIoPortCallback: Some(emu_io_port_cb),
            WHvEmulatorMemoryCallback: Some(emu_memory_cb),
            WHvEmulatorGetVirtualProcessorRegisters: Some(emu_get_regs_cb),
            WHvEmulatorSetVirtualProcessorRegisters: Some(emu_set_regs_cb),
            WHvEmulatorTranslateGvaPage: Some(emu_translate_gva_cb),
        };
        let mut emulator = std::ptr::null_mut();
        // SAFETY: `callbacks` has valid Size and function pointers.
        check_hr("WHvEmulatorCreateEmulator", unsafe {
            WHvEmulatorCreateEmulator(&callbacks, &mut emulator)
        })?;
        self.emulator = emulator;

        self.init_vcpu_long_mode(layout)?;
        Ok(())
    }

    fn init_vcpu_long_mode(&self, layout: &BootLayout) -> Result<(), String> {
        let code64 = WHV_X64_SEGMENT_REGISTER {
            Base: 0,
            Limit: 0xFFFF_FFFF,
            Selector: CODE64_SELECTOR,
            // Type=0xB (exec/read/accessed), S=1, DPL=0, P=1, L=1, D=0, G=1
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: 0xA09B },
        };
        let data = WHV_X64_SEGMENT_REGISTER {
            Base: 0,
            Limit: 0xFFFF_FFFF,
            Selector: DATA_SELECTOR,
            // Type=0x3 (read/write/accessed), S=1, DPL=0, P=1, D/B=1, G=1
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: 0xC093 },
        };
        let tr = WHV_X64_SEGMENT_REGISTER {
            Base: 0,
            Limit: 0xFFFF,
            Selector: 0,
            // 64-bit Busy TSS (Type=0xB, S=0, P=1)
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: 0x008B },
        };
        let gdtr = WHV_X64_TABLE_REGISTER {
            Pad: [0; 3],
            Limit: layout.gdt_limit,
            Base: layout.gdt_gpa,
        };

        let names = [
            WHvX64RegisterCr0,
            WHvX64RegisterCr3,
            WHvX64RegisterCr4,
            WHvX64RegisterEfer,
            WHvX64RegisterGdtr,
            WHvX64RegisterCs,
            WHvX64RegisterDs,
            WHvX64RegisterEs,
            WHvX64RegisterFs,
            WHvX64RegisterGs,
            WHvX64RegisterSs,
            WHvX64RegisterTr,
            WHvX64RegisterRip,
            WHvX64RegisterRsp,
            WHvX64RegisterRsi,
            WHvX64RegisterRflags,
        ];
        let values = [
            // CR0: PE | MP | ET | NE | WP | PG
            WHV_REGISTER_VALUE { Reg64: 0x8005_0033 },
            WHV_REGISTER_VALUE {
                Reg64: layout.pml4_gpa,
            },
            // CR4: PAE
            WHV_REGISTER_VALUE { Reg64: 0x0000_0020 },
            // EFER: LME | LMA
            WHV_REGISTER_VALUE { Reg64: 0x0000_0500 },
            WHV_REGISTER_VALUE { Table: gdtr },
            WHV_REGISTER_VALUE { Segment: code64 },
            WHV_REGISTER_VALUE { Segment: data },
            WHV_REGISTER_VALUE { Segment: data },
            WHV_REGISTER_VALUE { Segment: data },
            WHV_REGISTER_VALUE { Segment: data },
            WHV_REGISTER_VALUE { Segment: data },
            WHV_REGISTER_VALUE { Segment: tr },
            WHV_REGISTER_VALUE {
                Reg64: layout.entry_rip,
            },
            WHV_REGISTER_VALUE {
                Reg64: layout.stack_gpa,
            },
            WHV_REGISTER_VALUE {
                Reg64: layout.boot_params_gpa,
            },
            // RFLAGS: reserved bit 1 set, IF=0
            WHV_REGISTER_VALUE { Reg64: 0x2 },
        ];
        self.set_registers(&names, &values)
    }

    fn set_registers(
        &self,
        names: &[WHV_REGISTER_NAME],
        values: &[WHV_REGISTER_VALUE],
    ) -> Result<(), String> {
        debug_assert_eq!(names.len(), values.len());
        // SAFETY: `names` and `values` have identical lengths and vCPU 0 exists.
        check_hr("WHvSetVirtualProcessorRegisters", unsafe {
            WHvSetVirtualProcessorRegisters(
                self.handle,
                0,
                names.as_ptr(),
                names.len() as u32,
                values.as_ptr(),
            )
        })
    }

    fn get_registers(
        &self,
        names: &[WHV_REGISTER_NAME],
        values: &mut [WHV_REGISTER_VALUE],
    ) -> Result<(), String> {
        debug_assert_eq!(names.len(), values.len());
        // SAFETY: `names` and `values` have identical lengths and vCPU 0 exists.
        check_hr("WHvGetVirtualProcessorRegisters", unsafe {
            WHvGetVirtualProcessorRegisters(
                self.handle,
                0,
                names.as_ptr(),
                names.len() as u32,
                values.as_mut_ptr(),
            )
        })
    }

    fn dump_vcpu_state(&self) -> String {
        let names = [
            WHvX64RegisterRip,
            WHvX64RegisterRsp,
            WHvX64RegisterRflags,
            WHvX64RegisterCr0,
            WHvX64RegisterCr2,
            WHvX64RegisterCr3,
            WHvX64RegisterCr4,
            WHvX64RegisterEfer,
            WHvX64RegisterRax,
            WHvX64RegisterRbx,
            WHvX64RegisterRcx,
            WHvX64RegisterRdx,
            WHvX64RegisterRsi,
            WHvX64RegisterRdi,
        ];
        let mut vals = [WHV_REGISTER_VALUE::default(); 14];
        if let Err(e) = self.get_registers(&names, &mut vals) {
            return format!("<failed to read registers: {e}>");
        }
        // SAFETY: All queried registers are 64-bit general/control registers.
        unsafe {
            format!(
                "RIP={:#x} RSP={:#x} RFLAGS={:#x} CR0={:#x} CR2={:#x} CR3={:#x} CR4={:#x} EFER={:#x} \
                 RAX={:#x} RBX={:#x} RCX={:#x} RDX={:#x} RSI={:#x} RDI={:#x}",
                vals[0].Reg64,
                vals[1].Reg64,
                vals[2].Reg64,
                vals[3].Reg64,
                vals[4].Reg64,
                vals[5].Reg64,
                vals[6].Reg64,
                vals[7].Reg64,
                vals[8].Reg64,
                vals[9].Reg64,
                vals[10].Reg64,
                vals[11].Reg64,
                vals[12].Reg64,
                vals[13].Reg64,
            )
        }
    }

    fn close(&mut self) -> Result<(), String> {
        // SAFETY: vCPU is no longer running. Destroy emulator, vCPU, mappings, then partition.
        unsafe {
            if !self.emulator.is_null() {
                check_hr(
                    "WHvEmulatorDestroyEmulator",
                    WHvEmulatorDestroyEmulator(self.emulator),
                )?;
                self.emulator = std::ptr::null_mut();
            }
            if self.vcpu_created {
                check_hr("delete vCPU 0", WHvDeleteVirtualProcessor(self.handle, 0))?;
                self.vcpu_created = false;
            }
            if self.mapped_high > 0 {
                check_hr(
                    "unmap high RAM",
                    WHvUnmapGpaRange(self.handle, HIGH_RAM_START, self.mapped_high),
                )?;
                self.mapped_high = 0;
            }
            if self.mapped_low > 0 {
                check_hr(
                    "unmap low RAM",
                    WHvUnmapGpaRange(self.handle, 0, self.mapped_low),
                )?;
                self.mapped_low = 0;
            }
            if self.handle != 0 {
                check_hr("delete partition", WHvDeletePartition(self.handle))?;
                self.handle = 0;
            }
        }
        Ok(())
    }
}

impl Drop for WhpPartition {
    fn drop(&mut self) {
        if let Err(err) = self.close() {
            eprintln!("reims-vmm cleanup error: {err}");
            if self.mapped_low > 0 || self.mapped_high > 0 {
                // Never free backing memory while WHP still holds a live GPA mapping.
                std::mem::forget(self.memory.take());
            }
        }
    }
}

/// Context passed into `WinHvEmulation` callbacks for the active vCPU exit.
struct EmuContext<'a> {
    partition: WHV_PARTITION_HANDLE,
    vp_index: u32,
    bus: &'a mut DeviceBus,
}

unsafe extern "system" fn emu_io_port_cb(
    context: *const c_void,
    io_access: *mut WHV_EMULATOR_IO_ACCESS_INFO,
) -> i32 {
    // SAFETY: `context` points to a valid `EmuContext` for the duration of `TryIoEmulation`.
    let ctx = unsafe { &mut *(context as *mut EmuContext<'_>) };
    let access = unsafe { &mut *io_access };
    if access.Direction == 0 {
        access.Data = ctx.bus.io_read(access.Port, access.AccessSize);
    } else {
        ctx.bus
            .io_write(access.Port, access.AccessSize, access.Data);
    }
    0 // S_OK
}

unsafe extern "system" fn emu_memory_cb(
    context: *const c_void,
    mem_access: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO,
) -> i32 {
    // SAFETY: `context` points to a valid `EmuContext` for the duration of `TryMmioEmulation`.
    let ctx = unsafe { &mut *(context as *mut EmuContext<'_>) };
    let access = unsafe { &mut *mem_access };
    let size = access.AccessSize.min(8);
    if access.Direction == 0 {
        let val = ctx.bus.mmio_read(access.GpaAddress, size);
        let bytes = val.to_le_bytes();
        access.Data[..usize::from(size)].copy_from_slice(&bytes[..usize::from(size)]);
    } else {
        let mut bytes = [0u8; 8];
        bytes[..usize::from(size)].copy_from_slice(&access.Data[..usize::from(size)]);
        ctx.bus
            .mmio_write(access.GpaAddress, size, u64::from_le_bytes(bytes));
    }
    0 // S_OK
}

unsafe extern "system" fn emu_get_regs_cb(
    context: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *mut WHV_REGISTER_VALUE,
) -> i32 {
    let ctx = unsafe { &*(context as *const EmuContext<'_>) };
    unsafe { WHvGetVirtualProcessorRegisters(ctx.partition, ctx.vp_index, names, count, values) }
}

unsafe extern "system" fn emu_set_regs_cb(
    context: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *const WHV_REGISTER_VALUE,
) -> i32 {
    let ctx = unsafe { &*(context as *const EmuContext<'_>) };
    unsafe { WHvSetVirtualProcessorRegisters(ctx.partition, ctx.vp_index, names, count, values) }
}

unsafe extern "system" fn emu_translate_gva_cb(
    context: *const c_void,
    gva: u64,
    flags: WHV_TRANSLATE_GVA_FLAGS,
    result_code: *mut WHV_TRANSLATE_GVA_RESULT_CODE,
    gpa: *mut u64,
) -> i32 {
    let ctx = unsafe { &*(context as *const EmuContext<'_>) };
    let mut res = WHV_TRANSLATE_GVA_RESULT::default();
    let hr = unsafe { WHvTranslateGva(ctx.partition, ctx.vp_index, gva, flags, &mut res, gpa) };
    if hr >= 0 && !result_code.is_null() {
        unsafe { *result_code = res.ResultCode };
    }
    hr
}

fn inject_whp_interrupt(
    partition: WHV_PARTITION_HANDLE,
    dest_apic_id: u32,
    vector: u8,
    is_logical: bool,
    is_level: bool,
) {
    let dest_mode = if is_logical {
        WHvX64InterruptDestinationModeLogical
    } else {
        WHvX64InterruptDestinationModePhysical
    };
    let trigger_mode = if is_level {
        WHvX64InterruptTriggerModeLevel
    } else {
        WHvX64InterruptTriggerModeEdge
    };
    let bitfield = (WHvX64InterruptTypeFixed as u64 & 0xFF)
        | ((dest_mode as u64 & 0x0F) << 8)
        | ((trigger_mode as u64 & 0x0F) << 12);
    let ctrl = WHV_INTERRUPT_CONTROL {
        _bitfield: bitfield,
        Destination: dest_apic_id,
        Vector: u32::from(vector),
    };
    // SAFETY: `partition` is valid while interrupt threads are joined before `close()`.
    let _ = unsafe { WHvRequestInterrupt(partition, &ctrl, size_of_val(&ctrl) as u32) };
}

fn instruction_len(vp: &WHV_VP_EXIT_CONTEXT, fallback: u64) -> u64 {
    let len = u64::from(vp._bitfield & 0x0F);
    if len == 0 { fallback } else { len }
}

fn handle_cpuid(
    partition: &WhpPartition,
    vp: &WHV_VP_EXIT_CONTEXT,
    cpuid: &WHV_X64_CPUID_ACCESS_CONTEXT,
) -> Result<(), String> {
    let leaf = cpuid.Rax as u32;
    let subleaf = cpuid.Rcx as u32;
    let mut eax = cpuid.DefaultResultRax as u32;
    let mut ebx = cpuid.DefaultResultRbx as u32;
    let mut ecx = cpuid.DefaultResultRcx as u32;
    let mut edx = cpuid.DefaultResultRdx as u32;

    match leaf {
        0x0000_0001 => {
            // Single vCPU: APIC ID 0, logical count 1
            ebx = (ebx & 0x0000_FFFF) | (1 << 16);
            // Clear VMX(5), SMX(6), EST(7), TM2(8), PDCM(15), DCA(18), x2APIC(21), TSC-Deadline(24).
            // Set Hypervisor Present(31).
            let clear_ecx: u32 = (1 << 5)
                | (1 << 6)
                | (1 << 7)
                | (1 << 8)
                | (1 << 15)
                | (1 << 18)
                | (1 << 21)
                | (1 << 24);
            ecx = (ecx & !clear_ecx) | (1 << 31);
            // Ensure APIC(9) set; clear ACPI thermal(22), HTT(28), TM(29), PBE(31).
            let clear_edx: u32 = (1 << 22) | (1 << 28) | (1 << 29) | (1 << 31);
            edx = (edx & !clear_edx) | (1 << 9);
        }
        0x0000_0006 => {
            // Advertise ARAT (bit 2: Always Running APIC Timer), disable thermal/HWP MSRs.
            eax = 1 << 2;
            ebx = 0;
            ecx = 0;
            edx = 0;
        }
        0x0000_0007 => {
            if subleaf == 0 {
                // Clear SGX(2), HLE(4), RTM(11), PQM(12), MPX(14), PQE(15), INTEL_PT(25)
                ebx &= !((1 << 2)
                    | (1 << 4)
                    | (1 << 11)
                    | (1 << 12)
                    | (1 << 14)
                    | (1 << 15)
                    | (1 << 25));
                // Clear Hybrid(15), ARCH_CAPABILITIES(29), CORE_CAPABILITIES(30)
                edx &= !((1 << 15) | (1 << 29) | (1 << 30));
            }
        }
        0x0000_000A | 0x0000_000B | 0x0000_001F => {
            // No PMU counters; no multi-core extended topology leaves.
            eax = 0;
            ebx = 0;
            ecx = 0;
            edx = 0;
        }
        0x4000_0000 => {
            // Custom hypervisor signature so Linux doesn't probe Hyper-V VMBus/SynIC or KVM MSRs.
            eax = 0x4000_0000;
            ebx = u32::from_le_bytes(*b"Reim");
            ecx = u32::from_le_bytes(*b"sVMM");
            edx = 0;
        }
        0x4000_0001 => {
            eax = 0;
            ebx = 0;
            ecx = 0;
            edx = 0;
        }
        _ => {}
    }

    let next_rip = vp.Rip.wrapping_add(instruction_len(vp, 2));
    partition.set_registers(
        &[
            WHvX64RegisterRax,
            WHvX64RegisterRbx,
            WHvX64RegisterRcx,
            WHvX64RegisterRdx,
            WHvX64RegisterRip,
        ],
        &[
            WHV_REGISTER_VALUE {
                Reg64: u64::from(eax),
            },
            WHV_REGISTER_VALUE {
                Reg64: u64::from(ebx),
            },
            WHV_REGISTER_VALUE {
                Reg64: u64::from(ecx),
            },
            WHV_REGISTER_VALUE {
                Reg64: u64::from(edx),
            },
            WHV_REGISTER_VALUE { Reg64: next_rip },
        ],
    )
}

fn handle_msr(
    partition: &WhpPartition,
    vp: &WHV_VP_EXIT_CONTEXT,
    msr: &WHV_X64_MSR_ACCESS_CONTEXT,
    seen_msrs: &mut HashSet<u32>,
    verbose: bool,
) -> Result<(), String> {
    // SAFETY: Accessing the raw 32-bit view of WHV_X64_MSR_ACCESS_INFO.
    let is_write = unsafe { (msr.AccessInfo.AsUINT32 & 1) != 0 };
    if verbose && seen_msrs.insert(msr.MsrNumber) {
        eprintln!(
            "[reims-vmm] unhandled MSR {:#x} ({})",
            msr.MsrNumber,
            if is_write { "write" } else { "read" }
        );
    }
    let next_rip = vp.Rip.wrapping_add(instruction_len(vp, 2));
    if is_write {
        partition.set_registers(
            &[WHvX64RegisterRip],
            &[WHV_REGISTER_VALUE { Reg64: next_rip }],
        )
    } else {
        partition.set_registers(
            &[WHvX64RegisterRax, WHvX64RegisterRdx, WHvX64RegisterRip],
            &[
                WHV_REGISTER_VALUE { Reg64: 0 },
                WHV_REGISTER_VALUE { Reg64: 0 },
                WHV_REGISTER_VALUE { Reg64: next_rip },
            ],
        )
    }
}

/// RAII guard switching Windows console into raw/VT mode for interactive serial sessions
/// and restoring original console modes unconditionally on Drop.
struct ConsoleGuard {
    in_handle: HANDLE,
    in_mode: Option<u32>,
    out_handle: HANDLE,
    out_mode: Option<u32>,
}

impl ConsoleGuard {
    fn enter_raw() -> Self {
        let mut guard = Self {
            in_handle: INVALID_HANDLE_VALUE,
            in_mode: None,
            out_handle: INVALID_HANDLE_VALUE,
            out_mode: None,
        };
        unsafe {
            let h_in = GetStdHandle(STD_INPUT_HANDLE);
            if !h_in.is_null() && h_in != INVALID_HANDLE_VALUE {
                let mut mode = 0u32;
                if GetConsoleMode(h_in, &mut mode) != 0 {
                    guard.in_handle = h_in;
                    guard.in_mode = Some(mode);
                    let raw = (mode
                        & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                        | ENABLE_VIRTUAL_TERMINAL_INPUT;
                    let _ = SetConsoleMode(h_in, raw);
                }
            }
            let h_out = GetStdHandle(STD_OUTPUT_HANDLE);
            if !h_out.is_null() && h_out != INVALID_HANDLE_VALUE {
                let mut mode = 0u32;
                if GetConsoleMode(h_out, &mut mode) != 0 {
                    guard.out_handle = h_out;
                    guard.out_mode = Some(mode);
                    let _ = SetConsoleMode(h_out, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
                }
            }
        }
        guard
    }
}

impl Drop for ConsoleGuard {
    fn drop(&mut self) {
        unsafe {
            if let Some(mode) = self.in_mode {
                let _ = SetConsoleMode(self.in_handle, mode);
            }
            if let Some(mode) = self.out_mode {
                let _ = SetConsoleMode(self.out_handle, mode);
            }
        }
    }
}

/// Boots a Linux kernel + optional initrd on WHP and drives its serial console until exit.
pub fn run_linux_vm(config: LinuxVmConfig) -> Result<VmRunReport, String> {
    let mem_bytes = config
        .memory_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| "memory_mib overflow".to_owned())?;
    let mut mem = GuestMemory::new(mem_bytes)?;
    let layout = load_linux(
        &mut mem,
        &config.bzimage,
        config.initrd.as_deref(),
        &config.cmdline,
        1,
    )?;

    if config.verbose {
        eprintln!(
            "[reims-vmm] boot layout: proto={:#06x} entry={:#x} kernel={:#x} ({} B) \
             initrd={:#x} ({} B) rsdp={:#x} ram={} MiB",
            layout.protocol_version,
            layout.entry_rip,
            layout.kernel_gpa,
            layout.kernel_payload_len,
            layout.initrd_gpa,
            layout.initrd_len,
            layout.rsdp_gpa,
            config.memory_mib
        );
    }

    let mut partition = WhpPartition::create()?;
    partition.setup(mem, &layout)?;

    let partition_handle = partition.handle;
    let stop_flag = Arc::new(AtomicBool::new(false));
    let exit_reason = Arc::new(Mutex::new(None::<VmExitReason>));
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let expect_pattern = config.expect.clone();

    let captured_tx = Arc::clone(&captured);
    let stop_tx = Arc::clone(&stop_flag);
    let reason_tx = Arc::clone(&exit_reason);
    let serial = Arc::new(Mutex::new(Serial16550::new(Box::new(move |bytes| {
        let _ = io::stdout().write_all(bytes);
        let _ = io::stdout().flush();

        let mut buf = captured_tx.lock().unwrap();
        buf.extend_from_slice(bytes);
        if let Some(ref needle) = expect_pattern
            && String::from_utf8_lossy(&buf).contains(needle.as_str())
            && !stop_tx.swap(true, Ordering::SeqCst)
        {
            *reason_tx.lock().unwrap() = Some(VmExitReason::ExpectedMatched);
            // SAFETY: Canceling a running vCPU from any thread is supported by WHP.
            unsafe {
                let _ = WHvCancelRunVirtualProcessor(partition_handle, 0, 0);
            }
        }
    }))));

    let ioapic = Arc::new(Mutex::new(IoApic::new(Arc::new(
        move |dest, vec, logical, level| {
            inject_whp_interrupt(partition_handle, dest, vec, logical, level);
        },
    ))));

    let mut bus = DeviceBus::new(Arc::clone(&serial), Arc::clone(&ioapic));
    let _console_guard = if config.interactive {
        eprintln!("[reims-vmm] Interactive serial console attached (press Ctrl+] to exit).");
        Some(ConsoleGuard::enter_raw())
    } else {
        None
    };

    let start = Instant::now();
    let mut exit_count = 0u64;
    let mut seen_msrs = HashSet::new();

    // Run helper threads inside `std::thread::scope` so every thread terminates before
    // `partition` is closed/dropped.
    let vcpu_result: Result<(), String> = std::thread::scope(|scope| {
        // 1. Timeout watchdog thread (if configured).
        if let Some(limit) = config.timeout {
            let stop_w = Arc::clone(&stop_flag);
            let reason_w = Arc::clone(&exit_reason);
            scope.spawn(move || {
                let deadline = start + limit;
                while !stop_w.load(Ordering::SeqCst) {
                    let now = Instant::now();
                    if now >= deadline {
                        if !stop_w.swap(true, Ordering::SeqCst) {
                            *reason_w.lock().unwrap() = Some(VmExitReason::Timeout);
                        }
                        // SAFETY: WHP permits cross-thread vCPU cancellation while partition lives.
                        unsafe {
                            let _ = WHvCancelRunVirtualProcessor(partition_handle, 0, 0);
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    } else {
                        let step = (deadline - now).min(Duration::from_millis(50));
                        std::thread::sleep(step);
                    }
                }
            });
        }

        // 2. Scripted input feeder thread (for automated interactive tests).
        if !config.scripted_inputs.is_empty() {
            let stop_s = Arc::clone(&stop_flag);
            let serial_s = Arc::clone(&serial);
            let ioapic_s = Arc::clone(&ioapic);
            let captured_s = Arc::clone(&captured);
            let scripts = config.scripted_inputs.clone();
            scope.spawn(move || {
                for item in scripts {
                    if let Some(ref wait_for) = item.after_expect {
                        while !stop_s.load(Ordering::SeqCst) {
                            let matched = {
                                let buf = captured_s.lock().unwrap();
                                String::from_utf8_lossy(&buf).contains(wait_for.as_str())
                            };
                            if matched {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                    let wake = Instant::now() + item.delay;
                    while !stop_s.load(Ordering::SeqCst) && Instant::now() < wake {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    if stop_s.load(Ordering::SeqCst) {
                        break;
                    }
                    // Feed bytes one-by-one with tiny spacing so the guest UART ISR drains cleanly.
                    for &b in &item.bytes {
                        if stop_s.load(Ordering::SeqCst) {
                            break;
                        }
                        let raise = serial_s.lock().unwrap().enqueue_rx(&[b]);
                        if raise {
                            ioapic_s.lock().unwrap().assert_irq(COM1_IRQ);
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            });
        }

        // 3. Interactive stdin feeder thread (note: detached on exit if blocked on stdin read;
        //    we only spawn it inside a non-scoped thread when interactive=true, OR poll console
        //    events on Windows so it joins cleanly!).
        if config.interactive {
            let stop_in = Arc::clone(&stop_flag);
            let reason_in = Arc::clone(&exit_reason);
            let serial_in = Arc::clone(&serial);
            let ioapic_in = Arc::clone(&ioapic);
            std::thread::spawn(move || {
                let mut stdin = io::stdin();
                let mut byte = [0u8; 1];
                while !stop_in.load(Ordering::SeqCst) {
                    match stdin.read(&mut byte) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            // Ctrl+] (0x1D) detaches and stops the VM cleanly.
                            if byte[0] == 0x1D {
                                if !stop_in.swap(true, Ordering::SeqCst) {
                                    *reason_in.lock().unwrap() = Some(VmExitReason::UserEscape);
                                }
                                unsafe {
                                    let _ = WHvCancelRunVirtualProcessor(partition_handle, 0, 0);
                                }
                                break;
                            }
                            let raise = serial_in.lock().unwrap().enqueue_rx(&byte);
                            if raise {
                                ioapic_in.lock().unwrap().assert_irq(COM1_IRQ);
                            }
                        }
                    }
                }
            });
        }

        // Main vCPU 0 execution loop.
        let mut exit_ctx = WHV_RUN_VP_EXIT_CONTEXT::default();
        loop {
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            // SAFETY: Single vCPU thread owns `WHvRunVirtualProcessor` for vCPU 0.
            let hr = unsafe {
                WHvRunVirtualProcessor(
                    partition.handle,
                    0,
                    (&raw mut exit_ctx).cast(),
                    size_of_val(&exit_ctx) as u32,
                )
            };
            check_hr("WHvRunVirtualProcessor", hr)?;
            exit_count += 1;

            #[allow(non_upper_case_globals)]
            match exit_ctx.ExitReason {
                WHvRunVpExitReasonX64IoPortAccess => {
                    // SAFETY: Tag guarantees `IoPortAccess` union arm is active.
                    let io_ctx = unsafe { exit_ctx.Anonymous.IoPortAccess };
                    let mut emu_ctx = EmuContext {
                        partition: partition.handle,
                        vp_index: 0,
                        bus: &mut bus,
                    };
                    let mut status = WHV_EMULATOR_STATUS::default();
                    let hr = unsafe {
                        WHvEmulatorTryIoEmulation(
                            partition.emulator,
                            (&raw mut emu_ctx).cast(),
                            &exit_ctx.VpContext,
                            &io_ctx,
                            &mut status,
                        )
                    };
                    check_hr("WHvEmulatorTryIoEmulation", hr)?;
                    let status_bits = unsafe { status.AsUINT32 };
                    if (status_bits & 1) == 0 {
                        return Err(format!(
                            "I/O emulation failed port={:#x} status={status_bits:#x} {}",
                            io_ctx.PortNumber,
                            partition.dump_vcpu_state()
                        ));
                    }
                }
                WHvRunVpExitReasonMemoryAccess => {
                    // SAFETY: Tag guarantees `MemoryAccess` union arm is active.
                    let mem_ctx = unsafe { exit_ctx.Anonymous.MemoryAccess };
                    let mut emu_ctx = EmuContext {
                        partition: partition.handle,
                        vp_index: 0,
                        bus: &mut bus,
                    };
                    let mut status = WHV_EMULATOR_STATUS::default();
                    let hr = unsafe {
                        WHvEmulatorTryMmioEmulation(
                            partition.emulator,
                            (&raw mut emu_ctx).cast(),
                            &exit_ctx.VpContext,
                            &mem_ctx,
                            &mut status,
                        )
                    };
                    check_hr("WHvEmulatorTryMmioEmulation", hr)?;
                    let status_bits = unsafe { status.AsUINT32 };
                    if (status_bits & 1) == 0 {
                        return Err(format!(
                            "MMIO emulation failed gpa={:#x} gva={:#x} status={status_bits:#x} {}",
                            mem_ctx.Gpa,
                            mem_ctx.Gva,
                            partition.dump_vcpu_state()
                        ));
                    }
                }
                WHvRunVpExitReasonX64Cpuid => {
                    let cpuid = unsafe { exit_ctx.Anonymous.CpuidAccess };
                    handle_cpuid(&partition, &exit_ctx.VpContext, &cpuid)?;
                }
                WHvRunVpExitReasonX64MsrAccess => {
                    let msr = unsafe { exit_ctx.Anonymous.MsrAccess };
                    handle_msr(
                        &partition,
                        &exit_ctx.VpContext,
                        &msr,
                        &mut seen_msrs,
                        config.verbose,
                    )?;
                }
                WHvRunVpExitReasonX64ApicEoi => {
                    let eoi = unsafe { exit_ctx.Anonymous.ApicEoi };
                    bus.ioapic.lock().unwrap().eoi(eoi.InterruptVector as u8);
                }
                WHvRunVpExitReasonX64Halt => {
                    if !stop_flag.swap(true, Ordering::SeqCst) {
                        *exit_reason.lock().unwrap() = Some(VmExitReason::Halted);
                    }
                    break;
                }
                WHvRunVpExitReasonCanceled => {
                    break;
                }
                WHvRunVpExitReasonUnrecoverableException => {
                    return Err(format!(
                        "guest triple fault / unrecoverable exception: {}",
                        partition.dump_vcpu_state()
                    ));
                }
                WHvRunVpExitReasonInvalidVpRegisterValue => {
                    return Err(format!(
                        "invalid vCPU register state: {}",
                        partition.dump_vcpu_state()
                    ));
                }
                other => {
                    return Err(format!(
                        "unexpected VM exit reason={other:#x} {}",
                        partition.dump_vcpu_state()
                    ));
                }
            }

            match bus.action() {
                GuestAction::Continue => {}
                GuestAction::PowerOff => {
                    if !stop_flag.swap(true, Ordering::SeqCst) {
                        *exit_reason.lock().unwrap() = Some(VmExitReason::PowerOff);
                    }
                    break;
                }
                GuestAction::Reboot => {
                    if !stop_flag.swap(true, Ordering::SeqCst) {
                        *exit_reason.lock().unwrap() = Some(VmExitReason::Reboot);
                    }
                    break;
                }
            }
        }

        // Ensure helper threads exit before scope finishes and partition closes.
        stop_flag.store(true, Ordering::SeqCst);
        Ok(())
    });

    partition.close()?;
    vcpu_result?;

    let final_reason = exit_reason
        .lock()
        .unwrap()
        .clone()
        .unwrap_or(VmExitReason::Halted);
    let output = String::from_utf8_lossy(&captured.lock().unwrap()).into_owned();
    Ok(VmRunReport {
        reason: final_reason,
        elapsed: start.elapsed(),
        exit_count,
        captured_output: output,
    })
}
