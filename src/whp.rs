use windows_sys::Win32::System::Hypervisor::*;

const GPA: u64 = 0x1000;
const PAGE: usize = 4096;
// Real mode: mov al,42; out 0xe9,al; inc ax; out 0xe9,al; hlt.
// Both port writes exit to this process, never to physical hardware.
const CODE: [u8; 8] = [0xb0, 42, 0xe6, 0xe9, 0x40, 0xe6, 0xe9, 0xf4];

#[repr(align(4096))]
struct Memory([u8; PAGE]);

fn check(operation: &str, hr: i32) -> Result<(), String> {
    if hr < 0 {
        Err(format!("{operation} HRESULT=0x{hr:08x}"))
    } else {
        Ok(())
    }
}

struct Partition {
    handle: WHV_PARTITION_HANDLE,
    memory: Option<Box<Memory>>,
    mapped: bool,
    vcpu: bool,
}

impl Partition {
    fn create() -> Result<Self, String> {
        let mut handle = 0;
        // SAFETY: WHP initializes the handle on success. This object owns it.
        check("create partition", unsafe {
            WHvCreatePartition(&mut handle)
        })?;
        Ok(Self {
            handle,
            memory: None,
            mapped: false,
            vcpu: false,
        })
    }

    fn setup(&mut self, xapic: bool) -> Result<(), String> {
        let h = self.handle;
        let count = 1u32;
        // SAFETY: processor count is a UINT32. Keep the guest page stable until unmap.
        unsafe {
            check(
                "processor count",
                WHvSetPartitionProperty(
                    h,
                    WHvPartitionPropertyCodeProcessorCount,
                    (&raw const count).cast(),
                    size_of::<u32>() as u32,
                ),
            )?;
            if xapic {
                let mode = WHvX64LocalApicEmulationModeXApic;
                check(
                    "xAPIC",
                    WHvSetPartitionProperty(
                        h,
                        WHvPartitionPropertyCodeLocalApicEmulationMode,
                        (&raw const mode).cast(),
                        size_of_val(&mode) as u32,
                    ),
                )?;
            }
            check("setup", WHvSetupPartition(h))?;
            let mut page = Box::new(Memory([0; PAGE]));
            page.0[..CODE.len()].copy_from_slice(&CODE);
            let ptr = page.0.as_ptr();
            self.memory = Some(page);
            check(
                "map",
                WHvMapGpaRange(
                    h,
                    ptr.cast(),
                    GPA,
                    PAGE as u64,
                    WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagExecute,
                ),
            )?;
            self.mapped = true;
            check("create vcpu", WHvCreateVirtualProcessor(h, 0, 0))?;
            self.vcpu = true;
        }
        Ok(())
    }

    fn registers<const N: usize>(
        &self,
        names: [WHV_REGISTER_NAME; N],
        values: [WHV_REGISTER_VALUE; N],
    ) -> Result<(), String> {
        // SAFETY: register names and values have identical lengths, and vCPU 0 exists.
        check("set registers", unsafe {
            WHvSetVirtualProcessorRegisters(
                self.handle,
                0,
                names.as_ptr(),
                N as u32,
                values.as_ptr(),
            )
        })
    }

    fn run(&self, timeout_ms: u64) -> Result<WHV_RUN_VP_EXIT_CONTEXT, String> {
        use std::sync::mpsc::{RecvTimeoutError, channel};
        use std::time::Duration;
        let mut exit = WHV_RUN_VP_EXIT_CONTEXT::default();
        let handle = self.handle;
        let (done, wait) = channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let mut delay = Duration::from_millis(timeout_ms);
                // Retry if cancellation raced with entry. The scope joins before teardown.
                while let Err(RecvTimeoutError::Timeout) = wait.recv_timeout(delay) {
                    // SAFETY: WHP allows another thread to cancel a live vCPU.
                    let hr = unsafe { WHvCancelRunVirtualProcessor(handle, 0, 0) };
                    if hr < 0 {
                        eprintln!("cancel failed HRESULT=0x{hr:08x}");
                        std::process::exit(2);
                    }
                    delay = Duration::from_millis(50);
                }
            });
            // SAFETY: the exit buffer has WHP's native size and alignment. No concurrent runs.
            let hr = unsafe {
                WHvRunVirtualProcessor(handle, 0, (&raw mut exit).cast(), size_of_val(&exit) as u32)
            };
            drop(done);
            check("run", hr)
        })?;
        Ok(exit)
    }

    fn execute(&self, xapic: bool) -> Result<&'static str, String> {
        let cs = WHV_X64_SEGMENT_REGISTER {
            Base: 0,
            Limit: 0xffff,
            Selector: 0,
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: 0x9b },
        };
        self.registers(
            [WHvX64RegisterCs, WHvX64RegisterRip, WHvX64RegisterRflags],
            [
                WHV_REGISTER_VALUE { Segment: cs },
                WHV_REGISTER_VALUE { Reg64: GPA },
                WHV_REGISTER_VALUE { Reg64: 2 },
            ],
        )?;
        for (offset, value) in [(2, 42), (5, 43)] {
            let exit = self.run(2000)?;
            if exit.ExitReason != WHvRunVpExitReasonX64IoPortAccess {
                return Err(format!(
                    "expected OUT at +{offset}, exit={:#x}",
                    exit.ExitReason
                ));
            }
            // SAFETY: the verified exit tag selects this union member.
            let io = unsafe { exit.Anonymous.IoPortAccess };
            let rip = after_out(
                exit.VpContext.Rip,
                io.PortNumber,
                io.Rax as u8,
                offset,
                value,
            )?;
            self.registers([WHvX64RegisterRip], [WHV_REGISTER_VALUE { Reg64: rip }])?;
        }
        // With local APIC emulation WHP may retain the halted vCPU until canceled.
        let exit = self.run(if xapic { 150 } else { 2000 })?;
        if exit.ExitReason == WHvRunVpExitReasonX64Halt {
            Ok("HLT")
        } else if xapic && exit.ExitReason == WHvRunVpExitReasonCanceled {
            Ok("CANCELED_AFTER_IO")
        } else {
            Err(format!("unexpected final exit={:#x}", exit.ExitReason))
        }
    }

    fn close(&mut self) -> Result<(), String> {
        // SAFETY: vCPU is stopped. Release references before dropping its backing memory.
        unsafe {
            if self.vcpu {
                check("delete vcpu", WHvDeleteVirtualProcessor(self.handle, 0))?;
                self.vcpu = false;
            }
            if self.mapped {
                check("unmap", WHvUnmapGpaRange(self.handle, GPA, PAGE as u64))?;
                self.mapped = false;
            }
            if self.handle != 0 {
                check("delete partition", WHvDeletePartition(self.handle))?;
                self.handle = 0;
            }
        }
        Ok(())
    }
}

impl Drop for Partition {
    fn drop(&mut self) {
        if let Err(err) = self.close() {
            eprintln!("cleanup failed: {err}");
            if self.mapped {
                // A live mapping must not outlast its page. Leave reclamation to process exit.
                std::mem::forget(self.memory.take());
            }
        }
    }
}

fn after_out(rip: u64, port: u16, value: u8, offset: u64, expected: u8) -> Result<u64, String> {
    if (rip, port, value) != (GPA + offset, 0xe9, expected) {
        return Err(format!(
            "unexpected guest I/O rip={rip:#x} port={port:#x} value={value}"
        ));
    }
    Ok(rip + 2)
}

// WHV_CAPABILITY_FEATURES starts with PartialUnmap, LocalApicEmulation, Xsave,
// DirtyPageTracking. Use the SDK layout, independent of upstream enum values.
fn features(bits: u64) -> (bool, bool, bool) {
    (bits & 2 != 0, bits & 4 != 0, bits & 8 != 0)
}

fn profile(xapic: bool) -> Result<(), String> {
    let mut partition = Partition::create()?;
    partition.setup(xapic)?;
    let exit = partition.execute(xapic)?;
    partition.close()?;
    println!("PASS whp: xapic={xapic} vcpu=1 port=0xe9 values=42,43 exit={exit} teardown=ok");
    Ok(())
}

/// Verifies that the Windows Hypervisor Platform (WHP) is enabled and available.
pub fn ensure_whp_available() -> Result<(), String> {
    let mut present = 0i32;
    let mut written = 0u32;
    // SAFETY: HypervisorPresent returns a Windows BOOL in the caller's buffer.
    check("hypervisor capability", unsafe {
        WHvGetCapability(
            WHvCapabilityCodeHypervisorPresent,
            (&raw mut present).cast(),
            size_of::<i32>() as u32,
            &mut written,
        )
    })?;
    if present == 0 || written != 4 {
        return Err("Windows Hypervisor Platform hypervisor unavailable".to_owned());
    }
    Ok(())
}

pub fn probe() -> Result<(), String> {
    ensure_whp_available()?;
    let mut written = 0u32;
    profile(false)?;
    let mut bits = 0u64;
    // SAFETY: WHV_CAPABILITY_FEATURES is a 64-bit feature mask.
    check("WHP features", unsafe {
        WHvGetCapability(
            WHvCapabilityCodeFeatures,
            (&raw mut bits).cast(),
            size_of_val(&bits) as u32,
            &mut written,
        )
    })?;
    if written != 8 {
        return Err(format!("unexpected feature size {written}"));
    }
    let (apic, xsave, dirty) = features(bits);
    println!("features={bits:#x} local_apic={apic} xsave={xsave} dirty_tracking={dirty}");
    let mut banks = WHV_SYNTHETIC_PROCESSOR_FEATURES_BANKS::default();
    // SAFETY: query uses the matching SDK struct. Optional on older Windows.
    let hr = unsafe {
        WHvGetCapability(
            WHvCapabilityCodeSyntheticProcessorFeaturesBanks,
            (&raw mut banks).cast(),
            size_of_val(&banks) as u32,
            &mut written,
        )
    };
    if hr < 0 {
        println!("optional synthetic_features HRESULT=0x{hr:08x}");
    } else {
        println!(
            "synthetic_features bytes={written} banks={}",
            banks.BanksCount
        );
    }
    if apic {
        profile(true)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn feature_bits_are_independent() {
        assert_eq!(features(1), (false, false, false));
        assert_eq!(features(2), (true, false, false));
        assert_eq!(features(4), (false, true, false));
        assert_eq!(features(8), (false, false, true));
    }
    #[test]
    fn advances_only_for_the_expected_out() {
        assert_eq!(after_out(GPA + 2, 0xe9, 42, 2, 42).unwrap(), GPA + 4);
        assert_eq!(after_out(GPA + 5, 0xe9, 43, 5, 43).unwrap(), GPA + 7);
        assert!(after_out(GPA, 0xe9, 42, 2, 42).is_err());
        assert!(after_out(GPA + 2, 0xe8, 42, 2, 42).is_err());
        assert!(after_out(GPA + 2, 0xe9, 41, 2, 42).is_err());
    }

    #[test]
    fn preserves_hresult_context() {
        assert_eq!(check("map", -1).unwrap_err(), "map HRESULT=0xffffffff");
        assert!(check("map", 0).is_ok());
    }
}
