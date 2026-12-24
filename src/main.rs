//! Reims VMM: Windows x64 WHP smoke probe (M1) and SMP + VirtIO Linux VM runner (M2/M3).

mod acpi;
mod android_bootconfig;
mod boot;
mod cloud_init;
mod control;
mod devices;
#[cfg(all(windows, target_arch = "x86_64"))]
mod display_window;
mod memory;
mod net;
#[cfg(all(windows, target_arch = "x86_64"))]
mod vm;
#[cfg(all(windows, target_arch = "x86_64"))]
mod whp;

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use control::ControlSpec;
use devices::virtio::VirtioTransportKind;
use devices::virtio::blk::DiskSpec;
#[cfg(all(windows, target_arch = "x86_64"))]
use devices::virtio::gpu::GpuBackendKind;
use net::{DEFAULT_GUEST_MAC, NetConfig, PortForwardSpec, parse_mac};

const DEFAULT_CMDLINE: &str = "console=ttyS0,115200n8 earlycon=uart8250,io,0x3f8,115200n8";
const MAX_CPUS: u8 = 8;

/// Standardized CLI/VMM exit codes.
const EXIT_OK: u8 = 0;
const EXIT_RUNTIME_ERR: u8 = 1;
const EXIT_CLI_ERR: u8 = 2;
const EXIT_WHP_UNAVAILABLE: u8 = 3;
const EXIT_REBOOT: u8 = 10;

enum AppError {
    Cli(String),
    WhpUnavailable(String),
    Runtime(String),
}

impl AppError {
    fn exit_code(&self) -> ExitCode {
        match self {
            Self::Cli(_) => ExitCode::from(EXIT_CLI_ERR),
            Self::WhpUnavailable(_) => ExitCode::from(EXIT_WHP_UNAVAILABLE),
            Self::Runtime(_) => ExitCode::from(EXIT_RUNTIME_ERR),
        }
    }

    fn message(&self) -> &str {
        match self {
            Self::Cli(m) | Self::WhpUnavailable(m) | Self::Runtime(m) => m,
        }
    }
}

fn print_usage() {
    eprintln!(
        "Usage:
  reims-vmm [probe]
      Run the M1 Windows Hypervisor Platform smoke probe (no external images).

  reims-vmm boot --kernel <path> [options]
      Boot an x86_64 Linux bzImage directly on WHP with serial console on COM1.

Options:
  --kernel <path>                    Path to Linux bzImage (required unless --firmware-code is set)
  --firmware-code <path>             Path to UEFI firmware code (e.g. OVMF_CODE_4M.fd or OVMF.fd)
  --firmware-vars <path>             Optional UEFI NVRAM vars file (e.g. OVMF_VARS_4M.fd)
  --initrd <path>                    Path to initial ramdisk (optional, e.g. initrd.gz)
  --bootconfig <path>                Append Linux/Android bootconfig file to initrd
  --bootconfig-param <line>          Append one bootconfig line (repeatable, e.g. k = v)
  --cmdline <string>                 Kernel command line
                                     (default: \"{DEFAULT_CMDLINE}\")
  --cpus <N>                         Number of virtual CPUs, 1..={MAX_CPUS} (default: 1)
  --memory-mib <MiB>                 Guest RAM size in MiB (default: 1024)
  --disk <path>[,ro]                 Attach RAW disk via virtio-blk (repeatable)
  --cloud-init-user-data <path>      Attach NoCloud ISO-9660 CIDATA disk with user-data
  --cloud-init-meta-data <path>      Optional meta-data for CIDATA seed disk
  --cloud-init-network-config <path> Optional network-config for CIDATA seed disk
  --net                              Enable virtio-net user-mode networking (10.0.2.0/24)
  --mac <xx:xx:xx:xx:xx:xx>          Guest MAC address (implies --net; default 52:54:00:12:34:56)
  --port-forward <[127.0.0.1:]h:g>   Forward TCP 127.0.0.1:h -> guest:g (repeatable, implies --net)
  --no-rng                           Disable default virtio-rng entropy device
  --gpu                              Enable virtio-gpu + virtio-input (default 1280x720, implies PCI)
  --display <WxH>                    Enable virtio-gpu with custom resolution (e.g. 1280x720)
  --gpu-backend <auto|2d|virgl>      virtio-gpu backend (implies --gpu; default: auto)
                                     auto:  VirGL 3D when libvirglrenderer-1.dll works, else 2d
                                     2d:    built-in software scanout, no external libraries
                                     virgl: VirGL 3D, fail if it cannot be initialized
  --window                           Open a native interactive Windows display window (implies --gpu)
  --window-title <title>             Custom title for --window (default: 'Reims VMM')
  --screenshot-out <path.png>        Save final virtio-gpu framebuffer PNG on VM exit
  --virtio-transport <mmio|pci>      VirtIO transport bus (default: mmio; pci enables PCIe ECAM)
  --control <spec>                   Control Plane RPC v1: 'stdio' or 'pipe:\\\\.\\pipe\\<name>'
  --serial-log <path>                Write/append guest COM1 TX output to file
  --quiet-serial                     Suppress printing COM1 TX output to host stdout
  --timeout-secs <secs>              Stop VM automatically after N seconds
  --expect <text>                    Stop VM with success once serial output contains <text>
  --send <text>                      Send literal text to COM1 (supports \\r, \\n, \\xNN)
  --send-after <pat=txt>             Wait until serial contains <pat>, then send <txt>
  --send-delay-ms <ms>               Delay before sending scripted input (default: 500)
  --non-interactive                  Do not attach stdin / raw console mode
  --verbose                          Print boot layout, devices, and unhandled MSR diagnostics

Exit codes:
  0  Clean stop (poweroff / expect matched / escape / force stop)
  1  VMM runtime error
  2  CLI / configuration error
  3  Windows Hypervisor Platform (WHP) unavailable
  10 Guest requested reboot"
    );
}

fn parse_display(raw: &str) -> Result<(u32, u32), String> {
    let (w_s, h_s) = raw
        .split_once('x')
        .or_else(|| raw.split_once('X'))
        .ok_or_else(|| format!("invalid --display {raw:?}: expected <W>x<H>, e.g. 1280x720"))?;
    let w: u32 = w_s
        .parse()
        .map_err(|e| format!("invalid --display width {w_s:?}: {e}"))?;
    let h: u32 = h_s
        .parse()
        .map_err(|e| format!("invalid --display height {h_s:?}: {e}"))?;
    if !(320..=4096).contains(&w) || !(240..=4096).contains(&h) {
        return Err(format!(
            "invalid --display {w}x{h}: width must be 320..=4096 and height 240..=4096"
        ));
    }
    Ok((w, h))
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
fn run_boot_cli(args: &[String]) -> Result<ExitCode, AppError> {
    let mut kernel_path: Option<PathBuf> = None;
    let mut firmware_code_path: Option<PathBuf> = None;
    let mut firmware_vars_path: Option<PathBuf> = None;
    let mut initrd_path: Option<PathBuf> = None;
    let mut bootconfig_path: Option<PathBuf> = None;
    let mut bootconfig_params: Vec<String> = Vec::new();
    let mut cmdline = DEFAULT_CMDLINE.to_owned();
    let mut vcpu_count: u8 = 1;
    let mut memory_mib: usize = 1024;
    let mut disks: Vec<DiskSpec> = Vec::new();
    let mut ci_user_data_path: Option<PathBuf> = None;
    let mut ci_meta_data_path: Option<PathBuf> = None;
    let mut ci_net_cfg_path: Option<PathBuf> = None;
    let mut enable_net = false;
    let mut guest_mac = DEFAULT_GUEST_MAC;
    let mut port_forwards: Vec<PortForwardSpec> = Vec::new();
    let mut enable_rng = true;
    let mut display: Option<(u32, u32)> = None;
    let mut gpu_backend = GpuBackendKind::default();
    let mut enable_window = false;
    let mut window_title = "Reims VMM".to_owned();
    let mut screenshot_out: Option<PathBuf> = None;
    let mut virtio_transport = VirtioTransportKind::Mmio;
    let mut control: Option<ControlSpec> = None;
    let mut serial_log: Option<PathBuf> = None;
    let mut quiet_serial = false;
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
                kernel_path =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        AppError::Cli("--kernel requires a path".to_owned())
                    })?));
            }
            "--firmware-code" => {
                i += 1;
                firmware_code_path =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        AppError::Cli("--firmware-code requires a path".to_owned())
                    })?));
            }
            "--firmware-vars" => {
                i += 1;
                firmware_vars_path =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        AppError::Cli("--firmware-vars requires a path".to_owned())
                    })?));
            }
            "--initrd" => {
                i += 1;
                initrd_path =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        AppError::Cli("--initrd requires a path".to_owned())
                    })?));
            }
            "--bootconfig" => {
                i += 1;
                bootconfig_path =
                    Some(PathBuf::from(args.get(i).ok_or_else(|| {
                        AppError::Cli("--bootconfig requires a path".to_owned())
                    })?));
            }
            "--bootconfig-param" => {
                i += 1;
                let line = args.get(i).ok_or_else(|| {
                    AppError::Cli("--bootconfig-param requires a key=value line".to_owned())
                })?;
                bootconfig_params.push(line.clone());
            }
            "--cmdline" => {
                i += 1;
                cmdline = args
                    .get(i)
                    .ok_or_else(|| AppError::Cli("--cmdline requires a string".to_owned()))?
                    .clone();
            }
            "--cpus" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| AppError::Cli("--cpus requires a number (1..=8)".to_owned()))?;
                vcpu_count = parse_cpus(raw).map_err(AppError::Cli)?;
            }
            "--memory-mib" => {
                i += 1;
                memory_mib = args
                    .get(i)
                    .ok_or_else(|| AppError::Cli("--memory-mib requires a number".to_owned()))?
                    .parse()
                    .map_err(|e| AppError::Cli(format!("invalid --memory-mib: {e}")))?;
            }
            "--disk" => {
                i += 1;
                let spec = args
                    .get(i)
                    .ok_or_else(|| AppError::Cli("--disk requires <path>[,ro]".to_owned()))?;
                disks.push(DiskSpec::parse(spec).map_err(AppError::Cli)?);
            }
            "--cloud-init-user-data" => {
                i += 1;
                ci_user_data_path = Some(PathBuf::from(args.get(i).ok_or_else(|| {
                    AppError::Cli("--cloud-init-user-data requires a path".to_owned())
                })?));
            }
            "--cloud-init-meta-data" => {
                i += 1;
                ci_meta_data_path = Some(PathBuf::from(args.get(i).ok_or_else(|| {
                    AppError::Cli("--cloud-init-meta-data requires a path".to_owned())
                })?));
            }
            "--cloud-init-network-config" => {
                i += 1;
                ci_net_cfg_path = Some(PathBuf::from(args.get(i).ok_or_else(|| {
                    AppError::Cli("--cloud-init-network-config requires a path".to_owned())
                })?));
            }
            "--net" => enable_net = true,
            "--mac" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| AppError::Cli("--mac requires xx:xx:xx:xx:xx:xx".to_owned()))?;
                guest_mac = parse_mac(raw).map_err(AppError::Cli)?;
                enable_net = true;
            }
            "--port-forward" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    AppError::Cli(
                        "--port-forward requires [127.0.0.1:]<host_port>:<guest_port>".to_owned(),
                    )
                })?;
                port_forwards.push(PortForwardSpec::parse(raw).map_err(AppError::Cli)?);
                enable_net = true;
            }
            "--no-rng" => enable_rng = false,
            "--gpu" => {
                if display.is_none() {
                    display = Some((1280, 720));
                }
            }
            "--display" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| AppError::Cli("--display requires <W>x<H>".to_owned()))?;
                display = Some(parse_display(raw).map_err(AppError::Cli)?);
            }
            "--gpu-backend" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    AppError::Cli("--gpu-backend requires 'auto', '2d' or 'virgl'".to_owned())
                })?;
                gpu_backend = GpuBackendKind::parse(raw).map_err(AppError::Cli)?;
                if display.is_none() {
                    display = Some((1280, 720));
                }
            }
            "--window" => {
                enable_window = true;
                if display.is_none() {
                    display = Some((1280, 720));
                }
            }
            "--window-title" => {
                i += 1;
                window_title = args
                    .get(i)
                    .ok_or_else(|| AppError::Cli("--window-title requires a string".to_owned()))?
                    .clone();
            }
            "--screenshot-out" => {
                i += 1;
                screenshot_out = Some(PathBuf::from(args.get(i).ok_or_else(|| {
                    AppError::Cli("--screenshot-out requires a path".to_owned())
                })?));
            }
            "--virtio-transport" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    AppError::Cli("--virtio-transport requires 'mmio' or 'pci'".to_owned())
                })?;
                virtio_transport = match raw.as_str() {
                    "mmio" => VirtioTransportKind::Mmio,
                    "pci" => VirtioTransportKind::Pci,
                    other => {
                        return Err(AppError::Cli(format!(
                            "invalid --virtio-transport {other:?} (expected 'mmio' or 'pci')"
                        )));
                    }
                };
            }
            "--control" => {
                i += 1;
                let raw = args.get(i).ok_or_else(|| {
                    AppError::Cli(
                        "--control requires 'stdio' or 'pipe:\\\\.\\pipe\\<name>'".to_owned(),
                    )
                })?;
                control = Some(ControlSpec::parse(raw).map_err(AppError::Cli)?);
            }
            "--serial-log" => {
                i += 1;
                serial_log = Some(PathBuf::from(args.get(i).ok_or_else(|| {
                    AppError::Cli("--serial-log requires a path".to_owned())
                })?));
            }
            "--quiet-serial" => quiet_serial = true,
            "--timeout-secs" => {
                i += 1;
                timeout_secs = Some(
                    args.get(i)
                        .ok_or_else(|| {
                            AppError::Cli("--timeout-secs requires a number".to_owned())
                        })?
                        .parse()
                        .map_err(|e| AppError::Cli(format!("invalid --timeout-secs: {e}")))?,
                );
            }
            "--expect" => {
                i += 1;
                expect = Some(
                    args.get(i)
                        .ok_or_else(|| AppError::Cli("--expect requires text".to_owned()))?
                        .clone(),
                );
            }
            "--send" => {
                i += 1;
                pending_sends.push((
                    None,
                    args.get(i)
                        .ok_or_else(|| AppError::Cli("--send requires text".to_owned()))?
                        .clone(),
                ));
            }
            "--send-after" => {
                i += 1;
                let spec = args.get(i).ok_or_else(|| {
                    AppError::Cli("--send-after requires <pattern>=<text>".to_owned())
                })?;
                let (pat, txt) = spec.split_once('=').ok_or_else(|| {
                    AppError::Cli("--send-after must be formatted as <pattern>=<text>".to_owned())
                })?;
                pending_sends.push((Some(pat.to_owned()), txt.to_owned()));
            }
            "--send-delay-ms" => {
                i += 1;
                send_delay_ms = args
                    .get(i)
                    .ok_or_else(|| {
                        AppError::Cli("--send-delay-ms requires milliseconds".to_owned())
                    })?
                    .parse()
                    .map_err(|e| AppError::Cli(format!("invalid --send-delay-ms: {e}")))?;
            }
            "--non-interactive" => non_interactive = true,
            "--verbose" => verbose = true,
            "--help" | "-h" => {
                print_usage();
                return Ok(ExitCode::from(EXIT_OK));
            }
            other => return Err(AppError::Cli(format!("unknown option: {other}"))),
        }
        i += 1;
    }

    if kernel_path.is_some() && firmware_code_path.is_some() {
        return Err(AppError::Cli(
            "--kernel and --firmware-code are mutually exclusive".to_owned(),
        ));
    }
    if kernel_path.is_none() && firmware_code_path.is_none() {
        return Err(AppError::Cli(
            "either --kernel or --firmware-code is required".to_owned(),
        ));
    }

    let mut scripted_inputs = Vec::with_capacity(pending_sends.len());
    for (pat, txt) in pending_sends {
        scripted_inputs.push(vm::ScriptedInput {
            after_expect: pat,
            delay: Duration::from_millis(send_delay_ms),
            bytes: unescape_input(&txt).map_err(AppError::Cli)?,
        });
    }

    // Check WHP availability before loading large kernel/initrd/firmware blobs into memory.
    whp::ensure_whp_available().map_err(AppError::WhpUnavailable)?;

    let boot = if let Some(fw_code_path) = firmware_code_path {
        let code = fs::read(&fw_code_path).map_err(|e| {
            AppError::Runtime(format!(
                "failed to read --firmware-code {}: {e}",
                fw_code_path.display()
            ))
        })?;
        let vars = match firmware_vars_path {
            Some(ref p) => Some(fs::read(p).map_err(|e| {
                AppError::Runtime(format!(
                    "failed to read --firmware-vars {}: {e}",
                    p.display()
                ))
            })?),
            None => None,
        };
        vm::BootSource::UefiFirmware { code, vars }
    } else {
        let kernel_path = kernel_path.unwrap();
        let bzimage = fs::read(&kernel_path).map_err(|e| {
            AppError::Runtime(format!(
                "failed to read kernel {}: {e}",
                kernel_path.display()
            ))
        })?;
        let mut initrd = match initrd_path {
            Some(p) => Some(fs::read(&p).map_err(|e| {
                AppError::Runtime(format!("failed to read initrd {}: {e}", p.display()))
            })?),
            None => None,
        };

        if bootconfig_path.is_some() || !bootconfig_params.is_empty() {
            let mut bc_text = String::new();
            if let Some(p) = bootconfig_path {
                let file_text = fs::read_to_string(&p).map_err(|e| {
                    AppError::Runtime(format!("failed to read --bootconfig {}: {e}", p.display()))
                })?;
                bc_text.push_str(&file_text);
                if !bc_text.is_empty() && !bc_text.ends_with('\n') {
                    bc_text.push('\n');
                }
            }
            for line in bootconfig_params {
                bc_text.push_str(&line);
                bc_text.push('\n');
            }
            let base_initrd = initrd.take().unwrap_or_default();
            initrd = Some(
                android_bootconfig::append_bootconfig(&base_initrd, &bc_text)
                    .map_err(AppError::Cli)?,
            );
            cmdline = android_bootconfig::ensure_cmdline_bootconfig(&cmdline);
        }
        vm::BootSource::DirectLinux {
            bzimage,
            initrd,
            cmdline,
        }
    };

    let cloud_init_iso = if ci_user_data_path.is_some()
        || ci_meta_data_path.is_some()
        || ci_net_cfg_path.is_some()
    {
        let user_data = match ci_user_data_path {
            Some(p) => fs::read(&p).map_err(|e| {
                AppError::Runtime(format!(
                    "failed to read --cloud-init-user-data {}: {e}",
                    p.display()
                ))
            })?,
            None => Vec::new(),
        };
        let meta_data = match ci_meta_data_path {
            Some(p) => fs::read(&p).map_err(|e| {
                AppError::Runtime(format!(
                    "failed to read --cloud-init-meta-data {}: {e}",
                    p.display()
                ))
            })?,
            None => cloud_init::DEFAULT_META_DATA.as_bytes().to_vec(),
        };
        let network_config = match ci_net_cfg_path {
            Some(p) => Some(fs::read(&p).map_err(|e| {
                AppError::Runtime(format!(
                    "failed to read --cloud-init-network-config {}: {e}",
                    p.display()
                ))
            })?),
            None => None,
        };
        Some(
            cloud_init::build_nocloud_seed(&user_data, &meta_data, network_config.as_deref())
                .map_err(AppError::Runtime)?,
        )
    } else {
        None
    };

    let net_cfg = if enable_net {
        Some(NetConfig {
            guest_mac,
            port_forwards,
        })
    } else {
        None
    };

    let stdio_control = matches!(control, Some(ControlSpec::Stdio));
    let interactive = !non_interactive
        && !quiet_serial
        && !stdio_control
        && expect.is_none()
        && scripted_inputs.is_empty();
    let report = vm::run_linux_vm(vm::LinuxVmConfig {
        boot,
        memory_mib,
        vcpu_count,
        disks,
        cloud_init_iso,
        net: net_cfg,
        enable_rng,
        display,
        gpu_backend,
        window: enable_window.then_some(window_title),
        screenshot_out,
        virtio_transport,
        control,
        serial_log,
        quiet_serial,
        timeout: timeout_secs.map(Duration::from_secs),
        expect: expect.clone(),
        scripted_inputs,
        interactive,
        verbose,
    })
    .map_err(AppError::Runtime)?;

    eprintln!(
        "\n[reims-vmm] stopped: reason={:?} elapsed={:.2}s vm_exits={} serial_bytes={} display_frames={}",
        report.reason,
        report.elapsed.as_secs_f64(),
        report.exit_count,
        report.captured_output.len(),
        report.display_frames
    );

    if expect.is_some() && report.reason != vm::VmExitReason::ExpectedMatched {
        return Err(AppError::Runtime(format!(
            "expected pattern not observed before exit ({:?})",
            report.reason
        )));
    }

    let code = match report.reason {
        vm::VmExitReason::Reboot => EXIT_REBOOT,
        vm::VmExitReason::PowerOff
        | vm::VmExitReason::ExpectedMatched
        | vm::VmExitReason::UserEscape
        | vm::VmExitReason::ForceStop
        | vm::VmExitReason::Halted
        | vm::VmExitReason::Timeout => EXIT_OK,
    };
    Ok(ExitCode::from(code))
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result: Result<ExitCode, AppError> = match args.first().map(String::as_str) {
        None | Some("probe") => {
            #[cfg(all(windows, target_arch = "x86_64"))]
            {
                whp::ensure_whp_available()
                    .map_err(AppError::WhpUnavailable)
                    .and_then(|()| whp::probe().map_err(AppError::Runtime))
                    .map(|()| ExitCode::from(EXIT_OK))
            }
            #[cfg(not(all(windows, target_arch = "x86_64")))]
            {
                Err(AppError::WhpUnavailable("requires Windows x64".to_owned()))
            }
        }
        Some("boot") => {
            #[cfg(all(windows, target_arch = "x86_64"))]
            {
                run_boot_cli(&args[1..])
            }
            #[cfg(not(all(windows, target_arch = "x86_64")))]
            {
                Err(AppError::WhpUnavailable("requires Windows x64".to_owned()))
            }
        }
        Some("--help" | "-h" | "help") => {
            print_usage();
            Ok(ExitCode::from(EXIT_OK))
        }
        Some(other) => {
            print_usage();
            Err(AppError::Cli(format!("unknown command: {other}")))
        }
    };

    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("FAIL reims-vmm: {}", e.message());
            e.exit_code()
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

    #[test]
    fn validates_display_resolution() {
        assert_eq!(parse_display("1280x720").unwrap(), (1280, 720));
        assert_eq!(parse_display("1920X1080").unwrap(), (1920, 1080));
        assert!(parse_display("100x100").is_err());
        assert!(parse_display("1280").is_err());
    }
}
