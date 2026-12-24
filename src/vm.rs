//! Windows Hypervisor Platform (WHP) x86_64 SMP Linux VM runner with VirtIO-MMIO devices.

use std::collections::HashSet;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::{
    ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetNumberOfConsoleInputEvents,
    GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputA, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    SetConsoleMode,
};
use windows_sys::Win32::System::Hypervisor::*;

use crate::acpi::build_acpi_fw_cfg_blobs;
use crate::boot::{
    BootLayout, CODE64_SELECTOR, DATA_SELECTOR, HIGH_RAM_START, MMIO_HOLE_START, load_linux,
};
use crate::control::{
    self, ControlHandler, ControlSpec, DisplayInfoSnapshot, NamedPipeServer, NamedPipeStopper,
    SharedNamedPipeServer, StatusSnapshot,
};
use crate::devices::fw_cfg::FwCfg;
use crate::devices::ioapic::IoApic;
use crate::devices::pci::{PCI_ECAM_BASE, PCI_ECAM_SIZE};
use crate::devices::serial::{COM1_IRQ, Serial16550};
use crate::devices::virtio::blk::{DiskSpec, VirtioBlk};
use crate::devices::virtio::gpu::{DisplayState, GpuBackendKind, VirtioGpu};
use crate::devices::virtio::input::{InputEventQueue, VirtioInput, VirtioInputInjector};
use crate::devices::virtio::net::{VirtioNet, VirtioNetRxDeliverer};
use crate::devices::virtio::rng::VirtioRng;
use crate::devices::virtio::{VirtioDevice, VirtioSlotLayout, VirtioTransportKind};
use crate::devices::{DeviceBus, GuestAction};
use crate::memory::{GuestMemory, GuestRam};
use crate::net::{BoundPortForward, NetConfig, PreparedNetStack};

/// Maximum supported virtual CPUs.
pub const MAX_VCPUS: u8 = 8;

/// Maximum captured serial bytes retained in memory for diagnostics/scripting.
const MAX_CAPTURED_SERIAL_BYTES: usize = 4 * 1024 * 1024;

/// Exit codes / reasons reported by `run_linux_vm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmExitReason {
    PowerOff,
    Reboot,
    Halted,
    UserEscape,
    Timeout,
    ExpectedMatched,
    ForceStop,
}

impl VmExitReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PowerOff => "poweroff",
            Self::Reboot => "reboot",
            Self::Halted => "halted",
            Self::UserEscape => "escape",
            Self::Timeout => "timeout",
            Self::ExpectedMatched => "expected",
            Self::ForceStop => "force",
        }
    }
}

/// Scripted input action: wait `delay`, then inject `bytes` into COM1 RX.
#[derive(Debug, Clone)]
pub struct ScriptedInput {
    pub after_expect: Option<String>,
    pub delay: Duration,
    pub bytes: Vec<u8>,
}

/// Boot mode selected for the VM: direct Linux bzImage or UEFI firmware (OVMF).
pub enum BootSource {
    DirectLinux {
        bzimage: Vec<u8>,
        initrd: Option<Vec<u8>>,
        cmdline: String,
    },
    UefiFirmware {
        code: Vec<u8>,
        vars: Option<Vec<u8>>,
    },
}

/// Configuration for booting a Linux or UEFI guest.
pub struct LinuxVmConfig {
    pub boot: BootSource,
    pub memory_mib: usize,
    pub vcpu_count: u8,
    pub disks: Vec<DiskSpec>,
    pub cloud_init_iso: Option<Vec<u8>>,
    pub net: Option<NetConfig>,
    pub enable_rng: bool,
    pub display: Option<(u32, u32)>,
    pub gpu_backend: GpuBackendKind,
    pub window: Option<String>,
    pub screenshot_out: Option<PathBuf>,
    pub virtio_transport: VirtioTransportKind,
    pub control: Option<ControlSpec>,
    pub serial_log: Option<PathBuf>,
    pub quiet_serial: bool,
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
    pub display_frames: u64,
}

fn check_hr(op: &str, hr: i32) -> Result<(), String> {
    if hr < 0 {
        Err(format!("{op} failed HRESULT=0x{hr:08x}"))
    } else {
        Ok(())
    }
}

/// Per-vCPU `WinHvEmulation` handle (strictly owned by one vCPU thread, never shared).
struct VcpuEmulator {
    handle: *mut c_void,
}

impl VcpuEmulator {
    fn create() -> Result<Self, String> {
        let callbacks = WHV_EMULATOR_CALLBACKS {
            Size: size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
            Reserved: 0,
            WHvEmulatorIoPortCallback: Some(emu_io_port_cb),
            WHvEmulatorMemoryCallback: Some(emu_memory_cb),
            WHvEmulatorGetVirtualProcessorRegisters: Some(emu_get_regs_cb),
            WHvEmulatorSetVirtualProcessorRegisters: Some(emu_set_regs_cb),
            WHvEmulatorTranslateGvaPage: Some(emu_translate_gva_cb),
        };
        let mut handle = std::ptr::null_mut();
        // SAFETY: `callbacks` has valid Size and function pointers.
        check_hr("WHvEmulatorCreateEmulator", unsafe {
            WHvEmulatorCreateEmulator(&callbacks, &mut handle)
        })?;
        Ok(Self { handle })
    }
}

impl Drop for VcpuEmulator {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` was created by `WHvEmulatorCreateEmulator` and is owned solely
            // by this vCPU thread.
            let _ = unsafe { WHvEmulatorDestroyEmulator(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Owned handle to a WHP partition + mapped `GuestRam` + optional UEFI flash + vCPUs `0..vcpu_count`.
struct WhpPartition {
    handle: WHV_PARTITION_HANDLE,
    ram: Option<Arc<GuestRam>>,
    flash: Option<Arc<GuestRam>>,
    mapped_low: u64,
    mapped_high: u64,
    mapped_flash_gpa: u64,
    mapped_flash_size: u64,
    vcpus_created: u32,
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
            ram: None,
            flash: None,
            mapped_low: 0,
            mapped_high: 0,
            mapped_flash_gpa: 0,
            mapped_flash_size: 0,
            vcpus_created: 0,
        })
    }

    fn setup(
        &mut self,
        ram: Arc<GuestRam>,
        layout: Option<&BootLayout>,
        flash_bytes: Option<&[u8]>,
        vcpu_count: u8,
    ) -> Result<(), String> {
        let h = self.handle;
        let proc_count = u32::from(vcpu_count);
        let apic_mode = WHvX64LocalApicEmulationModeXApic;
        // Bit 0: X64CpuidExit | Bit 1: X64MsrExit
        // Note: X64ApicInitSipiExitTrap is intentionally NOT enabled so WHP's native xAPIC
        // handles INIT-SIPI-SIPI transitions for APs directly.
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
                    (&raw const proc_count).cast(),
                    size_of_val(&proc_count) as u32,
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
        let total = ram.size() as u64;
        let low_size = total.min(MMIO_HOLE_START);
        let high_size = total.saturating_sub(MMIO_HOLE_START);
        let base_ptr = ram.as_ptr();
        self.ram = Some(ram);

        let flags = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute;
        // SAFETY: `self.ram` stays alive and pinned until unmapped in `close`/`Drop`.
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

            if let Some(fw) = flash_bytes {
                let fw_len = fw.len() as u64;
                if fw_len == 0 || !fw_len.is_multiple_of(4096) || fw_len > (16 << 20) {
                    return Err(format!(
                        "UEFI firmware image size {fw_len} must be 4 KiB-aligned and <= 16 MiB"
                    ));
                }
                let fw_gpa = 0x1_0000_0000u64 - fw_len;
                let mut fw_mem = GuestMemory::new(fw.len())?;
                fw_mem.write_bytes(0, fw)?;
                let fw_ram = fw_mem.into_ram();
                let fw_ptr = fw_ram.as_ptr();
                self.flash = Some(fw_ram);
                check_hr(
                    "map UEFI firmware flash",
                    WHvMapGpaRange(h, fw_ptr.cast(), fw_gpa, fw_len, flags),
                )?;
                self.mapped_flash_gpa = fw_gpa;
                self.mapped_flash_size = fw_len;
            }

            for vp in 0..proc_count {
                check_hr(
                    &format!("create vCPU {vp}"),
                    WHvCreateVirtualProcessor(h, vp, 0),
                )?;
                self.vcpus_created = vp + 1;
            }
        }

        // WHP initializes each vCPU's LAPIC ID to `vp_index` upon creation.
        if let Some(linux_layout) = layout {
            self.init_vcpu_long_mode(0, linux_layout)?;
        } else {
            self.init_vcpu_uefi_reset(0)?;
        }
        for vp in 1..proc_count {
            self.init_ap_startup_suspend(vp)?;
        }
        Ok(())
    }

    /// Initializes BSP vCPU 0 to the standard x86 16-bit Real Mode reset vector
    /// (`CS.Base = 0xFFFF_0000`, `CS.Selector = 0xF000`, `RIP = 0xFFF0` -> `0xFFFF_FFF0`).
    fn init_vcpu_uefi_reset(&self, vp_index: u32) -> Result<(), String> {
        let cs = WHV_X64_SEGMENT_REGISTER {
            Base: 0xFFFF_0000,
            Limit: 0xFFFF,
            Selector: 0xF000,
            // Type=0xB (exec/read/accessed), S=1, DPL=0, P=1, 16-bit
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: 0x009B },
        };
        let data = WHV_X64_SEGMENT_REGISTER {
            Base: 0,
            Limit: 0xFFFF,
            Selector: 0,
            // Type=0x3 (read/write/accessed), S=1, DPL=0, P=1, 16-bit
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: 0x0093 },
        };
        let names = [
            WHvX64RegisterCr0,
            WHvX64RegisterCr3,
            WHvX64RegisterCr4,
            WHvX64RegisterEfer,
            WHvX64RegisterCs,
            WHvX64RegisterDs,
            WHvX64RegisterEs,
            WHvX64RegisterFs,
            WHvX64RegisterGs,
            WHvX64RegisterSs,
            WHvX64RegisterRip,
            WHvX64RegisterRsp,
            WHvX64RegisterRflags,
        ];
        let values = [
            WHV_REGISTER_VALUE { Reg64: 0x0000_0010 }, // CR0.ET
            WHV_REGISTER_VALUE { Reg64: 0 },
            WHV_REGISTER_VALUE { Reg64: 0 },
            WHV_REGISTER_VALUE { Reg64: 0 },
            WHV_REGISTER_VALUE { Segment: cs },
            WHV_REGISTER_VALUE { Segment: data },
            WHV_REGISTER_VALUE { Segment: data },
            WHV_REGISTER_VALUE { Segment: data },
            WHV_REGISTER_VALUE { Segment: data },
            WHV_REGISTER_VALUE { Segment: data },
            WHV_REGISTER_VALUE { Reg64: 0xFFF0 },
            WHV_REGISTER_VALUE { Reg64: 0 },
            WHV_REGISTER_VALUE { Reg64: 0x2 },
        ];
        self.set_registers(vp_index, &names, &values)
    }

    fn init_vcpu_long_mode(&self, vp_index: u32, layout: &BootLayout) -> Result<(), String> {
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
        self.set_registers(vp_index, &names, &values)
    }

    /// Places an AP vCPU into WHP Wait-for-SIPI state (`StartupSuspend = 1`, bit 0 of
    /// `WHV_INTERNAL_ACTIVITY_REGISTER`) so WHP's native xAPIC wakes it on INIT-SIPI-SIPI.
    fn init_ap_startup_suspend(&self, vp_index: u32) -> Result<(), String> {
        let activity = WHV_REGISTER_VALUE {
            InternalActivity: WHV_INTERNAL_ACTIVITY_REGISTER { AsUINT64: 1 << 0 },
        };
        self.set_registers(vp_index, &[WHvRegisterInternalActivityState], &[activity])
    }

    fn set_registers(
        &self,
        vp_index: u32,
        names: &[WHV_REGISTER_NAME],
        values: &[WHV_REGISTER_VALUE],
    ) -> Result<(), String> {
        assert_eq!(names.len(), values.len());
        // SAFETY: `names` and `values` have identical lengths and `vp_index` exists.
        check_hr("WHvSetVirtualProcessorRegisters", unsafe {
            WHvSetVirtualProcessorRegisters(
                self.handle,
                vp_index,
                names.as_ptr(),
                names.len() as u32,
                values.as_ptr(),
            )
        })
    }

    fn get_registers(
        &self,
        vp_index: u32,
        names: &[WHV_REGISTER_NAME],
        values: &mut [WHV_REGISTER_VALUE],
    ) -> Result<(), String> {
        assert_eq!(names.len(), values.len());
        // SAFETY: `names` and `values` have identical lengths and `vp_index` exists.
        check_hr("WHvGetVirtualProcessorRegisters", unsafe {
            WHvGetVirtualProcessorRegisters(
                self.handle,
                vp_index,
                names.as_ptr(),
                names.len() as u32,
                values.as_mut_ptr(),
            )
        })
    }

    fn dump_vcpu_state(&self, vp_index: u32) -> String {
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
        if let Err(e) = self.get_registers(vp_index, &names, &mut vals) {
            return format!("<vCPU {vp_index} failed to read registers: {e}>");
        }
        // SAFETY: All queried registers are 64-bit general/control registers.
        unsafe {
            format!(
                "vCPU={vp_index} RIP={:#x} RSP={:#x} RFLAGS={:#x} CR0={:#x} CR2={:#x} CR3={:#x} \
                 CR4={:#x} EFER={:#x} RAX={:#x} RBX={:#x} RCX={:#x} RDX={:#x} RSI={:#x} RDI={:#x}",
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
        // SAFETY: All vCPU threads and their emulators have already exited before `close`.
        unsafe {
            while self.vcpus_created > 0 {
                let vp = self.vcpus_created - 1;
                check_hr(
                    &format!("delete vCPU {vp}"),
                    WHvDeleteVirtualProcessor(self.handle, vp),
                )?;
                self.vcpus_created = vp;
            }
            if self.mapped_flash_size > 0 {
                check_hr(
                    "unmap UEFI flash",
                    WHvUnmapGpaRange(self.handle, self.mapped_flash_gpa, self.mapped_flash_size),
                )?;
                self.mapped_flash_size = 0;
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
                std::mem::forget(self.ram.take());
            }
        }
    }
}

/// Shared cross-thread coordination for stopping and canceling vCPUs, networking, and control plane.
struct VmControl {
    partition: WHV_PARTITION_HANDLE,
    vcpu_count: u32,
    stop: Arc<AtomicBool>,
    pipe_stopper: Option<NamedPipeStopper>,
    active_vcpus: AtomicU32,
    halted_vcpus: AtomicU32,
    exit_reason: Mutex<Option<VmExitReason>>,
    exit_count: AtomicU64,
}

impl VmControl {
    fn new(
        partition: WHV_PARTITION_HANDLE,
        vcpu_count: u32,
        pipe_stopper: Option<NamedPipeStopper>,
    ) -> Self {
        Self {
            partition,
            vcpu_count,
            stop: Arc::new(AtomicBool::new(false)),
            pipe_stopper,
            active_vcpus: AtomicU32::new(vcpu_count),
            halted_vcpus: AtomicU32::new(0),
            exit_reason: Mutex::new(None),
            exit_count: AtomicU64::new(0),
        }
    }

    fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn reason_str(&self) -> Option<&'static str> {
        self.exit_reason
            .lock()
            .unwrap()
            .as_ref()
            .map(VmExitReason::as_str)
    }

    fn request_stop(&self, reason: VmExitReason) {
        {
            let mut guard = self.exit_reason.lock().unwrap();
            if guard.is_none() {
                *guard = Some(reason);
            }
        }
        self.cancel_all_once();
    }

    fn cancel_all_once(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(stopper) = self.pipe_stopper {
            stopper.signal();
        }
        for vp in 0..self.vcpu_count {
            // SAFETY: WHP allows cross-thread cancellation while the partition is live.
            unsafe {
                let _ = WHvCancelRunVirtualProcessor(self.partition, vp, 0);
            }
        }
    }

    /// Repeatedly cancels all vCPUs every 50ms until every vCPU thread has exited,
    /// closing any race between `stop` visibility and `WHvRunVirtualProcessor` re-entry.
    fn cancel_until_all_stopped(&self) {
        self.cancel_all_once();
        while self.active_vcpus.load(Ordering::SeqCst) > 0 {
            for vp in 0..self.vcpu_count {
                // SAFETY: Partition stays alive until after all scoped vCPU threads join.
                unsafe {
                    let _ = WHvCancelRunVirtualProcessor(self.partition, vp, 0);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Some(stopper) = self.pipe_stopper {
            stopper.signal();
        }
    }
}

/// Live VM control-plane handler bridging JSON-lines RPC commands to the running VM.
struct VmControlHandler {
    ctrl: Arc<VmControl>,
    bus: Arc<DeviceBus>,
    serial: Arc<Mutex<Serial16550>>,
    ioapic: Arc<Mutex<IoApic>>,
    start: Instant,
    vcpu_count: u8,
    memory_mib: usize,
    forwards: Vec<BoundPortForward>,
    display: Option<Arc<Mutex<DisplayState>>>,
    agent_cursor: Arc<Mutex<crate::display_window::AgentCursorState>>,
    keyboard: Option<Arc<VirtioInputInjector>>,
    tablet: Option<Arc<VirtioInputInjector>>,
}

impl ControlHandler for VmControlHandler {
    fn status(&self) -> StatusSnapshot {
        StatusSnapshot {
            state: if self.ctrl.is_stopped() {
                "stopped"
            } else {
                "running"
            },
            cpus: self.vcpu_count,
            memory_mib: self.memory_mib,
            elapsed_ms: u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX),
            vm_exits: self.ctrl.exit_count.load(Ordering::Relaxed),
            forwards: self.forwards.clone(),
        }
    }

    fn forwards(&self) -> Vec<BoundPortForward> {
        self.forwards.clone()
    }

    fn shutdown_acpi(&self) {
        self.bus.press_power_button();
    }

    fn shutdown_force(&self) {
        self.ctrl.request_stop(VmExitReason::ForceStop);
    }

    fn serial_write(&self, data: &[u8]) {
        // Pace large payloads in 64-byte chunks so Linux 8250 RX FIFO never overruns.
        for (idx, chunk) in data.chunks(64).enumerate() {
            if self.ctrl.is_stopped() {
                break;
            }
            if idx > 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
            let raise = self.serial.lock().unwrap().enqueue_rx(chunk);
            if raise {
                self.ioapic.lock().unwrap().assert_irq(COM1_IRQ);
            }
        }
    }

    fn stop_reason(&self) -> Option<&'static str> {
        self.ctrl.reason_str()
    }

    fn display_info(&self) -> Option<DisplayInfoSnapshot> {
        self.display.as_ref().map(|d| {
            let st = d.lock().unwrap();
            DisplayInfoSnapshot {
                width: st.width,
                height: st.height,
                active: st.active,
                frame_count: st.frame_count,
            }
        })
    }

    fn display_screenshot_png(&self) -> Result<Vec<u8>, String> {
        let Some(ref d) = self.display else {
            return Err("display device not enabled".to_owned());
        };
        // Cloning only bumps the frame's reference count; encoding runs without the display lock.
        let frame = d.lock().unwrap().clone();
        Ok(frame.encode_png())
    }

    fn input_key(&self, code: u16, pressed: bool) -> Result<(), String> {
        let Some(ref kb) = self.keyboard else {
            return Err("keyboard input device not enabled".to_owned());
        };
        kb.send_key(code, pressed);
        Ok(())
    }

    fn input_pointer(&self, x: u32, y: u32, buttons: u8, scroll: i32) -> Result<(), String> {
        let Some(ref tab) = self.tablet else {
            return Err("pointer input device not enabled".to_owned());
        };
        if let Ok(mut ac) = self.agent_cursor.lock() {
            ac.record_agent_pointer(x, y, buttons, Instant::now());
        }
        tab.send_pointer(x, y, buttons);
        if scroll != 0 {
            tab.send_scroll(scroll);
        }
        Ok(())
    }
}

/// Decrements `VmControl::active_vcpus` unconditionally when a vCPU thread returns.
struct ActiveVcpuGuard<'a>(&'a VmControl);

impl Drop for ActiveVcpuGuard<'_> {
    fn drop(&mut self) {
        self.0.active_vcpus.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Context passed into `WinHvEmulation` callbacks for the active vCPU exit.
struct EmuContext<'a> {
    partition: WHV_PARTITION_HANDLE,
    vp_index: u32,
    bus: &'a DeviceBus,
    ram: &'a GuestRam,
}

unsafe extern "system" fn emu_io_port_cb(
    context: *const c_void,
    io_access: *mut WHV_EMULATOR_IO_ACCESS_INFO,
) -> i32 {
    // SAFETY: `context` points to a valid `EmuContext` for the duration of `TryIoEmulation`.
    let ctx = unsafe { &*(context as *const EmuContext<'_>) };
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
    // SAFETY: `context` points to a valid `EmuContext` for the duration of `TryMmio/TryIoEmulation`.
    let ctx = unsafe { &*(context as *const EmuContext<'_>) };
    let access = unsafe { &mut *mem_access };
    let size = access.AccessSize.min(8);
    let n = usize::from(size);
    // String I/O instructions (`REP INSB`/`OUTSB`, used by OVMF `IoReadFifo8` for `fw_cfg`)
    // invoke `emu_memory_cb` to access guest RAM at `[RDI]`/`[RSI]`. Route RAM GPAs directly
    // to `GuestRam` and everything else (MMIO hole, IOAPIC, PCI BARs, ECAM) to `DeviceBus`.
    if access.Direction == 0 {
        if ctx
            .ram
            .read_gpa(access.GpaAddress, &mut access.Data[..n])
            .is_ok()
        {
            return 0;
        }
        let val = ctx.bus.mmio_read(access.GpaAddress, size);
        let bytes = val.to_le_bytes();
        access.Data[..n].copy_from_slice(&bytes[..n]);
    } else {
        if ctx
            .ram
            .write_gpa(access.GpaAddress, &access.Data[..n])
            .is_ok()
        {
            return 0;
        }
        let mut bytes = [0u8; 8];
        bytes[..n].copy_from_slice(&access.Data[..n]);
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
    logged_err: &AtomicBool,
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
    // SAFETY: `partition` is valid while all threads are joined before `close()`.
    let hr = unsafe { WHvRequestInterrupt(partition, &ctrl, size_of_val(&ctrl) as u32) };
    if hr < 0 && !logged_err.swap(true, Ordering::Relaxed) {
        eprintln!(
            "[reims-vmm] WHvRequestInterrupt failed HRESULT=0x{hr:08x} \
             (dest={dest_apic_id} vec={vector:#x} logical={is_logical} level={is_level})"
        );
    }
}

fn instruction_len(vp: &WHV_VP_EXIT_CONTEXT, fallback: u64) -> u64 {
    let len = u64::from(vp._bitfield & 0x0F);
    if len == 0 { fallback } else { len }
}

fn handle_cpuid(
    partition: &WhpPartition,
    vp_index: u32,
    vcpu_count: u8,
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
            // EBX[31:24] = initial APIC ID, EBX[23:16] = logical processor count.
            ebx = (ebx & 0x0000_FFFF) | (u32::from(vcpu_count) << 16) | (vp_index << 24);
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
            // Ensure APIC(9) set; set HTT(28) when vcpu_count > 1; clear ACPI(22), TM(29), PBE(31).
            let mut clear_edx: u32 = (1 << 22) | (1 << 29) | (1 << 31);
            let mut set_edx: u32 = 1 << 9;
            if vcpu_count > 1 {
                set_edx |= 1 << 28; // HTT
            } else {
                clear_edx |= 1 << 28;
            }
            edx = (edx & !clear_edx) | set_edx;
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
            // No PMU counters; use Leaf 0x01 + ACPI MADT for SMP topology.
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
        vp_index,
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
    vp_index: u32,
    vp: &WHV_VP_EXIT_CONTEXT,
    msr: &WHV_X64_MSR_ACCESS_CONTEXT,
    seen_msrs: &Mutex<HashSet<u32>>,
    verbose: bool,
) -> Result<(), String> {
    // SAFETY: Accessing the raw 32-bit view of WHV_X64_MSR_ACCESS_INFO.
    let is_write = unsafe { (msr.AccessInfo.AsUINT32 & 1) != 0 };
    if verbose && seen_msrs.lock().unwrap().insert(msr.MsrNumber) {
        eprintln!(
            "[reims-vmm] unhandled MSR {:#x} ({}) on vCPU {vp_index}",
            msr.MsrNumber,
            if is_write { "write" } else { "read" }
        );
    }
    let next_rip = vp.Rip.wrapping_add(instruction_len(vp, 2));
    if is_write {
        partition.set_registers(
            vp_index,
            &[WHvX64RegisterRip],
            &[WHV_REGISTER_VALUE { Reg64: next_rip }],
        )
    } else {
        partition.set_registers(
            vp_index,
            &[WHvX64RegisterRax, WHvX64RegisterRdx, WHvX64RegisterRip],
            &[
                WHV_REGISTER_VALUE { Reg64: 0 },
                WHV_REGISTER_VALUE { Reg64: 0 },
                WHV_REGISTER_VALUE { Reg64: next_rip },
            ],
        )
    }
}

/// Runs one vCPU (`vp_index == 0` is BSP; APs start in WHP `StartupSuspend` and wake via
/// WHP's native xAPIC INIT-SIPI-SIPI handling).
fn run_vcpu_loop(
    partition: &WhpPartition,
    vp_index: u32,
    vcpu_count: u8,
    bus: &DeviceBus,
    ctrl: &VmControl,
    seen_msrs: &Mutex<HashSet<u32>>,
    verbose: bool,
) -> Result<(), String> {
    let _active_guard = ActiveVcpuGuard(ctrl);
    let emulator = VcpuEmulator::create()?;
    let mut local_exits = 0u64;
    let mut exit_ctx = WHV_RUN_VP_EXIT_CONTEXT::default();

    let result: Result<(), String> = loop {
        if ctrl.is_stopped() {
            break Ok(());
        }
        // SAFETY: This thread exclusively owns `WHvRunVirtualProcessor` for `vp_index`.
        let hr = unsafe {
            WHvRunVirtualProcessor(
                partition.handle,
                vp_index,
                (&raw mut exit_ctx).cast(),
                size_of_val(&exit_ctx) as u32,
            )
        };
        if let Err(e) = check_hr("WHvRunVirtualProcessor", hr) {
            break Err(format!("vCPU {vp_index}: {e}"));
        }
        local_exits += 1;
        if local_exits >= 64 {
            ctrl.exit_count.fetch_add(local_exits, Ordering::Relaxed);
            local_exits = 0;
        }

        #[allow(non_upper_case_globals)]
        match exit_ctx.ExitReason {
            WHvRunVpExitReasonX64IoPortAccess => {
                // SAFETY: Tag guarantees `IoPortAccess` union arm is active.
                let io_ctx = unsafe { exit_ctx.Anonymous.IoPortAccess };
                let mut emu_ctx = EmuContext {
                    partition: partition.handle,
                    vp_index,
                    bus,
                    ram: partition.ram.as_deref().unwrap(),
                };
                let mut status = WHV_EMULATOR_STATUS::default();
                let hr = unsafe {
                    WHvEmulatorTryIoEmulation(
                        emulator.handle,
                        (&raw mut emu_ctx).cast(),
                        &exit_ctx.VpContext,
                        &io_ctx,
                        &mut status,
                    )
                };
                if let Err(e) = check_hr("WHvEmulatorTryIoEmulation", hr) {
                    break Err(e);
                }
                let status_bits = unsafe { status.AsUINT32 };
                if (status_bits & 1) == 0 {
                    break Err(format!(
                        "I/O emulation failed port={:#x} status={status_bits:#x} {}",
                        io_ctx.PortNumber,
                        partition.dump_vcpu_state(vp_index)
                    ));
                }
            }
            WHvRunVpExitReasonMemoryAccess => {
                // SAFETY: Tag guarantees `MemoryAccess` union arm is active.
                let mem_ctx = unsafe { exit_ctx.Anonymous.MemoryAccess };
                let mut emu_ctx = EmuContext {
                    partition: partition.handle,
                    vp_index,
                    bus,
                    ram: partition.ram.as_deref().unwrap(),
                };
                let mut status = WHV_EMULATOR_STATUS::default();
                let hr = unsafe {
                    WHvEmulatorTryMmioEmulation(
                        emulator.handle,
                        (&raw mut emu_ctx).cast(),
                        &exit_ctx.VpContext,
                        &mem_ctx,
                        &mut status,
                    )
                };
                if let Err(e) = check_hr("WHvEmulatorTryMmioEmulation", hr) {
                    break Err(e);
                }
                let status_bits = unsafe { status.AsUINT32 };
                if (status_bits & 1) == 0 {
                    break Err(format!(
                        "MMIO emulation failed gpa={:#x} gva={:#x} status={status_bits:#x} {}",
                        mem_ctx.Gpa,
                        mem_ctx.Gva,
                        partition.dump_vcpu_state(vp_index)
                    ));
                }
            }
            WHvRunVpExitReasonX64Cpuid => {
                let cpuid = unsafe { exit_ctx.Anonymous.CpuidAccess };
                if let Err(e) =
                    handle_cpuid(partition, vp_index, vcpu_count, &exit_ctx.VpContext, &cpuid)
                {
                    break Err(e);
                }
            }
            WHvRunVpExitReasonX64MsrAccess => {
                let msr = unsafe { exit_ctx.Anonymous.MsrAccess };
                if let Err(e) = handle_msr(
                    partition,
                    vp_index,
                    &exit_ctx.VpContext,
                    &msr,
                    seen_msrs,
                    verbose,
                ) {
                    break Err(e);
                }
            }
            WHvRunVpExitReasonX64ApicEoi => {
                let eoi = unsafe { exit_ctx.Anonymous.ApicEoi };
                bus.ioapic.lock().unwrap().eoi(eoi.InterruptVector as u8);
            }
            WHvRunVpExitReasonX64Halt => {
                let halted = ctrl.halted_vcpus.fetch_add(1, Ordering::SeqCst) + 1;
                if vp_index == 0 || halted >= ctrl.vcpu_count {
                    ctrl.request_stop(VmExitReason::Halted);
                }
                // AP halt (e.g. during shutdown `native_stop_other_cpus`) parks/exits only
                // this AP so BSP can finish ACPI S5 poweroff cleanly.
                break Ok(());
            }
            WHvRunVpExitReasonCanceled => {
                if ctrl.is_stopped() {
                    break Ok(());
                }
            }
            WHvRunVpExitReasonUnrecoverableException => {
                break Err(format!(
                    "guest triple fault / unrecoverable exception: {}",
                    partition.dump_vcpu_state(vp_index)
                ));
            }
            WHvRunVpExitReasonInvalidVpRegisterValue => {
                break Err(format!(
                    "invalid vCPU register state: {}",
                    partition.dump_vcpu_state(vp_index)
                ));
            }
            other => {
                break Err(format!(
                    "unexpected VM exit reason={other:#x} {}",
                    partition.dump_vcpu_state(vp_index)
                ));
            }
        }

        match bus.action() {
            GuestAction::Continue => {}
            GuestAction::PowerOff => {
                ctrl.request_stop(VmExitReason::PowerOff);
                break Ok(());
            }
            GuestAction::Reboot => {
                ctrl.request_stop(VmExitReason::Reboot);
                break Ok(());
            }
        }
    };

    ctrl.exit_count.fetch_add(local_exits, Ordering::Relaxed);
    if result.is_err() {
        ctrl.cancel_all_once();
    }
    result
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

    fn has_console_input(&self) -> bool {
        self.in_mode.is_some()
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

/// Boots a Linux kernel + optional initrd on WHP with SMP, VirtIO-MMIO devices,
/// optional user-mode networking, and optional Control Plane RPC v1.
pub fn run_linux_vm(config: LinuxVmConfig) -> Result<VmRunReport, String> {
    if !(1..=MAX_VCPUS).contains(&config.vcpu_count) {
        return Err(format!(
            "invalid --cpus {}: must be in range 1..={MAX_VCPUS}",
            config.vcpu_count
        ));
    }

    // Open optional serial log file early so invalid paths fail before WHP setup.
    let mut serial_log_file = match config.serial_log {
        Some(ref path) => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent).map_err(|e| {
                    format!(
                        "failed to create serial-log directory {}: {e}",
                        parent.display()
                    )
                })?;
            }
            let f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|e| format!("failed to open serial-log {}: {e}", path.display()))?;
            Some(f)
        }
        None => None,
    };

    // Create Named Pipe server early so it exists before `ready` is emitted.
    let named_pipe_server: Option<SharedNamedPipeServer> = match config.control {
        Some(ControlSpec::NamedPipe(ref pipe_path)) => {
            Some(Arc::new(NamedPipeServer::create(pipe_path)?))
        }
        _ => None,
    };

    // Bind port-forward listeners early so ephemeral ports are known for `ready`.
    let prepared_net = match config.net {
        Some(ref net_cfg) => Some(PreparedNetStack::bind(net_cfg)?),
        None => None,
    };
    let bound_forwards: Vec<BoundPortForward> = prepared_net
        .as_ref()
        .map_or_else(Vec::new, |p| p.bound_forwards.clone());

    // Prepare VirtIO devices first so we validate disk paths and emit ACPI DSDT `LNRO0005`
    // descriptors before sealing guest memory.
    let mut virtio_pending: Vec<(VirtioSlotLayout, Box<dyn VirtioDevice>)> = Vec::new();
    for (disk_idx, spec) in config.disks.iter().enumerate() {
        let blk = VirtioBlk::open(&spec.path, spec.read_only, disk_idx)?;
        let slot = VirtioSlotLayout::for_slot(virtio_pending.len())?;
        if config.verbose {
            eprintln!(
                "[reims-vmm] virtio-blk[{disk_idx}]: {} ({}, {} sectors) @ {:#x} GSI {}",
                spec.path.display(),
                if spec.read_only { "ro" } else { "rw" },
                blk.capacity_sectors(),
                slot.base_gpa,
                slot.gsi
            );
        }
        virtio_pending.push((slot, Box::new(blk)));
    }
    if let Some(cidata_iso) = config.cloud_init_iso {
        let blk = VirtioBlk::from_bytes(cidata_iso, "cidata")?;
        let slot = VirtioSlotLayout::for_slot(virtio_pending.len())?;
        if config.verbose {
            eprintln!(
                "[reims-vmm] virtio-blk[cidata]: ISO-9660 CIDATA (ro, {} sectors) @ {:#x} GSI {}",
                blk.capacity_sectors(),
                slot.base_gpa,
                slot.gsi
            );
        }
        virtio_pending.push((slot, Box::new(blk)));
    }

    let mut net_slot_index: Option<usize> = None;
    let mut net_runtime = None;
    if let (Some(net_cfg), Some(prepared)) = (&config.net, prepared_net) {
        let (net_dev, tx_rx, rx_pending) = VirtioNet::new(net_cfg.guest_mac);
        let slot = VirtioSlotLayout::for_slot(virtio_pending.len())?;
        if config.verbose {
            eprintln!(
                "[reims-vmm] virtio-net: mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} forwards={} @ {:#x} GSI {}",
                net_cfg.guest_mac[0],
                net_cfg.guest_mac[1],
                net_cfg.guest_mac[2],
                net_cfg.guest_mac[3],
                net_cfg.guest_mac[4],
                net_cfg.guest_mac[5],
                bound_forwards.len(),
                slot.base_gpa,
                slot.gsi
            );
        }
        net_slot_index = Some(virtio_pending.len());
        virtio_pending.push((slot, Box::new(net_dev)));
        net_runtime = Some((prepared, tx_rx, rx_pending));
    }

    if config.enable_rng {
        let slot = VirtioSlotLayout::for_slot(virtio_pending.len())?;
        if config.verbose {
            eprintln!(
                "[reims-vmm] virtio-rng @ {:#x} GSI {}",
                slot.base_gpa, slot.gsi
            );
        }
        virtio_pending.push((slot, Box::new(VirtioRng::new())));
    }

    let mut display_state: Option<Arc<Mutex<DisplayState>>> = None;
    let mut kbd_slot_index: Option<usize> = None;
    let mut kbd_pending: Option<InputEventQueue> = None;
    let mut tablet_slot_index: Option<usize> = None;
    let mut tablet_pending: Option<InputEventQueue> = None;
    let mut gpu_worker = None;
    if let Some((w, h)) = config.display {
        let (gpu, state, worker) = VirtioGpu::new(w, h, config.gpu_backend)?;
        let slot = VirtioSlotLayout::for_slot(virtio_pending.len())?;
        if config.verbose {
            eprintln!(
                "[reims-vmm] virtio-gpu: {w}x{h} scanout, {} backend",
                gpu.backend_name()
            );
        }
        gpu_worker = Some(worker);
        display_state = Some(state);
        virtio_pending.push((slot, Box::new(gpu)));

        let (kbd, kq) = VirtioInput::keyboard();
        let kslot = VirtioSlotLayout::for_slot(virtio_pending.len())?;
        kbd_slot_index = Some(virtio_pending.len());
        kbd_pending = Some(kq);
        virtio_pending.push((kslot, Box::new(kbd)));

        let (tab, tq) = VirtioInput::tablet();
        let tslot = VirtioSlotLayout::for_slot(virtio_pending.len())?;
        tablet_slot_index = Some(virtio_pending.len());
        tablet_pending = Some(tq);
        virtio_pending.push((tslot, Box::new(tab)));
    }

    let is_uefi = matches!(config.boot, BootSource::UefiFirmware { .. });
    let use_pci =
        is_uefi || config.display.is_some() || config.virtio_transport == VirtioTransportKind::Pci;
    let slot_layouts: Vec<VirtioSlotLayout> = if use_pci {
        Vec::new()
    } else {
        virtio_pending.iter().map(|(s, _)| *s).collect()
    };

    let mem_bytes = config
        .memory_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| "memory_mib overflow".to_owned())?;
    let low_ram_bytes = (mem_bytes as u64).min(MMIO_HOLE_START);
    let high_ram_bytes = (mem_bytes as u64).saturating_sub(MMIO_HOLE_START);
    let mut mem = GuestMemory::new(mem_bytes)?;

    let (layout_opt, flash_blob) = match config.boot {
        BootSource::DirectLinux {
            ref bzimage,
            ref initrd,
            ref cmdline,
        } => {
            let layout = load_linux(
                &mut mem,
                bzimage,
                initrd.as_deref(),
                cmdline,
                config.vcpu_count,
                &slot_layouts,
                use_pci,
            )?;
            if config.verbose {
                eprintln!(
                    "[reims-vmm] boot layout: cpus={} proto={:#06x} entry={:#x} kernel={:#x} ({} B) \
                     initrd={:#x} ({} B) rsdp={:#x} ram={} MiB virtio_devices={}",
                    config.vcpu_count,
                    layout.protocol_version,
                    layout.entry_rip,
                    layout.kernel_gpa,
                    layout.kernel_payload_len,
                    layout.initrd_gpa,
                    layout.initrd_len,
                    layout.rsdp_gpa,
                    config.memory_mib,
                    slot_layouts.len()
                );
            }
            (Some(layout), None)
        }
        BootSource::UefiFirmware { ref code, ref vars } => {
            let mut combined = Vec::with_capacity(vars.as_ref().map_or(0, Vec::len) + code.len());
            if let Some(v) = vars {
                combined.extend_from_slice(v);
            }
            combined.extend_from_slice(code);
            if config.verbose {
                let fw_gpa = 0x1_0000_0000u64.saturating_sub(combined.len() as u64);
                eprintln!(
                    "[reims-vmm] UEFI boot: cpus={} ram={} MiB flash={:#x}..0x100000000 ({} B)",
                    config.vcpu_count,
                    config.memory_mib,
                    fw_gpa,
                    combined.len()
                );
            }
            (None, Some(combined))
        }
    };

    // Seal `GuestMemory` into shared `Arc<GuestRam>` before starting any vCPU.
    let ram = mem.into_ram();
    let mut partition = WhpPartition::create()?;
    partition.setup(
        Arc::clone(&ram),
        layout_opt.as_ref(),
        flash_blob.as_deref(),
        config.vcpu_count,
    )?;

    let partition_handle = partition.handle;
    let pipe_stopper = named_pipe_server.as_ref().map(|s| s.stopper());
    let ctrl = Arc::new(VmControl::new(
        partition_handle,
        u32::from(config.vcpu_count),
        pipe_stopper,
    ));
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let expect_pattern = config.expect.clone();
    let expect_window_cap = expect_pattern
        .as_ref()
        .map_or(0, |p| (p.len() * 4).max(4096));
    let mut expect_window = Vec::<u8>::with_capacity(expect_window_cap);

    let stdio_control = matches!(config.control, Some(ControlSpec::Stdio));
    let print_serial_stdout = !config.quiet_serial && !stdio_control;

    let captured_tx = Arc::clone(&captured);
    let ctrl_tx = Arc::clone(&ctrl);
    let serial = Arc::new(Mutex::new(Serial16550::new(Box::new(move |bytes| {
        if print_serial_stdout {
            let _ = io::stdout().write_all(bytes);
            let _ = io::stdout().flush();
        }
        if let Some(ref mut f) = serial_log_file {
            let _ = f.write_all(bytes);
        }

        {
            let mut buf = captured_tx.lock().unwrap();
            if buf.len() < MAX_CAPTURED_SERIAL_BYTES {
                let avail = MAX_CAPTURED_SERIAL_BYTES - buf.len();
                let take = bytes.len().min(avail);
                buf.extend_from_slice(&bytes[..take]);
            }
        }

        if let Some(ref needle) = expect_pattern {
            expect_window.extend_from_slice(bytes);
            if expect_window.len() > expect_window_cap {
                let trim = expect_window.len() - expect_window_cap;
                expect_window.drain(..trim);
            }
            if String::from_utf8_lossy(&expect_window).contains(needle.as_str()) {
                ctrl_tx.request_stop(VmExitReason::ExpectedMatched);
            }
        }
    }))));

    let irq_err_logged = Arc::new(AtomicBool::new(false));
    let irq_err_clone = Arc::clone(&irq_err_logged);
    let ioapic = Arc::new(Mutex::new(IoApic::new(Arc::new(
        move |dest, vec, logical, level| {
            inject_whp_interrupt(partition_handle, dest, vec, logical, level, &irq_err_clone);
        },
    ))));

    let fw_cfg = if let Some(ref fw) = flash_blob {
        let mut cfg = FwCfg::new(
            Arc::clone(&ram),
            config.vcpu_count,
            config.display.is_none(),
        );
        let fw_len = fw.len() as u64;
        let fw_gpa = 0x1_0000_0000u64 - fw_len;
        let mut e820 = vec![
            (0x0000_0000u64, 0x0009_FC00u64, 1u32), // low usable RAM
            (0x0009_FC00u64, 0x0000_0400u64, 2u32), // EBDA reserved
            (0x000E_0000u64, 0x0002_0000u64, 2u32), // BIOS/ACPI reserved
            (0x0010_0000u64, low_ram_bytes - 0x0010_0000, 1u32), // main low RAM
            (PCI_ECAM_BASE, PCI_ECAM_SIZE, 2u32),   // PCIe ECAM reserved
            (fw_gpa, fw_len, 2u32),                 // OVMF flash reserved
        ];
        if high_ram_bytes > 0 {
            e820.push((HIGH_RAM_START, high_ram_bytes, 1u32));
        }
        cfg.add_e820(&e820);
        let acpi_blobs = build_acpi_fw_cfg_blobs(config.vcpu_count);
        cfg.add_file("etc/acpi/tables", acpi_blobs.tables);
        cfg.add_file("etc/acpi/rsdp", acpi_blobs.rsdp);
        cfg.add_file("etc/table-loader", acpi_blobs.loader);
        cfg.add_file("opt/ovmf/X-PciMmio64Mb", b"0\0".to_vec());
        Some(cfg)
    } else {
        None
    };

    let mut bus = DeviceBus::new_with_options(
        Arc::clone(&serial),
        Arc::clone(&ioapic),
        use_pci,
        low_ram_bytes,
        high_ram_bytes,
        fw_cfg,
        config.verbose,
    );
    let mut net_transport = None;
    let mut kbd_transport = None;
    let mut tablet_transport = None;
    for (idx, (slot, dev)) in virtio_pending.into_iter().enumerate() {
        let transport = if use_pci {
            let dev_id = dev.device_id();
            let (pci_slot, gsi, bar0, sink) = bus.add_virtio_pci_device(dev, Arc::clone(&ram))?;
            if config.verbose {
                eprintln!(
                    "[reims-vmm] virtio-pci[00:{pci_slot:02x}.0]: dev_id={dev_id} BAR0={bar0:#x} GSI={gsi}"
                );
            }
            sink
        } else {
            bus.add_virtio_device(slot, dev, Arc::clone(&ram))
        };
        if net_slot_index == Some(idx) {
            net_transport = Some(Arc::clone(&transport));
        }
        if kbd_slot_index == Some(idx) {
            kbd_transport = Some(Arc::clone(&transport));
        }
        if tablet_slot_index == Some(idx) {
            tablet_transport = Some(transport);
        }
    }
    let bus = Arc::new(bus);
    let keyboard_injector = kbd_pending
        .zip(kbd_transport)
        .map(|(q, t)| Arc::new(VirtioInputInjector::new(q, t)));
    let tablet_injector = tablet_pending
        .zip(tablet_transport)
        .map(|(q, t)| Arc::new(VirtioInputInjector::new(q, t)));

    let interactive = config.interactive && !stdio_control;
    let console_guard = if interactive {
        eprintln!("[reims-vmm] Interactive serial console attached (press Ctrl+] to exit).");
        Some(ConsoleGuard::enter_raw())
    } else {
        None
    };

    let start = Instant::now();
    let seen_msrs = Mutex::new(HashSet::<u32>::new());

    let agent_cursor = Arc::new(Mutex::new(
        crate::display_window::AgentCursorState::default(),
    ));
    let control_handler = Arc::new(VmControlHandler {
        ctrl: Arc::clone(&ctrl),
        bus: Arc::clone(&bus),
        serial: Arc::clone(&serial),
        ioapic: Arc::clone(&ioapic),
        start,
        vcpu_count: config.vcpu_count,
        memory_mib: config.memory_mib,
        forwards: bound_forwards.clone(),
        display: display_state.clone(),
        agent_cursor: Arc::clone(&agent_cursor),
        keyboard: keyboard_injector.clone(),
        tablet: tablet_injector.clone(),
    });

    // Emit initial `ready` event on the first line of stdout whenever `--control` is enabled.
    if config.control.is_some() {
        control::emit_stdout_line(&control::format_ready_event(
            std::process::id(),
            &bound_forwards,
        ));
    }

    // Run all vCPU and helper threads inside `std::thread::scope` so every thread terminates
    // cleanly before `partition` is closed/dropped.
    let vcpu_result: Result<(), String> = std::thread::scope(|scope| {
        // 1. Timeout watchdog thread (if configured).
        if let Some(limit) = config.timeout {
            let ctrl_w = Arc::clone(&ctrl);
            scope.spawn(move || {
                let deadline = start + limit;
                while !ctrl_w.is_stopped() {
                    let now = Instant::now();
                    if now >= deadline {
                        ctrl_w.request_stop(VmExitReason::Timeout);
                        break;
                    }
                    let step = (deadline - now).min(Duration::from_millis(50));
                    std::thread::sleep(step);
                }
            });
        }

        // 2. Scripted input feeder thread (for automated interactive tests).
        if !config.scripted_inputs.is_empty() {
            let ctrl_s = Arc::clone(&ctrl);
            let serial_s = Arc::clone(&serial);
            let ioapic_s = Arc::clone(&ioapic);
            let captured_s = Arc::clone(&captured);
            let scripts = config.scripted_inputs.clone();
            scope.spawn(move || {
                let mut scan_from = 0usize;
                for item in scripts {
                    if let Some(ref wait_for) = item.after_expect {
                        let overlap = wait_for.len().saturating_sub(1);
                        while !ctrl_s.is_stopped() {
                            let matched = {
                                let buf = captured_s.lock().unwrap();
                                let start_idx = scan_from.saturating_sub(overlap);
                                let slice = &buf[start_idx..];
                                if String::from_utf8_lossy(slice).contains(wait_for.as_str()) {
                                    scan_from = buf.len();
                                    true
                                } else {
                                    scan_from = buf.len();
                                    false
                                }
                            };
                            if matched {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                    let wake = Instant::now() + item.delay;
                    while !ctrl_s.is_stopped() && Instant::now() < wake {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    if ctrl_s.is_stopped() {
                        break;
                    }
                    for &b in &item.bytes {
                        if ctrl_s.is_stopped() {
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

        // 3. Cancellable interactive console stdin feeder inside `std::thread::scope`
        //    (no detached thread, zero risk of UAF on `partition_handle`).
        if let Some(ref guard) = console_guard
            && guard.has_console_input()
        {
            let h_in = guard.in_handle as usize;
            let ctrl_in = Arc::clone(&ctrl);
            let serial_in = Arc::clone(&serial);
            let ioapic_in = Arc::clone(&ioapic);
            scope.spawn(move || {
                let handle = h_in as HANDLE;
                while !ctrl_in.is_stopped() {
                    let mut count = 0u32;
                    // SAFETY: `handle` is the valid STD_INPUT_HANDLE console for this process.
                    if unsafe { GetNumberOfConsoleInputEvents(handle, &mut count) } == 0 {
                        break;
                    }
                    if count == 0 {
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    let mut rec = INPUT_RECORD::default();
                    let mut read = 0u32;
                    if unsafe { ReadConsoleInputA(handle, &mut rec, 1, &mut read) } == 0
                        || read == 0
                    {
                        break;
                    }
                    if rec.EventType == KEY_EVENT as u16 {
                        // SAFETY: `EventType == KEY_EVENT` guarantees `KeyEvent` union arm is active.
                        let key = unsafe { rec.Event.KeyEvent };
                        if key.bKeyDown != 0 {
                            let ch = unsafe { key.uChar.AsciiChar } as u8;
                            if ch == 0x1D {
                                // Ctrl+] detaches and stops the VM cleanly.
                                ctrl_in.request_stop(VmExitReason::UserEscape);
                                break;
                            }
                            if ch != 0 {
                                let repeat = key.wRepeatCount.max(1);
                                for _ in 0..repeat {
                                    let raise = serial_in.lock().unwrap().enqueue_rx(&[ch]);
                                    if raise {
                                        ioapic_in.lock().unwrap().assert_irq(COM1_IRQ);
                                    }
                                }
                            }
                        }
                    }
                }
            });
        }

        // 4. User-mode networking worker thread (if `--net` / `--port-forward` enabled).
        if let (Some((prepared, tx_rx, rx_pending)), Some(transport)) = (net_runtime, net_transport)
        {
            let net_stop = ctrl.stop_flag();
            let deliverer = VirtioNetRxDeliverer::new(rx_pending, transport, Arc::clone(&net_stop));
            scope.spawn(move || {
                prepared.run_worker(tx_rx, |frame| deliverer.deliver(frame), net_stop);
            });
        }

        // 5. Control Plane RPC v1 worker thread (stdio or Named Pipe).
        if stdio_control {
            let h = Arc::clone(&control_handler);
            let stop_flag = ctrl.stop_flag();
            scope.spawn(move || {
                control::run_stdio_control_loop(h.as_ref(), &stop_flag);
            });
        } else if let Some(ref pipe_srv) = named_pipe_server {
            let srv = Arc::clone(pipe_srv);
            let h = Arc::clone(&control_handler);
            let stop_flag = ctrl.stop_flag();
            scope.spawn(move || {
                srv.serve(h.as_ref(), &stop_flag);
            });
        }

        // 5b. Optional native Win32 display window (when `--window` is enabled).
        if let (Some(title), Some((win_w, win_h)), Some(d), Some(kb), Some(tab)) = (
            config.window.as_ref(),
            config.display,
            display_state.as_ref(),
            keyboard_injector.as_ref(),
            tablet_injector.as_ref(),
        ) {
            let win_title = title.clone();
            let d_win = Arc::clone(d);
            let ac_win = Arc::clone(&agent_cursor);
            let kb_win = Arc::clone(kb);
            let tab_win = Arc::clone(tab);
            let stop_win = ctrl.stop_flag();
            let bus_win = Arc::clone(&bus);
            let ctrl_win = Arc::clone(&ctrl);
            let mut close_count = 0u8;
            scope.spawn(move || {
                crate::display_window::run_display_window(
                    crate::display_window::DisplayWindowConfig {
                        title: win_title,
                        initial_w: win_w,
                        initial_h: win_h,
                        display: d_win,
                        agent_cursor: ac_win,
                        keyboard: kb_win,
                        tablet: tab_win,
                        stop: stop_win,
                        on_close: Box::new(move || {
                            close_count = close_count.saturating_add(1);
                            if close_count == 1 {
                                bus_win.press_power_button();
                            } else {
                                ctrl_win.request_stop(VmExitReason::UserEscape);
                            }
                        }),
                    },
                );
            });
        }

        // 6. Spawn all vCPUs `0..vcpu_count`: APs start in WHP `StartupSuspend` and wake on
        //    BSP's native xAPIC INIT-SIPI-SIPI.
        let part_ref = &partition;
        let seen_ref = &seen_msrs;
        let mut ap_handles = Vec::with_capacity(usize::from(config.vcpu_count.saturating_sub(1)));
        for vp in 1..u32::from(config.vcpu_count) {
            let bus_vp = Arc::clone(&bus);
            let ctrl_vp = Arc::clone(&ctrl);
            let vcpu_count = config.vcpu_count;
            let verbose = config.verbose;
            ap_handles.push(scope.spawn(move || {
                run_vcpu_loop(
                    part_ref, vp, vcpu_count, &bus_vp, &ctrl_vp, seen_ref, verbose,
                )
            }));
        }

        let bsp_res = run_vcpu_loop(
            part_ref,
            0,
            config.vcpu_count,
            &bus,
            &ctrl,
            seen_ref,
            config.verbose,
        );

        // Retry-cancel all vCPUs every 50ms until every AP thread has exited cleanly.
        ctrl.cancel_until_all_stopped();

        let mut first_err = bsp_res.err();
        for handle in ap_handles {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(_) => {
                    if first_err.is_none() {
                        first_err = Some("AP vCPU thread panicked".to_owned());
                    }
                }
            }
        }

        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    });

    drop(console_guard);
    drop(named_pipe_server);
    drop(control_handler);
    // Join the GPU worker first: it completes chains and injects interrupts into the partition.
    drop(gpu_worker);
    // Drop VirtIO devices (closing host disk/serial handles) before tearing down WHP partition.
    drop(bus);
    partition.close()?;
    vcpu_result?;

    let final_reason = ctrl
        .exit_reason
        .lock()
        .unwrap()
        .clone()
        .unwrap_or(VmExitReason::Halted);

    if stdio_control {
        control::emit_stdout_line(&control::format_stopped_event(final_reason.as_str()));
    }

    let display_frames = if let Some(ref d) = display_state {
        let st = d.lock().unwrap().clone();
        if let Some(ref out_path) = config.screenshot_out {
            if let Some(parent) = out_path.parent()
                && !parent.as_os_str().is_empty()
            {
                let _ = std::fs::create_dir_all(parent);
            }
            let png = st.encode_png();
            if let Err(e) = std::fs::write(out_path, &png) {
                eprintln!(
                    "[reims-vmm] warning: failed to write screenshot {}: {e}",
                    out_path.display()
                );
            } else {
                eprintln!(
                    "[reims-vmm] saved display screenshot: {} ({}x{}, frames={}, {} bytes)",
                    out_path.display(),
                    st.width,
                    st.height,
                    st.frame_count,
                    png.len()
                );
            }
        }
        st.frame_count
    } else {
        0
    };

    let output = String::from_utf8_lossy(&captured.lock().unwrap()).into_owned();
    Ok(VmRunReport {
        reason: final_reason,
        elapsed: start.elapsed(),
        exit_count: ctrl.exit_count.load(Ordering::Relaxed),
        captured_output: output,
        display_frames,
    })
}
