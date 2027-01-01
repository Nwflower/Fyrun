//! Platform-independent validation for the Q35 command.
#[cfg(test)]
mod tests;

use super::{q35_plugin as plugin, q35_run};
use crate::shared::cli_args::{AppError, EXIT_OK};
use crate::shared::device_options::{Disk, disk};
use fyrun_control::protocol::ControlEndpointSpec;
use fyrun_devices::PciSlot;
use fyrun_devices::pc::Window;
use fyrun_host::IpcAddress;
use fyrun_host::net::PortForwardSpec;
use fyrun_types::MemoryLayout;
use std::{collections::HashSet, path::Path, process::ExitCode, time::Duration};

const USAGE: &str = r"Usage: fyrun run [--arch x86_64|arm64] [options]
  --arch <x86_64|arm64>  Target guest arch (default x86_64; 'arm64' forwards to fyrun arm64)
  --firmware-code <path> [--firmware-vars <path>]  OVMF, saves VARS on shutdown/reset
  --firmware-vars-readonly  Keep changes in guest memory only
  --kernel <path> [--initrd <path>] [--cmdline <str>]  direct Linux bzImage
  Choose exactly one boot source, including when restoring state.

  --cpus <1..=64>        vCPUs (default 1)
  --memory-mib <MiB>     RAM (default 256)
  --mmio64-gib <GiB>     PCI64 window size (default extends to 64 TiB)
  --nvme <path>[,ro]     RAW or QCOW2 system disk (default writable)
  --nvme-opencore <path>[,ro]  OpenCore disk on a second NVMe controller at 00:0b.0
  --nvme-extra <path>[,ro]  Additional NVMe disk, repeat up to four times (00:15..18)
  --virtio-blk <path>[,ro]  RAW or QCOW2 block disk (default writable)
  --xhci                 xHCI with boot keyboard and absolute tablet
  --virtio-net           disconnected Ethernet
  --net-mac <MAC>        Nonzero unicast xx:xx:xx:xx:xx:xx for the Ethernet NIC
  --virtio-sound         VirtIO Sound host playback and capture
  --vsock-cid <u64>      guest CID >= 3 (default 3 with --vsock-socket)
  --vsock-socket <path>  local packet socket or Windows named pipe
  --plugin-spec <path>   pinned stateless RDBP v1 worker JSON
  --gpu-dylib <path>     trusted native reims_vgpu ABI library
  --apple-profile <macpro7_1|imacpro1_1|imac19_1|macbookpro16_1|macos|darwin|skylake>
  --applesmc-osk <key>   Register Apple SMC with 64 ASCII bytes
  --applesmc-osk-file <path>  Register Apple SMC from a 64-byte ASCII file
  --display <WxH>        GPU resolution (default 1280x720)
  --screenshot-out <path>  Publish final GPU frame to a new PNG
  --gpu-rom <path>       PCI option ROM, 1 byte to 16 MiB (requires native GPU)
  --pool-mib <N>         Reserve 2..=65536 MiB, even (alias --gpu-pool-mib)
  --bootorder <paths>    Nonempty fw_cfg bootorder
  --profile <path>       Validate a JSON TuningProfile (up to 64 KiB)
  --port-forward <[127.0.0.1:]h:g>  NAT TCP forward, repeatable
  --window               Open the guest display window
  --window-title <title>  Override the window title (default Reims macOS or FyRun)
  --native-fullscreen    Borderless fullscreen (implies --window)
  --exit-hotkey <chord>  Publish native_exit_menu (implies --window)
  --control <stdio|pipe:\\.\pipe\<name>|unix:<path>>  local JSON-line RPC v1
  --load-state <path>    restore before running
  --save-state-on-exit <path>  publish to a new snapshot file
  --serial-log <path>    write COM1 to a new file
  --quiet-serial         suppress COM1 on stdout
  --expect <text>        stop on COM1 match, fail if absent
  --timeout-secs <secs>  stop after a positive number of seconds
  --help, -h             show this help";

#[derive(Default)]
pub struct Args<'a> {
    pub devices: crate::shared::device_options::Options<'a>,
    pub code: Option<&'a Path>,
    pub vars: Option<&'a Path>,
    pub vars_readonly: bool,
    pub kernel: Option<&'a Path>,
    pub initrd: Option<&'a Path>,
    pub cmdline: Option<&'a str>,
    pub cpus: u16,
    pub ram: u64,
    pub mmio64: Option<Window>,
    pub nvme: Option<Disk<'a>>,
    pub opencore: Option<Disk<'a>>,
    pub extras: Vec<Disk<'a>>,
    pub blk: Option<Disk<'a>>,
    pub xhci: bool,
    pub net: bool,
    pub sound: bool,
    pub cid: Option<u64>,
    pub socket: Option<IpcAddress>,
    pub plugin: Option<fyrun_machine_x86::PluginSpec>,
    pub gpu: Option<&'a Path>,
    pub control: Option<ControlEndpointSpec>,
    pub native: crate::shared::native_mode::WindowArgs,
    pub window_title: &'a str,
    pub apple: Option<fyrun_devices::pc::smbios::AppleProfile>,
    pub osk: Option<fyrun_devices::pc::smc::Osk>,
    pub display: Option<(u32, u32)>,
    pub screenshot: Option<&'a Path>,
    pub rom: Option<Vec<u8>>,
    pub bootorder: Option<String>,
    pub pool: Option<u64>,
    pub profile: Option<fyrun_types::TuningProfile>,
    pub load: Option<&'a Path>,
    pub save: Option<&'a Path>,
    pub serial: Option<&'a Path>,
    pub quiet: bool,
    pub expect: Option<&'a str>,
    pub timeout: Option<Duration>,
}

pub(super) fn control(value: &str) -> Result<IpcAddress, String> {
    if let Some(pipe) = value.strip_prefix("pipe:")
        && let Some(name) = pipe.strip_prefix(r"\\.\pipe\")
        && !matches!(name, "" | "." | "..")
        && !name.contains(['\\', '/'])
        && pipe.encode_utf16().count() <= 256
    {
        if !cfg!(windows) {
            return Err("--control pipe requires Windows".into());
        }
        return Ok(IpcAddress::NamedPipe(pipe.into()));
    }
    if let Some(path) = value.strip_prefix("unix:")
        && Path::new(path).file_name().is_some()
        && path.len() < 108
        && !path.ends_with('/')
    {
        if cfg!(windows) {
            return Err("--control on Windows requires a local pipe".into());
        }
        return Ok(IpcAddress::UnixSocket(path.into()));
    }
    Err(r"expected --control stdio, pipe:\\.\pipe\<name> or unix:<path>".into())
}

impl<'a> Args<'a> {
    pub(super) fn nvme_disks(&self) -> impl Iterator<Item = (PciSlot, &Disk<'a>)> {
        self.nvme
            .iter()
            .map(|d| (PciSlot::NvmeSystem, d))
            .chain(self.opencore.iter().map(|d| (PciSlot::NvmeOpenCore, d)))
            .chain(PciSlot::NVME_EXTRAS.into_iter().zip(&self.extras))
    }

    pub(super) fn disks(&self) -> impl Iterator<Item = &Disk<'a>> {
        self.nvme_disks().map(|(_, d)| d).chain(&self.blk)
    }

    pub(super) fn disk_pairs(&self) -> impl Iterator<Item = (&Disk<'a>, &Disk<'a>)> {
        self.disks()
            .enumerate()
            .flat_map(move |(i, a)| self.disks().skip(i + 1).map(move |b| (a, b)))
    }
}

fn number(flag: &str, value: &str, unit: u64) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(|| format!("invalid {flag}: {value} (expected a positive integer in range)"))
}

fn parse_osk(raw: &[u8], flag: &str) -> Result<fyrun_devices::pc::smc::Osk, String> {
    let invalid = || format!("{flag} requires exactly 64 ASCII bytes");
    if !raw.is_ascii() {
        return Err(invalid());
    }
    Ok(fyrun_devices::pc::smc::Osk::new(
        raw.try_into().map_err(|_| invalid())?,
    ))
}

fn parse(args: &[String]) -> Result<Args<'_>, String> {
    let mut a = Args {
        cpus: 1,
        ram: 256 << 20,
        ..Default::default()
    };
    let mut size = None;
    let mut forwards = Vec::new();
    let mut control_addr = None;
    let mut plugin_path = None;
    let mut seen = HashSet::new();
    let mut it = args.iter().map(String::as_str);
    while let Some(flag) = it.next() {
        if !seen.insert(flag) && !matches!(flag, "--port-forward" | "--nvme-extra") {
            return Err(format!("duplicate run option: {flag}"));
        }
        let mut value = || {
            it.next()
                .filter(|v| !v.is_empty() && !v.starts_with("--") && *v != "-h")
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match flag {
            "--firmware-code" => a.code = Some(Path::new(value()?)),
            "--firmware-vars" => a.vars = Some(Path::new(value()?)),
            "--firmware-vars-readonly" => a.vars_readonly = true,
            "--kernel" => a.kernel = Some(Path::new(value()?)),
            "--initrd" => a.initrd = Some(Path::new(value()?)),
            "--cmdline" => a.cmdline = Some(value()?),
            "--cpus" => {
                a.cpus = value()?
                    .parse()
                    .ok()
                    .filter(|n| (1..=64).contains(n))
                    .ok_or("--cpus must be in 1..=64")?
            }
            "--memory-mib" => a.ram = number(flag, value()?, MemoryLayout::MIB)?,
            "--mmio64-gib" => size = Some(number(flag, value()?, MemoryLayout::GIB)?),
            "--nvme" => a.nvme = Some(disk(value()?)?),
            "--nvme-opencore" => a.opencore = Some(disk(value()?)?),
            "--nvme-extra" => {
                if a.extras.len() == PciSlot::NVME_EXTRAS.len() {
                    return Err("--nvme-extra supports at most four disks".into());
                }
                a.extras.push(disk(value()?)?);
            }
            "--virtio-blk" => a.blk = Some(disk(value()?)?),
            "--xhci" => a.xhci = true,
            "--virtio-net" => a.net = true,
            "--net-mac" => {
                a.devices.net_mac = Some(
                    fyrun_host::net::parse_mac(value()?).map_err(|e| e.replace("--mac", flag))?,
                );
            }
            "--virtio-sound" => a.sound = true,
            "--vsock-cid" => {
                a.cid = Some(
                    value()?
                        .parse::<u64>()
                        .ok()
                        .filter(|n| *n >= 3)
                        .ok_or("--vsock-cid must be an integer >= 3")?,
                )
            }
            "--vsock-socket" => {
                a.socket =
                    Some(plugin::address(value()?).map_err(|e| format!("--vsock-socket: {e}"))?)
            }
            "--plugin-spec" => plugin_path = Some(Path::new(value()?)),
            "--gpu-dylib" => a.gpu = Some(Path::new(value()?)),
            "--control" => {
                let spec = value()?;
                if spec != "stdio" {
                    control_addr = Some(control(spec)?);
                }
                a.control = Some(ControlEndpointSpec::parse(spec).map_err(|e| e.to_string())?);
            }
            "--apple-profile" => {
                use fyrun_devices::pc::smbios::{AppleModel, AppleProfile};
                let model = match value()? {
                    "macos" | "darwin" | "skylake" | "imac19_1" => AppleModel::IMac19_1,
                    "macpro7_1" => AppleModel::MacPro7_1,
                    "imacpro1_1" => AppleModel::IMacPro1_1,
                    "macbookpro16_1" => AppleModel::MacBookPro16_1,
                    _ => return Err("unknown --apple-profile (see run --help)".into()),
                };
                a.apple = Some(AppleProfile::new(model, 17));
            }
            "--applesmc-osk" => {
                if a.osk.is_some() {
                    return Err("--applesmc-osk conflicts with --applesmc-osk-file".into());
                }
                a.osk = Some(parse_osk(value()?.as_bytes(), flag)?);
            }
            "--applesmc-osk-file" => {
                if a.osk.is_some() {
                    return Err("--applesmc-osk conflicts with --applesmc-osk-file".into());
                }
                let raw = crate::shared::device_options::binary(Path::new(value()?), flag, 66)?;
                let trimmed = raw
                    .strip_suffix(b"\r\n")
                    .or_else(|| raw.strip_suffix(b"\n"))
                    .unwrap_or(&raw);
                a.osk = Some(parse_osk(trimmed, flag)?);
            }
            "--display" => a.display = Some(crate::shared::cli_args::parse_display(value()?)?),
            "--screenshot-out" => a.screenshot = Some(Path::new(value()?)),
            "--gpu-rom" => {
                a.rom = Some(crate::shared::device_options::binary(
                    Path::new(value()?),
                    flag,
                    16 << 20,
                )?)
            }
            "--bootorder" => {
                let order = value()?;
                if order.contains('\0') {
                    return Err("--bootorder cannot contain NUL".into());
                }
                a.bootorder = Some(order.into());
            }
            "--pool-mib" | "--gpu-pool-mib" => {
                if a.pool.is_some() {
                    return Err("duplicate --pool-mib or --gpu-pool-mib".into());
                }
                let n = number(flag, value()?, MemoryLayout::MIB)?;
                if n > 64 << 30 || !n.is_multiple_of(2 << 20) {
                    return Err("--pool-mib must be even and in 2..=65536".into());
                }
                a.pool = Some(n);
            }
            "--profile" => a.profile = Some(crate::shared::device_options::profile(value()?)?),
            "--port-forward" => forwards.push(PortForwardSpec::parse(value()?)?),
            "--window" => a.native.enabled = true,
            "--window-title" => a.window_title = value()?,
            "--native-fullscreen" => a.native.fullscreen = true,
            "--exit-hotkey" => a.native.set_hotkey(value()?)?,
            "--load-state" => a.load = Some(Path::new(value()?)),
            "--save-state-on-exit" => a.save = Some(Path::new(value()?)),
            "--serial-log" => a.serial = Some(Path::new(value()?)),
            "--quiet-serial" => a.quiet = true,
            "--expect" => a.expect = Some(value()?),
            "--timeout-secs" => a.timeout = Some(Duration::from_secs(number(flag, value()?, 1)?)),
            _ if a.devices.parse(flag, value)? => {}
            _ => return Err(format!("unknown run option: {flag}")),
        }
    }
    if a.window_title.is_empty() {
        a.window_title = if a.apple.is_some() {
            "Reims macOS"
        } else {
            "FyRun"
        };
    }
    validate_display(&a)?;
    configure_channels(&mut a, forwards, control_addr, plugin_path)?;
    validate_boot(&a)?;
    a.mmio64 = Some(mmio_window(&a, size)?);
    Ok(a)
}

fn validate_display(a: &Args<'_>) -> Result<(), String> {
    if a.devices.gpu.is_some() && a.gpu.is_some() {
        return Err("--reims-gpu-lib conflicts with --gpu-dylib".into());
    }
    if a.rom.is_some() && a.gpu.or(a.devices.gpu).is_none() {
        return Err("--gpu-rom requires --gpu-dylib or --reims-gpu-lib".into());
    }
    if let Some(path) = a.screenshot {
        if [a.load, a.save, a.serial].contains(&Some(path)) {
            return Err("--screenshot-out requires a distinct path".into());
        }
        fyrun_host::output::validate_new_target("screenshot", path)
            .map_err(|e| format!("--screenshot-out: {e}"))?;
    }
    Ok(())
}

fn configure_channels(
    a: &mut Args<'_>,
    forwards: Vec<PortForwardSpec>,
    control_addr: Option<IpcAddress>,
    plugin_path: Option<&Path>,
) -> Result<(), String> {
    if !forwards.is_empty() {
        let network = a.devices.network.get_or_insert_with(Default::default);
        network.port_forwards = forwards;
        network
            .validate()
            .map_err(|e| format!("--port-forward: {e}"))?;
    }
    if a.devices.network.is_some() && a.net {
        return Err("--net-mode conflicts with --virtio-net".into());
    }
    if let (Some(net), Some(mac)) = (&mut a.devices.network, a.devices.net_mac) {
        net.guest_mac = mac;
        net.validate().map_err(|e| format!("--net-mac: {e}"))?;
    }
    a.devices
        .validate(&[a.socket.as_ref(), control_addr.as_ref()])?;
    a.plugin = plugin_path
        .map(plugin::read)
        .transpose()
        .map_err(|e| format!("--plugin-spec: {e}"))?;
    if let Some(spec) = &a.plugin {
        a.devices.validate(&[Some(&spec.address)])?;
    }
    if let Some(socket) = &a.socket {
        if a.plugin
            .as_ref()
            .is_some_and(|p| p.hello.kind == fyrun_types::RdbpDeviceKind::Vsock)
        {
            return Err("--vsock-socket conflicts with vsock plugin".into());
        }
        if control_addr.as_ref() == Some(socket)
            || a.plugin.as_ref().is_some_and(|p| p.address == *socket)
        {
            return Err("--vsock-socket requires a distinct address".into());
        }
        a.cid.get_or_insert(3);
    }
    if a.plugin
        .as_ref()
        .is_some_and(|p| Some(&p.address) == control_addr.as_ref())
    {
        return Err("--plugin-spec requires a distinct address".into());
    }
    if let Some(p) = &a.plugin
        && a.cid.is_some()
        && p.hello.kind == fyrun_types::RdbpDeviceKind::Vsock
    {
        p.validate_vsock()
            .map_err(|e| format!("--plugin-spec: {e}"))?;
    }
    Ok(())
}

fn validate_boot(a: &Args<'_>) -> Result<(), String> {
    if a.code.is_some() == a.kernel.is_some() {
        return Err("choose exactly one of --firmware-code or --kernel".into());
    }
    if a.vars.is_some() && a.code.is_none() {
        return Err("--firmware-vars requires --firmware-code".into());
    }
    if a.vars_readonly && a.vars.is_none() {
        return Err("--firmware-vars-readonly requires --firmware-vars".into());
    }
    if (a.initrd.is_some() || a.cmdline.is_some()) && a.kernel.is_none() {
        return Err("--initrd and --cmdline require --kernel".into());
    }
    if a.serial.is_some() && a.serial == a.save {
        return Err("--serial-log and --save-state-on-exit require distinct paths".into());
    }
    for (left, right) in a.disk_pairs() {
        crate::shared::device_options::validate_disks(Some(left), Some(right))?;
    }
    Ok(())
}

fn mmio_window(a: &Args<'_>, size: Option<u64>) -> Result<Window, String> {
    let layout = MemoryLayout::macos_q35();
    let base = layout
        .high_ram_base
        .checked_add(a.ram.saturating_sub(layout.low_ram_limit))
        .and_then(|end| end.checked_next_multiple_of(2 << 20))
        .and_then(|end| end.checked_add(a.pool.unwrap_or_default()))
        .and_then(|end| end.checked_next_multiple_of(MemoryLayout::GIB))
        .filter(|_| a.ram <= isize::MAX as u64)
        .ok_or("--memory-mib exceeds address space")?;
    let size = size
        .or_else(|| (1u64 << 46).checked_sub(base))
        .filter(|n| *n > 0 && base.checked_add(*n).is_some())
        .ok_or("invalid --mmio64-gib window above guest RAM")?;
    Ok(Window { base, size })
}

pub fn run(rest: &[String]) -> Result<ExitCode, AppError> {
    if rest.iter().any(|s| matches!(s.as_str(), "--help" | "-h")) {
        eprintln!("{USAGE}\n{}", crate::shared::device_options::HELP);
        return Ok(ExitCode::from(EXIT_OK));
    }
    let a = parse(rest).map_err(AppError::Cli)?;
    #[cfg(all(any(windows, target_os = "linux"), target_arch = "x86_64"))]
    {
        q35_run::run(a)
    }
    #[cfg(not(all(any(windows, target_os = "linux"), target_arch = "x86_64")))]
    {
        drop(a);
        Err(AppError::WhpUnavailable(
            "run requires x86-64 WHP or KVM".into(),
        ))
    }
}
