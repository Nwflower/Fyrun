//! Cross-platform CLI argument parsing and validation for `fyrun arm64` / `run --arch arm64`.
pub(super) use super::placement::{
    Placement, install_blobs, install_xnu, is_macho, plan_placement,
};
mod pending;
use super::vmapple::{BootOptions, parse_addr};
use crate::shared::cli_args::{AppError, EXIT_OK};
use fyrun_control::protocol::ControlEndpointSpec;
use fyrun_devices::virtio::GpuDisplayConfig;
use fyrun_machine_arm64::platform::{Arm64MachineProfile, RAM_BASE, vmapple_misc::FW_SIZE};
use fyrun_machine_arm64::{PauthPolicy, SmpEngineKind};
use fyrun_types::{MemoryLayout, TuningProfile};
use pending::Pending;
use std::{collections::HashSet, path::Path, process::ExitCode, time::Duration};

pub const DEFAULT_MEMORY_MIB: u64 = 256;
pub const MIN_MEMORY_MIB: u64 = 16;
pub const DEFAULT_STEP_BUDGET: u64 = 100_000_000;
pub const MAX_TIMEOUT_SECS: u64 = 86_400 * 365;

use fyrun_machine_arm64::smp::DEFAULT_SLICE_BUDGET;

fn usage() -> String {
    format!(
        r"Usage: fyrun arm64 [options]  (also: fyrun run --arch arm64 [options])
  --image <path>         ARM64 Linux Image or flat binary (alias: --kernel, mutually exclusive)
  --machine-profile <linux-virt|vmapple>  Default linux-virt, vmapple for XNU boot video
  --firmware <path>      vmapple firmware boot instead of --image (1 byte to 1 MiB)
  --vmapple-aux <path>[,ro]  vmapple AUX RAW/QCOW2 disk (default writable)
  --ecid <hex>           vmapple 64-bit ECID (optional 0x prefix)
  --serial <str>         vmapple serial number (1..=31 printable ASCII bytes)
  --load-blob <path>@<gpa>  Load raw bytes into free RAM (repeatable, decimal or 0x)
  --net-mac <MAC>        Nonzero unicast xx:xx:xx:xx:xx:xx
  --xnu-boot             Raw kernel or thin ARM64 Mach-O with BootArgs and binary ADT
  --xnu-ramdisk <path>   XNU raw or IM4P restore disk
  --xnu-trustcache <path> XNU raw or IM4P trust cache (repeatable)
  --load-addr <hex>      Guest physical load address (0x... hex or decimal; default Image header, RAM+0x1000 or XNU RAM+0x80000)
  --entry <hex>          Entry PC (0x... hex or decimal; default load address)
  --initrd <path>        Optional initrd loaded above image and FDT in RAM
  --cmdline <str>        FDT bootargs or XNU command line (up to 607 bytes for XNU)
  --dtb-out <path>       Write generated FDT (.dtb) to a new file atomically
  --cpus <1..=64>        vCPU count (default 1)
  --memory-mib <MiB>     Guest RAM in MiB, >= {MIN_MEMORY_MIB} (default {DEFAULT_MEMORY_MIB})
  --engine <jit|interp|whp>  Default jit on x86_64 Windows/Linux, interp elsewhere
                         whp is experimental and requires Windows x64, linux-virt, one vCPU
  --pauth <full|impdef|null>  Pointer authentication policy (default full, QARMA5)
  --control <spec>       JSON-lines v1 on stdio, pipe:\\.\pipe\<name> or unix:<path>
  --profile <path>       Validated JSON TuningProfile (up to 64 KiB)
  --vsock-cid <cid>      3 <= CID < u64::MAX (in-memory echo without a socket)
  --vsock-socket <path>  Connect to local pipe or Unix socket (default CID 3)
  --plugin-spec <path>   Verified RDBP v1 worker JSON manifest
  --net-nat              Attach host IPv4 NAT
  --window               Open Reims GPU or XNU boot video window
  --boot-fb-ppm <path>   Save XNU boot video at exit (new P6 file)
  --native-fullscreen    Borderless fullscreen (implies --window)
  --exit-hotkey <chord>  Publish native_exit_menu or stop without --control
  --display <WxH>        Reims GPU mode (default 1280x720, requires --reims-gpu-lib)
  --display-width <px>   VirtIO-GPU width (1..=4096, default 640)
  --display-height <px>  VirtIO-GPU height (1..=4096, default 480)
  --trace-pc <HEX,...>   Watch up to 32 aligned PCs (repeatable, default ring 16)
  --trace-el0-svc <N>    Report last N EL0 boundary events (1..=4096, off by default)
  --slice-budget <steps> Maximum steps per SMP slice (default {DEFAULT_SLICE_BUDGET})
  --realtime             Host-clock WFI (automatic with --control or --vsock-socket)
  --budget <steps>       Per-vCPU step budget (default {DEFAULT_STEP_BUDGET}, unbounded with timeout/control)
  --nvme <path>[,ro]     RAW or QCOW2 NVMe disk (default writable)
  --virtio-blk <path>[,ro]  RAW or QCOW2 VirtIO-Blk disk (default writable)
  --load-state <path>    Restore ARM64 snapshot (RAM + SMP VMState) before running
  --save-state-on-exit <path>  Atomically publish ARM64 snapshot to a new file on exit
  --serial-log <path>    Write PL011 TX output to a new file
  --emit-jit-stats       Print aggregate JIT counters to stderr at shutdown (alias --jit-stats)
  --telemetry-log <path> Write 1 Hz per-VM JSONL samples to a new file
  --quiet-serial         Suppress PL011 TX output on stdout
  --expect <text>        Stop cleanly once PL011 TX contains <text>; fail if absent
  --timeout-secs <secs>  Hard wall-clock deadline in positive seconds
  --help, -h             Show this help"
    )
}

use super::channels;
pub use crate::shared::device_options::Disk as DiskArg;

pub struct Arm64Args<'a> {
    pub boot: BootOptions<'a>,
    pub devices: crate::shared::device_options::Options<'a>,
    pub board: Arm64MachineProfile,
    pub firmware: Option<Vec<u8>>,
    pub xnu: bool,
    pub image: Option<&'a Path>,
    pub load_addr: Option<u64>,
    pub entry_pc: Option<u64>,
    pub vsock_cid: Option<u64>,
    pub vsock_socket: Option<fyrun_host::IpcAddress>,
    pub plugin: Option<channels::PluginSpec>,
    pub initrd: Option<&'a Path>,
    pub cmdline: Option<&'a str>,
    pub dtb_out: Option<&'a Path>,
    pub cpus: u16,
    pub ram_size: u64,
    pub engine: SmpEngineKind,
    pub engine_explicit: bool,
    pub pauth: PauthPolicy,
    pub budget: u64,
    pub slice_budget: u64,
    pub realtime: bool,
    pub control: Option<ControlEndpointSpec>,
    pub profile: Option<TuningProfile>,
    pub display: Option<GpuDisplayConfig>,
    pub nvme: Option<DiskArg<'a>>,
    pub virtio_blk: Option<DiskArg<'a>>,
    pub load_state: Option<&'a Path>,
    pub save_state: Option<&'a Path>,
    pub serial_log: Option<&'a Path>,
    pub emit_jit_stats: bool,
    pub telemetry_log: Option<&'a Path>,
    pub quiet_serial: bool,
    pub expect: Option<&'a str>,
    pub timeout: Option<Duration>,
}

fn default_engine() -> SmpEngineKind {
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    {
        SmpEngineKind::Jit
    }
    #[cfg(not(all(target_arch = "x86_64", any(windows, target_os = "linux"))))]
    {
        SmpEngineKind::Interpreter
    }
}

fn parse_engine(raw: &str) -> Result<SmpEngineKind, String> {
    match raw {
        "interp" => Ok(SmpEngineKind::Interpreter),
        "whp" => Ok(SmpEngineKind::Whp),
        "jit" => {
            #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
            {
                Ok(SmpEngineKind::Jit)
            }
            #[cfg(not(all(target_arch = "x86_64", any(windows, target_os = "linux"))))]
            {
                Err("--engine jit requires x86_64 Windows or Linux".into())
            }
        }
        other => Err(format!(
            "invalid --engine {other:?} (expected jit, interp or whp)"
        )),
    }
}

fn parse_pauth(raw: &str) -> Result<PauthPolicy, String> {
    match raw {
        "full" => Ok(PauthPolicy::FullQarma5),
        "impdef" => Ok(PauthPolicy::ImpdefFast),
        "null" => Ok(PauthPolicy::NullCompat),
        other => Err(format!(
            "invalid --pauth {other:?} (expected full, impdef or null)"
        )),
    }
}

fn parse_positive_u64(flag: &str, raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("invalid {flag}: {raw} (expected a positive integer)"))
}

fn parse_control(raw: &str) -> Result<ControlEndpointSpec, String> {
    let spec = ControlEndpointSpec::parse(raw).map_err(|e| e.to_string())?;
    match &spec {
        ControlEndpointSpec::NamedPipe(path)
            if !cfg!(windows)
                || path.contains('/')
                || path.encode_utf16().count() > 256
                || matches!(path.rsplit('\\').next(), Some("." | "..")) =>
        {
            Err("expected local Windows --control pipe".into())
        }
        ControlEndpointSpec::UnixSocket(path)
            if !cfg!(target_os = "linux")
                || path.len() >= 108
                || path.ends_with('/')
                || Path::new(path).file_name().is_none() =>
        {
            Err("expected local Linux --control socket".into())
        }
        _ => Ok(spec),
    }
}

fn parse(args: &[String]) -> Result<Option<Arm64Args<'_>>, String> {
    let mut options = Pending::default();
    let mut seen = HashSet::new();
    let repeatable = ["--load-blob", "--xnu-trustcache", "--trace-pc"];
    let mut it = args.iter().map(String::as_str);
    while let Some(flag) = it.next() {
        if matches!(flag, "--help" | "-h") {
            return Ok(None);
        }
        if options.boot.rx.parse(flag, &mut it)? {
            continue;
        }
        let flag = if flag == "--jit-stats" {
            "--emit-jit-stats"
        } else {
            flag
        };
        if !repeatable.contains(&flag) && !seen.insert(flag) {
            return Err(format!("duplicate arm64 option: {flag}"));
        }
        let mut value = || {
            it.next()
                .filter(|v| !v.is_empty() && !v.starts_with("--") && *v != "-h")
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match flag {
            "--image" | "--kernel" => {
                if options.image.replace(Path::new(value()?)).is_some() {
                    return Err("--image and --kernel are mutually exclusive".into());
                }
            }
            "--load-addr" => options.load_addr = Some(parse_addr(flag, value()?)?),
            "--entry" => options.entry_pc = Some(parse_addr(flag, value()?)?),
            "--initrd" => options.initrd = Some(Path::new(value()?)),
            "--cmdline" => {
                let raw = value()?;
                if raw.contains('\0') {
                    return Err("--cmdline must not contain NUL bytes".into());
                }
                options.cmdline = Some(raw);
            }
            "--dtb-out" => options.dtb_out = Some(Path::new(value()?)),
            "--cpus" => {
                options.cpus = value()?
                    .parse::<u16>()
                    .ok()
                    .filter(|n| (1..=64).contains(n))
                    .ok_or("--cpus must be in 1..=64")?;
            }
            "--memory-mib" => {
                let mib = parse_positive_u64(flag, value()?)?;
                if mib < MIN_MEMORY_MIB {
                    return Err(format!("--memory-mib must be >= {MIN_MEMORY_MIB}"));
                }
                options.memory_mib = mib;
            }
            "--engine" => options.engine = parse_engine(value()?)?,
            "--pauth" => options.pauth = parse_pauth(value()?)?,
            "--control" => {
                options.control = Some(parse_control(value()?)?);
            }
            "--profile" => options.profile_path = Some(value()?),
            "--boot-fb-ppm" => options.boot.ppm = Some(Path::new(value()?)),
            "--window" => options.boot.window.enabled = true,
            "--native-fullscreen" => options.boot.window.fullscreen = true,
            "--exit-hotkey" => options.boot.window.set_hotkey(value()?)?,
            "--display" => {
                options.boot.display = Some(crate::shared::cli_args::parse_display(value()?)?)
            }
            "--display-width" | "--display-height" => {
                options.set_dimension(flag, value()?)?;
            }
            "--vsock-cid" => {
                options.vsock_cid = Some(
                    value()?
                        .parse::<u64>()
                        .ok()
                        .filter(|v| (3..u64::MAX).contains(v))
                        .ok_or("--vsock-cid must be an integer >= 3 and < u64::MAX")?,
                );
            }
            "--vsock-socket" => {
                options.vsock_socket =
                    Some(channels::address(value()?).map_err(|e| format!("{flag}: {e}"))?)
            }
            "--plugin-spec" => options.plugin_path = Some(value()?),
            "--machine-profile" => {
                options.board = match value()? {
                    "linux-virt" => Arm64MachineProfile::LinuxVirt,
                    "vmapple" => Arm64MachineProfile::Vmapple,
                    _ => return Err("--machine-profile expects linux-virt or vmapple".into()),
                }
            }
            "--firmware" => options.firmware = Some(Path::new(value()?)),
            "--vmapple-aux" => {
                options.boot.aux = Some(crate::shared::device_options::disk(value()?)?)
            }
            "--ecid" => options.boot.set_ecid(value()?)?,
            "--serial" => options.boot.serial = Some(value()?),
            "--load-blob" => options.boot.add_blob(value()?)?,
            "--net-mac" => {
                options.devices.net_mac = Some(
                    fyrun_host::net::parse_mac(value()?)
                        .map_err(|e| e.replace("--mac", "--net-mac"))?,
                )
            }
            "--xnu-boot" => options.xnu = true,
            "--xnu-ramdisk" => options.boot.ramdisk = Some(Path::new(value()?)),
            "--xnu-trustcache" => options.boot.trustcaches.push(Path::new(value()?)),
            "--net-nat" => options.net_nat = true,
            "--realtime" => options.realtime = true,
            "--trace-pc" => options.boot.add_watch_pcs(value()?)?,
            "--trace-el0-svc" => options.boot.set_trace_capacity(value()?)?,
            "--slice-budget" => options.slice_budget = parse_positive_u64(flag, value()?)?,
            "--budget" => options.budget = Some(parse_positive_u64(flag, value()?)?),
            "--nvme" => options.nvme = Some(crate::shared::device_options::disk(value()?)?),
            "--virtio-blk" => {
                options.virtio_blk = Some(crate::shared::device_options::disk(value()?)?)
            }
            "--load-state" => options.load_state = Some(Path::new(value()?)),
            "--save-state-on-exit" => options.save_state = Some(Path::new(value()?)),
            "--serial-log" => options.serial_log = Some(Path::new(value()?)),
            "--emit-jit-stats" => options.emit_jit_stats = true,
            "--telemetry-log" => options.telemetry_log = Some(Path::new(value()?)),
            "--quiet-serial" => options.quiet_serial = true,
            "--expect" => options.expect = Some(value()?),
            "--timeout-secs" => {
                let secs = parse_positive_u64(flag, value()?)?;
                if secs > MAX_TIMEOUT_SECS {
                    return Err(format!("--timeout-secs must be in 1..={MAX_TIMEOUT_SECS}"));
                }
                options.timeout = Some(Duration::from_secs(secs));
            }
            _ if options.devices.parse(flag, value)? => {}
            other => return Err(format!("unknown arm64 option: {other}")),
        }
    }

    options.engine_explicit = seen.contains("--engine");
    options.explicit_board = seen.contains("--machine-profile");
    options.resolve().map(Some)
}

pub fn run(args: &[String]) -> Result<ExitCode, AppError> {
    let Some(parsed) = parse(args).map_err(AppError::Cli)? else {
        eprintln!(
            "{}\n{}\n{}",
            usage(),
            super::vmapple::RX_HELP,
            crate::shared::device_options::HELP
        );
        return Ok(ExitCode::from(EXIT_OK));
    };
    super::run::run(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jit_stats_alias_preserves_opt_in_and_duplicate_checks() {
        let mut args = vec!["--image".to_owned(), "kernel".to_owned()];
        assert!(!parse(&args).unwrap().unwrap().emit_jit_stats);
        args.push("--jit-stats".to_owned());
        assert!(parse(&args).unwrap().unwrap().emit_jit_stats);
        args.push("--emit-jit-stats".to_owned());
        assert!(parse(&args).is_err());
    }

    #[test]
    fn schedule_defaults_distinguish_vsock_control_and_timeout() {
        let defaults = (DEFAULT_STEP_BUDGET, DEFAULT_SLICE_BUDGET);
        assert!(usage().contains(&format!("default {DEFAULT_SLICE_BUDGET}")));
        for (flags, budgets, realtime) in [
            ("", defaults, false),
            ("--vsock-socket local", defaults, true),
            ("--timeout-secs 3", (u64::MAX, defaults.1), false),
            ("--control stdio", (u64::MAX, defaults.1), true),
            ("--control stdio --slice-budget 3 --budget 9", (9, 3), true),
        ] {
            let args = format!("--image kernel {flags}")
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let a = parse(&args).unwrap().unwrap();
            assert_eq!((a.budget, a.slice_budget), budgets, "{flags}");
            assert_eq!(a.realtime, realtime, "{flags}");
        }
    }
    #[test]
    fn boot_conflicts_precede_firmware_io() {
        let args = ["--image", "kernel", "--firmware", "missing"].map(String::from);
        assert!(matches!(parse(&args),Err(e) if e.starts_with("--firmware requires")));
    }
}
