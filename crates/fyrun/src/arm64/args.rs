//! Cross-platform CLI argument parsing and validation for `fyrun arm64` / `run --arch arm64`.
pub(super) use super::placement::{
    Placement, install_blobs, install_xnu, is_macho, plan_placement,
};
mod pending;
use super::select::EngineRequest;
use super::vmapple::{BootOptions, parse_addr};
use crate::shared::cli_args::{AppError, EXIT_OK};
use fyrun_control::protocol::ControlEndpointSpec;
use fyrun_devices::virtio::GpuDisplayConfig;
use fyrun_host::net::PortForwardSpec;
use fyrun_machine_arm64::PauthPolicy;
use fyrun_machine_arm64::platform::{
    Arm64MachineConfig, Arm64MachineProfile, RAM_BASE, vmapple_misc::FW_SIZE,
};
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
  --virtio-sound         vmapple: connect the guest speaker to host playback
  --microphone           vmapple: explicitly enable host microphone capture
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
  --engine <auto|jit|interp|whp|monitor>  Default auto (monitor/jit on x86_64, interp elsewhere)
                         whp is experimental and requires Windows x64, linux-virt, one vCPU
                         monitor requires Windows x64 with feature rootstock and a monitor image
  --monitor <path>       Override Rootstock Monitor image (default ../share/rootstock.bin or rootstock.bin)
  --pauth <full|impdef|null>  Pointer authentication policy (default full, QARMA5)
  --control <spec>       JSON-lines v1 on stdio, pipe:\\.\pipe\<name> or unix:<path>
  --profile <path>       Validated JSON TuningProfile (up to 64 KiB)
  --vsock-cid <cid>      3 <= CID < u64::MAX (in-memory echo without a socket)
  --vsock-socket <path>  Connect to local pipe or Unix socket (default CID 3)
  --plugin-spec <path>   Verified RDBP v1 worker JSON manifest
  --net-nat              Attach host IPv4 NAT
  --port-forward <[127.0.0.1:]h:g>  Repeatable TCP forward with --net-nat or --net-mode nat
  --window               Open Reims GPU or XNU boot video window
  --window-title <title> Set display window title
  --boot-fb-ppm <path>   Save XNU boot video at exit (new P6 file)
  --screenshot-out <path>  Save active VirtIO-GPU scanout 0 at exit (new PNG)
  --pool-mib <N>         GPU pool after RAM, even 2..=65536 MiB (alias --gpu-pool-mib)
  --native-fullscreen    Borderless fullscreen (implies --window)
  --exit-hotkey <chord>  Publish native_exit_menu or stop without --control
  --display <WxH>        Reims GPU mode (default 1280x720, requires --reims-gpu-lib)
  --reims-gpu-ram-import <on|off>  Share guest RAM with native Reims GPU (default on; off disables hardware video decode and increases display copies)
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
    pub sound: bool,
    pub microphone: bool,
    pub config: Arm64MachineConfig,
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
    pub engine: EngineRequest,
    pub monitor: Option<&'a Path>,
    #[cfg_attr(
        not(all(windows, target_arch = "x86_64", feature = "rootstock")),
        allow(dead_code)
    )]
    pub explicit_pool: bool,
    pub explicit_budget: bool,
    pub explicit_slice_budget: bool,
    pub explicit_jit_stats: bool,
    pub budget: u64,
    pub slice_budget: u64,
    pub realtime: bool,
    pub control: Option<ControlEndpointSpec>,
    pub profile: Option<TuningProfile>,
    pub display: Option<GpuDisplayConfig>,
    pub reims_gpu_ram_import: bool,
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

fn parse_engine(raw: &str) -> Result<EngineRequest, String> {
    match raw {
        "auto" => Ok(EngineRequest::Auto),
        "interp" => Ok(EngineRequest::Interp),
        "whp" => Ok(EngineRequest::Whp),
        "monitor" => Ok(EngineRequest::Monitor),
        "jit" => {
            #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
            {
                Ok(EngineRequest::Jit)
            }
            #[cfg(not(all(target_arch = "x86_64", any(windows, target_os = "linux"))))]
            {
                Err("--engine jit requires x86_64 Windows or Linux".into())
            }
        }
        other => Err(format!(
            "invalid --engine {other:?} (expected auto, jit, interp, whp or monitor)"
        )),
    }
}

fn parse_ram_import(raw: &str) -> Result<bool, String> {
    match raw {
        "on" => Ok(true),
        "off" => Ok(false),
        other => Err(format!(
            "invalid --reims-gpu-ram-import {other:?} (expected on or off)"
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
    let repeatable = [
        "--load-blob",
        "--xnu-trustcache",
        "--trace-pc",
        "--port-forward",
        "--backing-root",
    ];
    let mut it = args.iter().map(String::as_str);
    while let Some(flag) = it.next() {
        if matches!(flag, "--help" | "-h") {
            return Ok(None);
        }
        if options.boot.rx.parse(flag, &mut it)? {
            continue;
        }
        let flag = match flag {
            "--jit-stats" => "--emit-jit-stats",
            "--gpu-pool-mib" => "--pool-mib",
            _ => flag,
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
            "--monitor" => options.monitor = Some(Path::new(value()?)),
            "--pauth" => options.pauth = parse_pauth(value()?)?,
            "--control" => {
                options.control = Some(parse_control(value()?)?);
            }
            "--profile" => options.profile_path = Some(value()?),
            "--boot-fb-ppm" => options.boot.ppm = Some(Path::new(value()?)),
            "--screenshot-out" => options.boot.screenshot = Some(Path::new(value()?)),
            "--pool-mib" => {
                options.pool = Some(crate::shared::device_options::gpu_pool_size(value()?)?)
            }
            "--window" => options.boot.window.enabled = true,
            "--window-title" => {
                let title = value()?;
                if title.trim().is_empty() || title.contains(['\0', '\r', '\n']) {
                    return Err("--window-title requires a nonempty single line without NUL".into());
                }
                options.boot.title = Some(title);
            }
            "--native-fullscreen" => options.boot.window.fullscreen = true,
            "--exit-hotkey" => options.boot.window.set_hotkey(value()?)?,
            "--display" => {
                options.boot.display = Some(crate::shared::cli_args::parse_display(value()?)?)
            }
            "--reims-gpu-ram-import" => {
                options.reims_gpu_ram_import = Some(parse_ram_import(value()?)?);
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
            "--virtio-sound" => options.sound = true,
            "--microphone" => options.microphone = true,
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
            "--port-forward" => options.forwards.push(PortForwardSpec::parse(value()?)?),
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

    options.explicit_board = seen.contains("--machine-profile");
    options.explicit_slice_budget = seen.contains("--slice-budget");
    options.explicit_jit_stats = seen.contains("--emit-jit-stats");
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

    fn flags(raw: &str) -> Vec<String> {
        format!("--image kernel {raw}")
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    fn audio(raw: &str) -> fyrun_machine_arm64::platform::Arm64MachineBackends {
        let args = flags(raw);
        let mut parsed = parse(&args).unwrap().unwrap();
        crate::arm64::devices::prepare_backends(&mut parsed, Default::default(), None, &mut vec![])
            .unwrap()
            .0
    }

    #[test]
    fn vmapple_reims_audio_connects_the_default_speaker_once() {
        let b = audio("--machine-profile vmapple --usb-uac");
        assert_eq!(
            b.audio_out.as_ref().map(|a| a.direction()),
            Some(fyrun_types::AudioDirection::Output)
        );
        assert!(b.usb_audio.is_none() && b.audio_in.is_none());
    }

    #[test]
    fn vmapple_audio_directions_are_independent() {
        for (flags_in, out, mic) in [
            ("", false, false),
            ("--microphone", false, true),
            ("--virtio-sound", true, false),
            ("--usb-uac --microphone", true, true),
        ] {
            let b = audio(&format!("--machine-profile vmapple {flags_in}"));
            assert_eq!(b.audio_out.is_some(), out);
            assert_eq!(b.audio_in.is_some(), mic);
            assert!(b.usb_audio.is_none() && !b.legacy_sound);
        }
        assert!(parse(&flags("--microphone")).is_err());
        let b = audio("--usb-uac");
        assert!(b.usb_audio.is_some() && b.audio_out.is_none() && b.audio_in.is_none());
    }

    #[test]
    fn forwards_require_standalone_nat_and_preserve_order() {
        for mode in ["--net-nat", "--net-mode nat"] {
            let args = flags(&format!(
                "--port-forward 127.0.0.1:0:22 {mode} --port-forward 8080:80"
            ));
            let net = parse(&args).unwrap().unwrap().devices.network.unwrap();
            let ports: Vec<_> = net
                .port_forwards
                .iter()
                .map(|pf| (pf.host_port, pf.guest_port))
                .collect();
            assert_eq!(ports, [(0, 22), (8080, 80)]);
        }
        for bad in [
            "--port-forward 0:22",
            "--net-mode switch:lan:nat --port-forward 0:22",
            "--net-nat --port-forward 0.0.0.0:0:22",
            "--net-nat --port-forward 0:0",
            "--net-nat --port-forward 65536:22",
        ] {
            assert!(
                matches!(parse(&flags(bad)), Err(e) if e.contains("--port-forward")),
                "{bad}"
            );
        }
    }

    #[test]
    fn titles_reach_window_options_only_with_a_window() {
        for (mode, fullscreen) in [
            ("--xnu-boot --window", false),
            ("--native-fullscreen --reims-gpu-lib lib", true),
        ] {
            let mut args = flags(mode);
            args.extend(["--window-title", "My VM · 1"].map(String::from));
            let opts = parse(&args).unwrap().unwrap().boot.take_window().unwrap();
            assert_eq!(opts.title.as_deref(), Some("My VM · 1"));
            assert_eq!(opts.fullscreen, fullscreen);
        }
        assert!(parse(&flags("--window-title headless")).is_err());
        for title in ["", "   ", "x\0y", "x\ry", "x\ny"] {
            let mut args = flags("--window --xnu-boot --window-title");
            args.push(title.to_owned());
            assert!(matches!(parse(&args), Err(e) if e.contains("--window-title")));
        }
    }

    #[test]
    fn pool_limits_preserve_board_alignment_and_defaults() {
        for (mode, base, default) in [
            ("linux-virt", RAM_BASE + (18 << 20), 0),
            ("vmapple", 5 << 30, 1019 << 30),
        ] {
            for (flag, size) in [
                ("", default),
                ("--pool-mib 2", 2 << 20),
                ("--gpu-pool-mib 65536", 64 << 30),
            ] {
                let args = flags(&format!("--memory-mib 17 --machine-profile {mode} {flag}"));
                let p = parse(&args).unwrap().unwrap().config.platform;
                assert_eq!((p.pool_room_base.0, p.pool_room_size), (base, size));
            }
        }
        for bad in [
            "--pool-mib 0",
            "--pool-mib 3",
            "--gpu-pool-mib 65538",
            "--pool-mib 2 --gpu-pool-mib 4",
            "--machine-profile vmapple --memory-mib 1044480 --pool-mib 2",
        ] {
            assert!(
                matches!(parse(&flags(bad)), Err(e) if e.contains("--pool-mib")),
                "{bad}"
            );
        }
    }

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
    fn backing_root_repeats_in_order() {
        let roots = [std::env::temp_dir(), std::env::current_dir().unwrap()];
        let mut raw = flags("");
        for root in &roots {
            raw.extend(["--backing-root".into(), root.to_str().unwrap().to_owned()]);
        }
        let want = roots.map(|root| root.canonicalize().unwrap());
        let a = parse(&raw).unwrap().unwrap();
        assert_eq!(a.devices.backing_roots, want);
    }

    #[test]
    fn boot_conflicts_precede_firmware_io() {
        let args = ["--image", "kernel", "--firmware", "missing"].map(String::from);
        assert!(matches!(parse(&args),Err(e) if e.starts_with("--firmware requires")));
    }

    #[test]
    fn reims_gpu_ram_import_defaults_on_and_validates_values() {
        assert!(usage().contains("--reims-gpu-ram-import <on|off>"));
        assert!(parse(&flags("")).unwrap().unwrap().reims_gpu_ram_import);
        assert!(
            parse(&flags("--reims-gpu-lib lib"))
                .unwrap()
                .unwrap()
                .reims_gpu_ram_import
        );
        assert!(
            parse(&flags("--reims-gpu-lib lib --reims-gpu-ram-import on"))
                .unwrap()
                .unwrap()
                .reims_gpu_ram_import
        );
        assert!(
            !parse(&flags("--reims-gpu-lib lib --reims-gpu-ram-import off"))
                .unwrap()
                .unwrap()
                .reims_gpu_ram_import
        );
        for bad in [
            "--reims-gpu-ram-import off",
            "--reims-gpu-ram-import on",
            "--reims-gpu-lib lib --reims-gpu-ram-import auto",
            "--reims-gpu-lib lib --reims-gpu-ram-import true",
            "--reims-gpu-lib lib --reims-gpu-ram-import on --reims-gpu-ram-import off",
        ] {
            assert!(
                matches!(parse(&flags(bad)), Err(e) if e.contains("--reims-gpu-ram-import")),
                "{bad}"
            );
        }
    }
}
