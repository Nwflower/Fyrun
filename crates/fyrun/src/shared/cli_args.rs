//! Shared CLI exit codes, top-level error type, usage text, and `boot` argument parsing.

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
use fyrun_control::protocol::ControlEndpointSpec;
#[cfg(any(all(windows, target_arch = "x86_64"), test))]
use fyrun_devices::virtio::GpuBackendKind;
#[cfg(any(all(windows, target_arch = "x86_64"), test))]
use fyrun_host::net::{DEFAULT_GUEST_MAC, PortForwardSpec, parse_mac};

pub(crate) const EXIT_OK: u8 = 0;
pub(crate) const EXIT_RUNTIME_ERR: u8 = 1;
pub(crate) const EXIT_CLI_ERR: u8 = 2;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) const EXIT_TIMEOUT: u8 = 3;
pub(crate) const EXIT_WHP_UNAVAILABLE: u8 = 3;
pub(crate) const EXIT_REBOOT: u8 = 10;

pub(crate) const MAX_VIRTIO_BLK_DISKS: usize = 4;
const DEFAULT_CMDLINE: &str = "console=ttyS0,115200n8 earlycon=uart8250,io,0x3f8,115200n8";
const DEFAULT_BOOT_MIB: usize = 1024;
const DEFAULT_SEND_DELAY_MS: u64 = 500;
const MAX_CPUS: u8 = 8;

/// Comma-safe block disk CLI argument (`<path>[,ro|,rw]`).
#[cfg(any(all(windows, target_arch = "x86_64"), test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiskArg {
    pub(crate) path: PathBuf,
    pub(crate) read_only: bool,
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
impl DiskArg {
    pub(crate) fn parse(spec: &str) -> Result<Self, String> {
        let (path_str, read_only) = if let Some(s) = spec.strip_suffix(",ro") {
            (s, true)
        } else if let Some(s) = spec.strip_suffix(",rw") {
            (s, false)
        } else {
            (spec, false)
        };
        if path_str.is_empty() {
            return Err(format!("invalid --disk specification (empty path): {spec}"));
        }
        Ok(Self {
            path: PathBuf::from(path_str),
            read_only,
        })
    }
}

#[derive(Debug)]
pub(crate) enum AppError {
    Cli(String),
    WhpUnavailable(String),
    Runtime(String),
}

impl AppError {
    pub(crate) fn exit_code(&self) -> ExitCode {
        match self {
            Self::Cli(_) => ExitCode::from(EXIT_CLI_ERR),
            Self::WhpUnavailable(_) => ExitCode::from(EXIT_WHP_UNAVAILABLE),
            Self::Runtime(_) => ExitCode::from(EXIT_RUNTIME_ERR),
        }
    }

    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Cli(m) | Self::WhpUnavailable(m) | Self::Runtime(m) => m,
        }
    }
}

pub(crate) fn print_usage() {
    eprintln!(
        "Usage:
  fyrun [probe]                WHP/KVM smoke probe (no external images)
  fyrun boot [options]         Boot Linux bzImage or OVMF on pure-Rust Q35 WHP
  fyrun img <cmd> [opts]       Native RAW/QCOW2 image tool ('fyrun img --help')
  fyrun hub <kind> [opts]      Local Ethernet, USB or RF hub ('fyrun hub --help')
  fyrun arm64 [options]        Cross-platform ARM64 vmapple runner ('fyrun arm64 --help')
  fyrun run [options]          Pure-Rust Q35/ARM64 runner ('fyrun run --arch arm64 --help')
  fyrun --version              Print version and exit

Boot options:
  --kernel <path>                    Linux bzImage (mutually exclusive with --firmware-code)
  --firmware-code <path>             UEFI firmware code (OVMF_CODE_4M.fd / OVMF.fd)
  --firmware-vars <path>             Optional UEFI NVRAM vars file
  --initrd <path>                    Optional initial ramdisk
  --bootconfig <path>                Append Linux/Android bootconfig file to initrd
  --bootconfig-param <line>          Append one bootconfig line (repeatable)
  --cmdline <string>                 Kernel command line (default: \"{DEFAULT_CMDLINE}\")
  --cpus <N>                         vCPUs, 1..={MAX_CPUS} (default: 1)
  --memory-mib <MiB>                 Guest RAM in MiB (default: {DEFAULT_BOOT_MIB})
  --disk <path>[,ro|,rw]             RAW/QCOW2 virtio-blk-pci (up to {MAX_VIRTIO_BLK_DISKS} total)
  --nvme <path>                      Read-only RAW/QCOW2 NVMe image (one)
  --cloud-init-user-data <path>      NoCloud ISO-9660 CIDATA user-data
  --cloud-init-meta-data <path>      Optional CIDATA meta-data
  --cloud-init-network-config <path> Optional CIDATA network-config
  --net                              Enable virtio-net user-mode NAT (10.0.2.0/24)
  --mac <xx:xx:xx:xx:xx:xx>          Guest MAC (implies --net; default 52:54:00:12:34:56)
  --port-forward <[127.0.0.1:]h:g>   Forward TCP 127.0.0.1:h -> guest:g (repeatable)
  --no-rng                           Disable default virtio-rng device
  --gpu / --display <WxH>            Enable virtio-gpu + input (default 1280x720)
  --gpu-backend <auto|2d|virgl>      virtio-gpu backend (implies --gpu; default: auto)
  --window / --window-title <title>  Open native display window (implies --gpu)
  --native-fullscreen                Open a borderless fullscreen window
  --exit-hotkey <chord>              Open window with native exit menu hotkey
  --load-state <path>                Restore a stopped Q35 snapshot before resume
  --save-state-on-exit <path>        Publish a new Q35 snapshot on exit
  --prefault-limit-mib <1..=65536>   Touch up to this much guest RAM before resume
  --screenshot-out <path.png>        Save final virtio-gpu framebuffer PNG on exit
  --virtio-transport <pci>           Q35 uses VirtIO-PCI ('mmio' is removed)
  --control <spec>                   Control Plane RPC v1: 'stdio' or 'pipe:\\\\.\\pipe\\<name>'
  --serial-log <path>                Append guest COM1 TX output to file
  --quiet-serial                     Suppress COM1 TX output on stdout
  --timeout-secs <secs>              Stop after N seconds (exit 3)
  --expect <text>                    Stop cleanly once COM1 contains <text>
  --send <text> / --send-after <p=t> Scripted COM1 input (supports \\r, \\n, \\xNN)
  --send-delay-ms <ms>               Delay before scripted input (default: {DEFAULT_SEND_DELAY_MS})
  --non-interactive                  Disable interactive raw console
  --verbose                          Print boot summary diagnostics

Exit codes: 0 clean stop, 1 runtime error, 2 CLI error, 3 timeout/hypervisor unavailable, 10 reboot"
    );
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
pub(crate) struct BootArgs {
    pub(crate) kernel_path: Option<PathBuf>,
    pub(crate) firmware_code_path: Option<PathBuf>,
    pub(crate) firmware_vars_path: Option<PathBuf>,
    pub(crate) initrd_path: Option<PathBuf>,
    pub(crate) bootconfig_path: Option<PathBuf>,
    pub(crate) bootconfig_params: Vec<String>,
    pub(crate) cmdline: String,
    pub(crate) vcpu_count: u8,
    pub(crate) memory_mib: usize,
    pub(crate) disks: Vec<DiskArg>,
    pub(crate) nvme: Option<PathBuf>,
    pub(crate) ci_user_data_path: Option<PathBuf>,
    pub(crate) ci_meta_data_path: Option<PathBuf>,
    pub(crate) ci_net_cfg_path: Option<PathBuf>,
    pub(crate) enable_net: bool,
    pub(crate) guest_mac: [u8; 6],
    pub(crate) port_forwards: Vec<PortForwardSpec>,
    pub(crate) enable_rng: bool,
    pub(crate) display: Option<(u32, u32)>,
    pub(crate) gpu_backend: GpuBackendKind,
    pub(crate) native: super::native_mode::BootOptions,
    pub(crate) window_title: String,
    pub(crate) screenshot_out: Option<PathBuf>,
    pub(crate) control: Option<ControlEndpointSpec>,
    pub(crate) serial_log: Option<PathBuf>,
    pub(crate) quiet_serial: bool,
    pub(crate) timeout_secs: Option<u64>,
    pub(crate) expect: Option<String>,
    pub(crate) send_delay_ms: u64,
    pub(crate) pending_sends: Vec<(Option<String>, String)>,
    pub(crate) non_interactive: bool,
    pub(crate) verbose: bool,
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
impl BootArgs {
    pub(crate) fn has_cloud_init(&self) -> bool {
        self.ci_user_data_path.is_some()
            || self.ci_meta_data_path.is_some()
            || self.ci_net_cfg_path.is_some()
    }
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
fn next_arg<'a>(args: &'a [String], i: &mut usize) -> Result<&'a str, AppError> {
    *i += 1;
    let flag = &args[*i - 1];
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| AppError::Cli(format!("{flag} requires a value")))
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
fn parse_u64(raw: &str, flag: &str) -> Result<u64, AppError> {
    raw.parse()
        .map_err(|e| AppError::Cli(format!("invalid {flag}: {e}")))
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
impl Default for BootArgs {
    fn default() -> Self {
        BootArgs {
            kernel_path: None,
            firmware_code_path: None,
            firmware_vars_path: None,
            initrd_path: None,
            bootconfig_path: None,
            bootconfig_params: Vec::new(),
            cmdline: DEFAULT_CMDLINE.to_owned(),
            vcpu_count: 1,
            memory_mib: DEFAULT_BOOT_MIB,
            disks: Vec::new(),
            nvme: None,
            ci_user_data_path: None,
            ci_meta_data_path: None,
            ci_net_cfg_path: None,
            enable_net: false,
            guest_mac: DEFAULT_GUEST_MAC,
            port_forwards: Vec::new(),
            enable_rng: true,
            display: None,
            gpu_backend: GpuBackendKind::default(),
            native: Default::default(),
            window_title: "FyRun".to_owned(),
            screenshot_out: None,
            control: None,
            serial_log: None,
            quiet_serial: false,
            timeout_secs: None,
            expect: None,
            send_delay_ms: DEFAULT_SEND_DELAY_MS,
            pending_sends: Vec::new(),
            non_interactive: false,
            verbose: false,
        }
    }
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
pub(crate) fn parse_boot_args(args: &[String]) -> Result<Option<BootArgs>, AppError> {
    let mut b = BootArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--kernel" => b.kernel_path = Some(PathBuf::from(next_arg(args, &mut i)?)),
            "--firmware-code" => {
                b.firmware_code_path = Some(PathBuf::from(next_arg(args, &mut i)?));
            }
            "--firmware-vars" => {
                b.firmware_vars_path = Some(PathBuf::from(next_arg(args, &mut i)?));
            }
            "--initrd" => b.initrd_path = Some(PathBuf::from(next_arg(args, &mut i)?)),
            "--bootconfig" => b.bootconfig_path = Some(PathBuf::from(next_arg(args, &mut i)?)),
            "--bootconfig-param" => b.bootconfig_params.push(next_arg(args, &mut i)?.to_owned()),
            "--cmdline" => b.cmdline = next_arg(args, &mut i)?.to_owned(),
            "--cpus" => {
                b.vcpu_count = parse_cpus(next_arg(args, &mut i)?).map_err(AppError::Cli)?
            }
            "--memory-mib" => {
                let mib = next_arg(args, &mut i)?
                    .parse::<usize>()
                    .map_err(|e| AppError::Cli(format!("invalid --memory-mib: {e}")))?;
                if mib == 0 {
                    return Err(AppError::Cli("--memory-mib must be > 0".to_owned()));
                }
                b.memory_mib = mib;
            }
            "--disk" => {
                b.disks
                    .push(DiskArg::parse(next_arg(args, &mut i)?).map_err(AppError::Cli)?);
            }
            "--nvme" => {
                if b.nvme
                    .replace(PathBuf::from(next_arg(args, &mut i)?))
                    .is_some()
                {
                    return Err(AppError::Cli("--nvme can be used only once".to_owned()));
                }
            }
            "--cloud-init-user-data" => {
                b.ci_user_data_path = Some(PathBuf::from(next_arg(args, &mut i)?));
            }
            "--cloud-init-meta-data" => {
                b.ci_meta_data_path = Some(PathBuf::from(next_arg(args, &mut i)?));
            }
            "--cloud-init-network-config" => {
                b.ci_net_cfg_path = Some(PathBuf::from(next_arg(args, &mut i)?));
            }
            "--net" => b.enable_net = true,
            "--mac" => {
                b.guest_mac = parse_mac(next_arg(args, &mut i)?).map_err(AppError::Cli)?;
                b.enable_net = true;
            }
            "--port-forward" => {
                let raw = next_arg(args, &mut i)?;
                b.port_forwards
                    .push(PortForwardSpec::parse(raw).map_err(AppError::Cli)?);
                b.enable_net = true;
            }
            "--no-rng" => b.enable_rng = false,
            "--gpu" => {
                b.display.get_or_insert((1280, 720));
            }
            "--display" => {
                b.display = Some(parse_display(next_arg(args, &mut i)?).map_err(AppError::Cli)?);
            }
            "--gpu-backend" => {
                let raw = next_arg(args, &mut i)?;
                b.gpu_backend =
                    GpuBackendKind::parse(raw).map_err(|e| AppError::Cli(e.to_string()))?;
                b.display.get_or_insert((1280, 720));
            }
            "--window-title" => b.window_title = next_arg(args, &mut i)?.to_owned(),
            "--screenshot-out" => b.screenshot_out = Some(PathBuf::from(next_arg(args, &mut i)?)),
            "--virtio-transport" => match next_arg(args, &mut i)? {
                "pci" => {}
                "mmio" => {
                    return Err(AppError::Cli(
                        "--virtio-transport mmio has been removed; Q35 uses VirtIO-PCI \
                         (omit --virtio-transport or pass 'pci')"
                            .to_owned(),
                    ));
                }
                other => {
                    return Err(AppError::Cli(format!(
                        "invalid --virtio-transport {other:?} (expected 'pci')"
                    )));
                }
            },
            "--control" => {
                let spec = ControlEndpointSpec::parse(next_arg(args, &mut i)?)
                    .map_err(|e| AppError::Cli(e.to_string()))?;
                #[cfg(windows)]
                if matches!(spec, ControlEndpointSpec::UnixSocket(_)) {
                    return Err(AppError::Cli(
                        "--control unix:<path> is not supported on Windows".to_owned(),
                    ));
                }
                b.control = Some(spec);
            }
            "--serial-log" => b.serial_log = Some(PathBuf::from(next_arg(args, &mut i)?)),
            "--quiet-serial" => b.quiet_serial = true,
            "--timeout-secs" => {
                b.timeout_secs = Some(parse_u64(next_arg(args, &mut i)?, "--timeout-secs")?);
            }
            "--expect" => b.expect = Some(next_arg(args, &mut i)?.to_owned()),
            "--send" => b
                .pending_sends
                .push((None, next_arg(args, &mut i)?.to_owned())),
            "--send-after" => {
                let spec = next_arg(args, &mut i)?;
                let (pat, txt) = spec.split_once('=').ok_or_else(|| {
                    AppError::Cli("--send-after must be formatted as <pattern>=<text>".to_owned())
                })?;
                b.pending_sends.push((Some(pat.to_owned()), txt.to_owned()));
            }
            "--send-delay-ms" => {
                b.send_delay_ms = parse_u64(next_arg(args, &mut i)?, "--send-delay-ms")?;
            }
            "--non-interactive" => b.non_interactive = true,
            "--verbose" => b.verbose = true,
            "--help" | "-h" => {
                print_usage();
                return Ok(None);
            }
            other => b.native.parse(other, || next_arg(args, &mut i))?,
        }
        i += 1;
    }
    if b.native.window.requested() {
        b.display.get_or_insert((1280, 720));
    }
    for path in [&b.native.load, &b.native.save].into_iter().flatten() {
        if [b.serial_log.as_ref(), b.screenshot_out.as_ref()].contains(&Some(path)) {
            return Err(AppError::Cli(
                "snapshot, serial and screenshot paths must be distinct".into(),
            ));
        }
    }
    validate_boot_args(&b)?;
    Ok(Some(b))
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
fn validate_boot_args(b: &BootArgs) -> Result<(), AppError> {
    if b.kernel_path.is_some() && b.firmware_code_path.is_some() {
        return Err(AppError::Cli(
            "--kernel and --firmware-code are mutually exclusive".into(),
        ));
    }
    if b.kernel_path.is_none() && b.firmware_code_path.is_none() {
        return Err(AppError::Cli(
            "either --kernel or --firmware-code is required".into(),
        ));
    }
    if b.firmware_vars_path.is_some() && b.firmware_code_path.is_none() {
        return Err(AppError::Cli(
            "--firmware-vars requires --firmware-code".into(),
        ));
    }
    let total_blk = b.disks.len() + usize::from(b.has_cloud_init());
    if total_blk > MAX_VIRTIO_BLK_DISKS {
        return Err(AppError::Cli(format!(
            "too many virtio-blk attachments ({total_blk}): max {MAX_VIRTIO_BLK_DISKS}"
        )));
    }
    Ok(())
}

pub(crate) fn parse_display(raw: &str) -> Result<(u32, u32), String> {
    let (w_s, h_s) = raw
        .split_once('x')
        .or_else(|| raw.split_once('X'))
        .ok_or_else(|| format!("invalid --display {raw:?}: expected <W>x<H>"))?;
    let w: u32 = w_s
        .parse()
        .map_err(|e| format!("invalid --display width {w_s:?}: {e}"))?;
    let h: u32 = h_s
        .parse()
        .map_err(|e| format!("invalid --display height {h_s:?}: {e}"))?;
    if !(320..=4096).contains(&w) || !(240..=4096).contains(&h) {
        return Err(format!("invalid --display {w}x{h}: out of range"));
    }
    Ok((w, h))
}

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
pub(crate) fn parse_cpus(raw: &str) -> Result<u8, String> {
    let n: u8 = raw
        .parse()
        .map_err(|e| format!("invalid --cpus {raw:?}: {e}"))?;
    if !(1..=MAX_CPUS).contains(&n) {
        return Err(format!("invalid --cpus {n}: must be 1..={MAX_CPUS}"));
    }
    Ok(n)
}

pub(crate) fn unescape_input(raw: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            continue;
        }
        match chars.next() {
            Some('r') => out.push(b'\r'),
            Some('n') => out.push(b'\n'),
            Some('t') => out.push(b'\t'),
            Some('\\') | None => out.push(b'\\'),
            Some('e') => out.push(0x1B),
            Some('x') => {
                let h1 = chars.next().ok_or("incomplete \\x escape")?;
                let h2 = chars.next().ok_or("incomplete \\x escape")?;
                let hex = format!("{h1}{h2}");
                if !h1.is_ascii_hexdigit() || !h2.is_ascii_hexdigit() {
                    return Err(format!("invalid hex escape \\x{hex}"));
                }
                out.push(
                    u8::from_str_radix(&hex, 16)
                        .map_err(|_| format!("invalid hex escape \\x{hex}"))?,
                );
            }
            Some(other) => {
                out.push(b'\\');
                out.extend_from_slice(other.encode_utf8(&mut [0; 4]).as_bytes());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }
    #[test]
    fn parses_valid_and_rejects_invalid_boot_args() {
        let ok = "--kernel bz --cpus 2 --port-forward 8080:80 --virtio-transport pci";
        let b = parse_boot_args(&words(ok)).expect("ok").expect("args");
        assert_eq!(
            (b.vcpu_count, b.enable_net, b.port_forwards.len()),
            (2, true, 1)
        );
        assert!(parse_boot_args(&words("--help")).expect("help").is_none());
        let mmio = parse_boot_args(&words("--kernel a --virtio-transport mmio"))
            .err()
            .expect("mmio rejected");
        assert!(mmio.message().contains("VirtIO-PCI"));
        for bad in [
            "",
            "--kernel a --firmware-code b",
            "--kernel a --unknown",
            "--kernel a --disk 1 --disk 2 --disk 3 --disk 4 --disk 5",
            "--kernel a --disk 1 --disk 2 --disk 3 --disk 4 --cloud-init-user-data u",
        ] {
            assert!(parse_boot_args(&words(bad)).is_err(), "{bad:?}");
        }
    }
    #[test]
    fn disk_arg_is_comma_safe() {
        let ro = DiskArg::parse("dir,1/image,name.raw,ro").expect("ro");
        assert_eq!(ro.path, PathBuf::from("dir,1/image,name.raw"));
        assert!(ro.read_only);
        let rw = DiskArg::parse("a,b.qcow2,rw").expect("rw");
        assert_eq!((rw.path, rw.read_only), (PathBuf::from("a,b.qcow2"), false));
        assert!(DiskArg::parse(",ro").is_err());
    }
}
