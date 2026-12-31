//! Cross-platform CLI argument parsing and validation for `fyrun arm64` / `run --arch arm64`.
pub(super) use super::placement::{
    Placement, install_blobs, install_xnu, is_macho, plan_placement,
};
use super::vmapple::{BootOptions, parse_addr};
use crate::shared::cli_args::{AppError, EXIT_OK};
use fyrun_control::protocol::ControlEndpointSpec;
use fyrun_devices::virtio::GpuDisplayConfig;
use fyrun_machine_arm64::platform::{Arm64MachineProfile, RAM_BASE, vmapple_misc::FW_SIZE};
use fyrun_machine_arm64::{PauthPolicy, SmpEngineKind};
use fyrun_types::{MemoryLayout, TuningProfile};
use std::{collections::HashSet, path::Path, process::ExitCode, time::Duration};

pub const DEFAULT_MEMORY_MIB: u64 = 256;
pub const MIN_MEMORY_MIB: u64 = 16;
pub const DEFAULT_STEP_BUDGET: u64 = 100_000_000;
pub const MAX_TIMEOUT_SECS: u64 = 86_400 * 365;

const USAGE: &str = r"Usage: fyrun arm64 [options]  (also: fyrun run --arch arm64 [options])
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
  --memory-mib <MiB>     Guest RAM in MiB, >= 16 (default 256)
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
  --slice-budget <steps> Maximum steps per SMP slice (default 262144)
  --realtime             Host-clock WFI (automatic with --control)
  --budget <steps>       Per-vCPU step budget (default 100000000, unbounded with timeout/control)
  --nvme <path>[,ro]     RAW or QCOW2 NVMe disk (default writable)
  --virtio-blk <path>[,ro]  RAW or QCOW2 VirtIO-Blk disk (default writable)
  --load-state <path>    Restore ARM64 snapshot (RAM + SMP VMState) before running
  --save-state-on-exit <path>  Atomically publish ARM64 snapshot to a new file on exit
  --serial-log <path>    Write PL011 TX output to a new file
  --emit-jit-stats       Print aggregate JIT counters to stderr at shutdown
  --telemetry-log <path> Write 1 Hz per-VM JSONL samples to a new file
  --quiet-serial         Suppress PL011 TX output on stdout
  --expect <text>        Stop cleanly once PL011 TX contains <text>; fail if absent
  --timeout-secs <secs>  Hard wall-clock deadline in positive seconds
  --help, -h             Show this help";

use super::channels;
pub use crate::shared::device_options::Disk as DiskArg;

pub struct Arm64Args<'a> {
    pub boot: BootOptions<'a>,
    pub wave: crate::shared::device_options::Options<'a>,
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

fn parse(args: &[String]) -> Result<Option<Arm64Args<'_>>, String> {
    let mut image: Option<&Path> = None;
    let mut load_addr: Option<u64> = None;
    let mut entry_pc: Option<u64> = None;
    let mut initrd: Option<&Path> = None;
    let mut cmdline: Option<&str> = None;
    let mut dtb_out: Option<&Path> = None;
    let mut cpus: u16 = 1;
    let mut memory_mib: u64 = DEFAULT_MEMORY_MIB;
    let mut engine = default_engine();
    let mut pauth = PauthPolicy::FullQarma5;
    let mut budget: Option<u64> = None;
    let mut control = None;
    let mut profile_path = None;
    let mut display = None;
    let mut slice_budget = 262_144;
    let mut net_nat = false;
    let mut vsock_cid = None;
    let mut vsock_socket = None;
    let mut plugin_path = None;
    let mut wave = crate::shared::device_options::Options::default();
    let mut boot = BootOptions::default();
    let mut board = Arm64MachineProfile::LinuxVirt;
    let mut firmware = None;
    let mut xnu = false;
    let mut realtime = false;
    let mut nvme: Option<DiskArg<'_>> = None;
    let mut virtio_blk: Option<DiskArg<'_>> = None;
    let mut load_state: Option<&Path> = None;
    let mut save_state: Option<&Path> = None;
    let mut serial_log: Option<&Path> = None;
    let mut emit_jit_stats = cfg!(feature = "jit-stats");
    let mut telemetry_log = None;
    let mut quiet_serial = false;
    let mut expect: Option<&str> = None;
    let mut timeout: Option<Duration> = None;

    let mut seen = HashSet::new();
    let repeatable = ["--load-blob", "--xnu-trustcache", "--trace-pc"];
    let mut it = args.iter().map(String::as_str);
    while let Some(flag) = it.next() {
        if matches!(flag, "--help" | "-h") {
            return Ok(None);
        }
        if boot.rx.parse(flag, &mut it)? {
            continue;
        }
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
                if image.replace(Path::new(value()?)).is_some() {
                    return Err("--image and --kernel are mutually exclusive".into());
                }
            }
            "--load-addr" => load_addr = Some(parse_addr(flag, value()?)?),
            "--entry" => entry_pc = Some(parse_addr(flag, value()?)?),
            "--initrd" => initrd = Some(Path::new(value()?)),
            "--cmdline" => {
                let raw = value()?;
                if raw.contains('\0') {
                    return Err("--cmdline must not contain NUL bytes".into());
                }
                cmdline = Some(raw);
            }
            "--dtb-out" => dtb_out = Some(Path::new(value()?)),
            "--cpus" => {
                cpus = value()?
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
                memory_mib = mib;
            }
            "--engine" => engine = parse_engine(value()?)?,
            "--pauth" => pauth = parse_pauth(value()?)?,
            "--control" => {
                let spec = ControlEndpointSpec::parse(value()?).map_err(|e| e.to_string())?;
                match &spec {
                    ControlEndpointSpec::NamedPipe(path)
                        if !cfg!(windows)
                            || path.contains('/')
                            || path.encode_utf16().count() > 256
                            || matches!(path.rsplit('\\').next(), Some("." | "..")) =>
                    {
                        return Err("expected local Windows --control pipe".into());
                    }
                    ControlEndpointSpec::UnixSocket(path)
                        if !cfg!(target_os = "linux")
                            || path.len() >= 108
                            || path.ends_with('/')
                            || Path::new(path).file_name().is_none() =>
                    {
                        return Err("expected local Linux --control socket".into());
                    }
                    _ => control = Some(spec),
                }
            }
            "--profile" => profile_path = Some(value()?),
            "--boot-fb-ppm" => boot.ppm = Some(Path::new(value()?)),
            "--window" => boot.window.enabled = true,
            "--native-fullscreen" => boot.window.fullscreen = true,
            "--exit-hotkey" => boot.window.set_hotkey(value()?)?,
            "--display" => boot.display = Some(crate::shared::cli_args::parse_display(value()?)?),
            "--display-width" | "--display-height" => {
                let n = value()?
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=4096).contains(n))
                    .ok_or_else(|| format!("{flag} must be in 1..=4096"))?;
                let mode = display.get_or_insert(GpuDisplayConfig {
                    width: 640,
                    height: 480,
                    scanouts: 1,
                });
                if flag == "--display-width" {
                    mode.width = n;
                } else {
                    mode.height = n;
                }
            }
            "--vsock-cid" => {
                vsock_cid = Some(
                    value()?
                        .parse::<u64>()
                        .ok()
                        .filter(|v| (3..u64::MAX).contains(v))
                        .ok_or("--vsock-cid must be an integer >= 3 and < u64::MAX")?,
                );
            }
            "--vsock-socket" => {
                vsock_socket =
                    Some(channels::address(value()?).map_err(|e| format!("{flag}: {e}"))?)
            }
            "--plugin-spec" => plugin_path = Some(value()?),
            "--machine-profile" => {
                board = match value()? {
                    "linux-virt" => Arm64MachineProfile::LinuxVirt,
                    "vmapple" => Arm64MachineProfile::Vmapple,
                    _ => return Err("--machine-profile expects linux-virt or vmapple".into()),
                }
            }
            "--firmware" => firmware = Some(Path::new(value()?)),
            "--vmapple-aux" => boot.aux = Some(crate::shared::device_options::disk(value()?)?),
            "--ecid" => boot.set_ecid(value()?)?,
            "--serial" => boot.serial = Some(value()?),
            "--load-blob" => boot.add_blob(value()?)?,
            "--net-mac" => {
                wave.net_mac = Some(
                    fyrun_host::net::parse_mac(value()?)
                        .map_err(|e| e.replace("--mac", "--net-mac"))?,
                )
            }
            "--xnu-boot" => xnu = true,
            "--xnu-ramdisk" => boot.ramdisk = Some(Path::new(value()?)),
            "--xnu-trustcache" => boot.trustcaches.push(Path::new(value()?)),
            "--net-nat" => net_nat = true,
            "--realtime" => realtime = true,
            "--trace-pc" => boot.add_watch_pcs(value()?)?,
            "--trace-el0-svc" => boot.set_trace_capacity(value()?)?,
            "--slice-budget" => slice_budget = parse_positive_u64(flag, value()?)?,
            "--budget" => budget = Some(parse_positive_u64(flag, value()?)?),
            "--nvme" => nvme = Some(crate::shared::device_options::disk(value()?)?),
            "--virtio-blk" => virtio_blk = Some(crate::shared::device_options::disk(value()?)?),
            "--load-state" => load_state = Some(Path::new(value()?)),
            "--save-state-on-exit" => save_state = Some(Path::new(value()?)),
            "--serial-log" => serial_log = Some(Path::new(value()?)),
            "--emit-jit-stats" => emit_jit_stats = true,
            "--telemetry-log" => telemetry_log = Some(Path::new(value()?)),
            "--quiet-serial" => quiet_serial = true,
            "--expect" => expect = Some(value()?),
            "--timeout-secs" => {
                let secs = parse_positive_u64(flag, value()?)?;
                if secs > MAX_TIMEOUT_SECS {
                    return Err(format!("--timeout-secs must be in 1..={MAX_TIMEOUT_SECS}"));
                }
                timeout = Some(Duration::from_secs(secs));
            }
            _ if wave.parse(flag, value)? => {}
            other => return Err(format!("unknown arm64 option: {other}")),
        }
    }

    if xnu && boot.needs_video(wave.gpu.is_some()) && !seen.contains("--machine-profile") {
        board = Arm64MachineProfile::Vmapple;
    }
    boot.validate(board, wave.gpu.is_some(), xnu, initrd.is_some())?;
    if board == Arm64MachineProfile::Vmapple {
        if cpus > 32 || memory_mib > ((1 << 40) - RAM_BASE) >> 20 {
            return Err("vmapple supports at most 32 CPUs and RAM ending at 1 TiB".into());
        }
        if initrd.is_some() || dtb_out.is_some() || (!xnu && cmdline.is_some()) {
            return Err(
                "vmapple has no Linux FDT: omit --dtb-out, --initrd and non-XNU --cmdline".into(),
            );
        }
    }
    if firmware.is_some()
        && (board != Arm64MachineProfile::Vmapple
            || image.is_some()
            || xnu
            || load_addr.is_some()
            || entry_pc.is_some())
    {
        return Err("--firmware requires --machine-profile vmapple without --image, --kernel, --xnu-boot, --load-addr or --entry".into());
    }
    if image.is_none() && firmware.is_none() {
        return Err("either --image or --kernel is required (or vmapple --firmware)".into());
    }
    let firmware = firmware
        .map(|p| crate::shared::device_options::binary(p, "--firmware", FW_SIZE))
        .transpose()?;
    if xnu {
        if initrd.is_some() || dtb_out.is_some() {
            return Err("--xnu-boot conflicts with --initrd and --dtb-out".into());
        }
        if cmdline.is_some_and(|s| s.len() >= 608) || load_addr.is_some_and(|n| n % 16384 != 0) {
            return Err(
                "--xnu-boot needs a 16 KiB aligned load address and at most 607 command-line bytes"
                    .into(),
            );
        }
    }
    if net_nat && wave.network.is_some() {
        return Err("--net-nat conflicts with --net-mode".into());
    }
    if net_nat {
        wave.network = Some(Default::default());
    }
    if let (Some(net), Some(mac)) = (&mut wave.network, wave.net_mac) {
        net.guest_mac = mac;
        net.validate().map_err(|e| format!("--net-mac: {e}"))?;
    }
    let control_addr = match &control {
        Some(ControlEndpointSpec::NamedPipe(s)) => {
            Some(fyrun_host::IpcAddress::NamedPipe(s.clone()))
        }
        Some(ControlEndpointSpec::UnixSocket(s)) => {
            Some(fyrun_host::IpcAddress::UnixSocket(s.into()))
        }
        _ => None,
    };
    wave.validate(&[vsock_socket.as_ref(), control_addr.as_ref()])?;
    let plugin = plugin_path
        .map(channels::PluginSpec::parse)
        .transpose()
        .map_err(|e| format!("--plugin-spec: {e}"))?;
    if let Some(spec) = &plugin {
        wave.validate(&[Some(&spec.endpoint)])?;
    }
    let ram_size = memory_mib
        .checked_mul(MemoryLayout::MIB)
        .filter(|n| *n <= isize::MAX as u64)
        .ok_or("--memory-mib exceeds address space")?;
    let ram_end = RAM_BASE
        .checked_add(ram_size)
        .ok_or("--memory-mib overflows physical address space")?;
    if vsock_socket.is_some() {
        vsock_cid.get_or_insert(3);
    }
    for (flag, addr) in [("--load-addr", load_addr), ("--entry", entry_pc)] {
        let Some(addr) = addr else { continue };
        if addr & 3 != 0 || addr < RAM_BASE || addr >= ram_end {
            return Err(format!(
                "{flag} {addr:#x} must be 4-byte aligned inside RAM ({RAM_BASE:#x}..{ram_end:#x})"
            ));
        }
    }
    super::vmapple::check_distinct_outputs(&[
        ("--boot-fb-ppm", boot.ppm),
        ("--serial-log", serial_log),
        ("--telemetry-log", telemetry_log),
        ("--save-state-on-exit", save_state),
        ("--dtb-out", dtb_out),
    ])?;
    if load_state.is_some() && dtb_out.is_some() {
        return Err("--dtb-out cannot be combined with --load-state".into());
    }
    if let (Some(nvme_disk), Some(blk_disk)) = (&nvme, &virtio_blk)
        && !(nvme_disk.ro && blk_disk.ro)
        && nvme_disk.path == blk_disk.path
    {
        return Err("a writable image cannot occupy both disk slots".into());
    }
    let budget = budget.unwrap_or(if timeout.is_some() || control.is_some() {
        u64::MAX
    } else {
        DEFAULT_STEP_BUDGET
    });

    let profile = profile_path
        .map(crate::shared::device_options::profile)
        .transpose()?;
    Ok(Some(Arm64Args {
        boot,
        board,
        firmware,
        image,
        load_addr,
        entry_pc,
        initrd,
        cmdline,
        dtb_out,
        cpus,
        ram_size,
        engine,
        engine_explicit: seen.contains("--engine"),
        pauth,
        budget,
        realtime: realtime || control.is_some() || vsock_socket.is_some(),
        vsock_cid,
        vsock_socket,
        plugin,
        slice_budget,
        control,
        profile,
        display,
        wave,
        xnu,
        nvme,
        virtio_blk,
        load_state,
        save_state,
        serial_log,
        quiet_serial,
        telemetry_log,
        emit_jit_stats,
        expect,
        timeout,
    }))
}

pub fn run(args: &[String]) -> Result<ExitCode, AppError> {
    let Some(parsed) = parse(args).map_err(AppError::Cli)? else {
        eprintln!(
            "{USAGE}\n{}\n{}",
            super::vmapple::RX_HELP,
            crate::shared::device_options::HELP
        );
        return Ok(ExitCode::from(EXIT_OK));
    };
    super::run::run(parsed)
}
