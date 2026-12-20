//! Reims VMM: Windows x64 WHP smoke probe (M1) and SMP + VirtIO Linux VM runner (M2/M3).

mod acpi;
mod boot;
mod devices;
mod memory;
#[cfg(all(windows, target_arch = "x86_64"))]
mod vm;
#[cfg(all(windows, target_arch = "x86_64"))]
mod whp;

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use devices::virtio::blk::DiskSpec;

const DEFAULT_CMDLINE: &str = "console=ttyS0,115200n8 earlycon=uart8250,io,0x3f8,115200n8";
const MAX_CPUS: u8 = 8;

fn print_usage() {
    eprintln!(
        "Usage:
  reims-vmm [probe]
      Run the M1 Windows Hypervisor Platform smoke probe (no external images).

  reims-vmm boot --kernel <path> [options]
      Boot an x86_64 Linux bzImage directly on WHP with serial console on COM1.

Options:
  --kernel <path>         Path to Linux bzImage (required)
  --initrd <path>         Path to initial ramdisk (optional, e.g. initrd.gz)
  --cmdline <string>      Kernel command line
                          (default: \"{DEFAULT_CMDLINE}\")
  --cpus <N>              Number of virtual CPUs, 1..={MAX_CPUS} (default: 1)
  --memory-mib <MiB>      Guest RAM size in MiB (default: 1024)
  --disk <path>[,ro]      Attach RAW disk via virtio-blk (repeatable: /dev/vda, /dev/vdb, ...)
  --no-rng                Disable default virtio-rng entropy device
  --timeout-secs <secs>   Stop VM automatically after N seconds
  --expect <text>         Stop VM with success once serial output contains <text>
  --send <text>           Send literal text to COM1 (supports \\r, \\n, \\xNN)
  --send-after <pat=txt>  Wait until serial contains <pat>, then send <txt>
  --send-delay-ms <ms>    Delay before sending scripted input (default: 500)
  --non-interactive       Do not attach stdin / raw console mode
  --verbose               Print boot layout, SMP INIT/SIPI, and unhandled MSR diagnostics"
    );
}

fn parse_cpus(raw: &str) -> Result<u8, String> {
    let n: u8 = raw
        .parse()
        .map_err(|e| format!("invalid --cpus {raw:?}: {e}"))?;
    if !(1..=MAX_CPUS).contains(&n) {
        return Err(format!(
            "invalid --cpus {n}: must be in range 1..={MAX_CPUS}"
        ));
    }
    Ok(n)
}

fn unescape_input(raw: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('r') => out.push(b'\r'),
                Some('n') => out.push(b'\n'),
                Some('t') => out.push(b'\t'),
                Some('\\') => out.push(b'\\'),
                Some('e') => out.push(0x1B),
                Some('x') => {
                    let h1 = chars.next().ok_or("incomplete \\x escape")?;
                    let h2 = chars.next().ok_or("incomplete \\x escape")?;
                    let hex = format!("{h1}{h2}");
                    let val = u8::from_str_radix(&hex, 16)
                        .map_err(|_| format!("invalid hex escape \\x{hex}"))?;
                    out.push(val);
                }
                Some(other) => {
                    out.push(b'\\');
                    out.extend_from_slice(other.encode_utf8(&mut [0; 4]).as_bytes());
                }
                None => out.push(b'\\'),
            }
        } else {
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
    Ok(out)
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn run_boot_cli(args: &[String]) -> Result<(), String> {
    let mut kernel_path: Option<PathBuf> = None;
    let mut initrd_path: Option<PathBuf> = None;
    let mut cmdline = DEFAULT_CMDLINE.to_owned();
    let mut vcpu_count: u8 = 1;
    let mut memory_mib: usize = 1024;
    let mut disks: Vec<DiskSpec> = Vec::new();
    let mut enable_rng = true;
    let mut timeout_secs: Option<u64> = None;
    let mut expect: Option<String> = None;
    let mut send_delay_ms: u64 = 500;
    let mut pending_sends: Vec<(Option<String>, String)> = Vec::new();
    let mut non_interactive = false;
    let mut verbose = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--kernel" => {
                i += 1;
                kernel_path = Some(PathBuf::from(
                    args.get(i).ok_or("--kernel requires a path")?,
                ));
            }
            "--initrd" => {
                i += 1;
                initrd_path = Some(PathBuf::from(
                    args.get(i).ok_or("--initrd requires a path")?,
                ));
            }
            "--cmdline" => {
                i += 1;
                cmdline = args.get(i).ok_or("--cmdline requires a string")?.clone();
            }
            "--cpus" => {
                i += 1;
                let raw = args.get(i).ok_or("--cpus requires a number (1..=8)")?;
                vcpu_count = parse_cpus(raw)?;
            }
            "--memory-mib" => {
                i += 1;
                memory_mib = args
                    .get(i)
                    .ok_or("--memory-mib requires a number")?
                    .parse()
                    .map_err(|e| format!("invalid --memory-mib: {e}"))?;
            }
            "--disk" => {
                i += 1;
                let spec = args.get(i).ok_or("--disk requires <path>[,ro]")?;
                disks.push(DiskSpec::parse(spec)?);
            }
            "--no-rng" => enable_rng = false,
            "--timeout-secs" => {
                i += 1;
                timeout_secs = Some(
                    args.get(i)
                        .ok_or("--timeout-secs requires a number")?
                        .parse()
                        .map_err(|e| format!("invalid --timeout-secs: {e}"))?,
                );
            }
            "--expect" => {
                i += 1;
                expect = Some(args.get(i).ok_or("--expect requires text")?.clone());
            }
            "--send" => {
                i += 1;
                pending_sends.push((None, args.get(i).ok_or("--send requires text")?.clone()));
            }
            "--send-after" => {
                i += 1;
                let spec = args
                    .get(i)
                    .ok_or("--send-after requires <pattern>=<text>")?;
                let (pat, txt) = spec
                    .split_once('=')
                    .ok_or("--send-after must be formatted as <pattern>=<text>")?;
                pending_sends.push((Some(pat.to_owned()), txt.to_owned()));
            }
            "--send-delay-ms" => {
                i += 1;
                send_delay_ms = args
                    .get(i)
                    .ok_or("--send-delay-ms requires milliseconds")?
                    .parse()
                    .map_err(|e| format!("invalid --send-delay-ms: {e}"))?;
            }
            "--non-interactive" => non_interactive = true,
            "--verbose" => verbose = true,
            "--help" | "-h" => {
                print_usage();
                return Ok(());
            }
            other => return Err(format!("unknown option: {other}")),
        }
        i += 1;
    }

    let kernel_path = kernel_path.ok_or("--kernel is required")?;
    let bzimage = fs::read(&kernel_path)
        .map_err(|e| format!("failed to read kernel {}: {e}", kernel_path.display()))?;
    let initrd = match initrd_path {
        Some(p) => {
            Some(fs::read(&p).map_err(|e| format!("failed to read initrd {}: {e}", p.display()))?)
        }
        None => None,
    };

    let mut scripted_inputs = Vec::with_capacity(pending_sends.len());
    for (pat, txt) in pending_sends {
        scripted_inputs.push(vm::ScriptedInput {
            after_expect: pat,
            delay: Duration::from_millis(send_delay_ms),
            bytes: unescape_input(&txt)?,
        });
    }

    let interactive = !non_interactive && expect.is_none() && scripted_inputs.is_empty();
    let report = vm::run_linux_vm(vm::LinuxVmConfig {
        bzimage,
        initrd,
        cmdline,
        memory_mib,
        vcpu_count,
        disks,
        enable_rng,
        timeout: timeout_secs.map(Duration::from_secs),
        expect: expect.clone(),
        scripted_inputs,
        interactive,
        verbose,
    })?;

    eprintln!(
        "\n[reims-vmm] stopped: reason={:?} elapsed={:.2}s vm_exits={} serial_bytes={}",
        report.reason,
        report.elapsed.as_secs_f64(),
        report.exit_count,
        report.captured_output.len()
    );

    if expect.is_some() && report.reason != vm::VmExitReason::ExpectedMatched {
        return Err(format!(
            "expected pattern not observed before exit ({:?})",
            report.reason
        ));
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result: Result<(), String> = match args.first().map(String::as_str) {
        None | Some("probe") => {
            #[cfg(all(windows, target_arch = "x86_64"))]
            {
                whp::probe()
            }
            #[cfg(not(all(windows, target_arch = "x86_64")))]
            {
                Err("requires Windows x64".to_owned())
            }
        }
        Some("boot") => {
            #[cfg(all(windows, target_arch = "x86_64"))]
            {
                run_boot_cli(&args[1..])
            }
            #[cfg(not(all(windows, target_arch = "x86_64")))]
            {
                Err("requires Windows x64".to_owned())
            }
        }
        Some("--help" | "-h" | "help") => {
            print_usage();
            Ok(())
        }
        Some(other) => {
            print_usage();
            Err(format!("unknown command: {other}"))
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("FAIL reims-vmm: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_scripted_serial_input() {
        assert_eq!(unescape_input("2\\r\\n").unwrap(), b"2\r\n");
        assert_eq!(unescape_input("\\x012\\e").unwrap(), &[0x01, b'2', 0x1B]);
        assert!(unescape_input("\\x1").is_err());
    }

    #[test]
    fn validates_cpus_range() {
        assert_eq!(parse_cpus("1").unwrap(), 1);
        assert_eq!(parse_cpus("8").unwrap(), 8);
        assert!(parse_cpus("0").is_err());
        assert!(parse_cpus("9").is_err());
        assert!(parse_cpus("abc").is_err());
    }
}
