//! Common opt-in peripherals for Q35 and vmapple. Parsing never opens a device.
use fyrun_host::{
    IpcAddress,
    net::{HostNetConfig, NetMode},
};
use std::path::Path;

pub const HELP: &str = r"  --net-mode nat|switch:<addr>[:nat]|bridge:<iface>  VirtIO Ethernet
  --backing-root <dir>   Restrict QCOW2 disks and backing files to this directory (repeatable)
  --usb-uac              USB playback/capture (vmapple: alias for --virtio-sound)
  --usb-trackpad         USB multi-touch trackpad
  --usb-cable <addr>     Pair xHCI with a gadget via hub usb-cable
  --usb-host <path>      Pass through a WinUSB-bound host USB device interface
  --wireless-bus <addr>  PCI WLAN and USB Bluetooth via hub wireless-bus
  --virtio-fs <tag>=<host_dir>[:ro]  Export a directory (default writable)
  --virtio-console <port_name>  Named guest port, TX to stderr
  --reims-gpu-lib <path>  Trusted native reims_vgpu ABI library
  <addr> is a local pipe name on Windows or a Unix socket path on Linux.";

#[derive(Default)]
pub struct Options<'a> {
    pub backing_roots: Vec<std::path::PathBuf>,
    pub network: Option<HostNetConfig>,
    pub net_mac: Option<[u8; 6]>,
    pub uac: bool,
    pub trackpad: bool,
    pub cable: Option<(IpcAddress, IpcAddress)>,
    pub usb_host: Option<&'a str>,
    pub radio: Option<IpcAddress>,
    pub export: Option<(&'a str, &'a Path, bool)>,
    pub console: Option<&'a str>,
    pub gpu: Option<&'a Path>,
}

pub fn address(raw: &str) -> Result<IpcAddress, String> {
    #[cfg(windows)]
    {
        let pipe = raw.strip_prefix("pipe:").unwrap_or(raw);
        let name = pipe.strip_prefix(r"\\.\pipe\").unwrap_or(pipe);
        if !name.trim().is_empty() && !name.contains(':') && name.encode_utf16().count() <= 247 {
            return IpcAddress::local(name).map_err(|e| e.to_string());
        }
    }
    #[cfg(target_os = "linux")]
    {
        let path = raw.strip_prefix("unix:").unwrap_or(raw);
        if !path.trim().is_empty()
            && !path.contains(['\0', ':'])
            && path.len() < 108
            && !path.ends_with('/')
            && Path::new(path).file_name().is_some()
        {
            return Ok(IpcAddress::UnixSocket(path.into()));
        }
    }
    Err(format!("invalid local IPC address {raw:?}"))
}

pub fn cable_addresses(raw: &str) -> Result<(IpcAddress, IpcAddress), String> {
    Ok((address(raw)?, address(&format!("{raw}.host"))?))
}

fn network(raw: &str) -> Result<HostNetConfig, String> {
    let mode = if raw == "nat" {
        NetMode::Nat
    } else if let Some(arg) = raw.strip_prefix("switch:") {
        let endpoint = arg.strip_suffix(":nat");
        NetMode::Switch {
            address: address(endpoint.unwrap_or(arg))?,
            uplink_nat: endpoint.is_some(),
        }
    } else if let Some(interface) = raw.strip_prefix("bridge:") {
        NetMode::Bridge {
            interface: interface.into(),
        }
    } else {
        return Err("expected nat, switch:<addr>[:nat] or bridge:<iface>".into());
    };
    let config = HostNetConfig {
        mode,
        ..Default::default()
    };
    config.validate().map_err(|e| e.to_string())?;
    Ok(config)
}

fn export(raw: &str) -> Result<(&str, &Path, bool), String> {
    let invalid = "expected --virtio-fs <tag>=<host_dir>[:ro] (tag 1..=36 bytes)";
    let (tag, dir) = raw.split_once('=').ok_or(invalid)?;
    let ro = dir.strip_suffix(":ro");
    let dir = ro.unwrap_or(dir);
    // Keep the drive colon in an absolute Windows path, reject unknown access modes.
    let tail = if cfg!(windows)
        && dir.as_bytes().get(1) == Some(&b':')
        && dir.as_bytes()[0].is_ascii_alphabetic()
        && matches!(dir.as_bytes().get(2), Some(b'/' | b'\\'))
    {
        &dir[2..]
    } else {
        dir
    };
    if tag.trim().is_empty()
        || tag.len() > 36
        || tag.contains('\0')
        || tail.trim().is_empty()
        || tail.contains([':', '\0'])
    {
        return Err(invalid.into());
    }
    Ok((tag, Path::new(dir), ro.is_some()))
}

impl<'a> Options<'a> {
    pub fn parse(
        &mut self,
        flag: &str,
        value: impl FnOnce() -> Result<&'a str, String>,
    ) -> Result<bool, String> {
        match flag {
            "--net-mode" => {
                self.network = Some(network(value()?).map_err(|e| format!("{flag}: {e}"))?)
            }
            "--backing-root" => {
                let dir = Path::new(value()?)
                    .canonicalize()
                    .map_err(|e| format!("{flag}: {e}"))?;
                if !dir.is_dir() {
                    return Err("--backing-root requires a directory".into());
                }
                self.backing_roots.push(dir);
            }
            "--usb-uac" => self.uac = true,
            "--usb-trackpad" => self.trackpad = true,
            "--usb-cable" => self.cable = Some(cable_addresses(value()?)?),
            "--usb-host" => {
                let raw = value()?;
                if raw.trim().is_empty() || raw.contains('\0') {
                    return Err("--usb-host requires a non-empty device interface path".into());
                }
                self.usb_host = Some(raw);
            }
            "--wireless-bus" => self.radio = Some(address(value()?)?),
            "--virtio-fs" => self.export = Some(export(value()?)?),
            "--virtio-console" => {
                let name = value()?;
                if name.trim().is_empty() || name.len() > 255 || name.contains('\0') {
                    return Err("expected --virtio-console name of 1..=255 bytes".into());
                }
                self.console = Some(name);
            }
            "--reims-gpu-lib" => self.gpu = Some(Path::new(value()?)),
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub fn validate(&self, other: &[Option<&IpcAddress>]) -> Result<(), String> {
        if self.cable.is_some() && self.usb_host.is_some() {
            return Err("--usb-host conflicts with --usb-cable".into());
        }
        let switch = match self.network.as_ref().map(|n| &n.mode) {
            Some(NetMode::Switch { address, .. }) => Some(address),
            _ => None,
        };
        let endpoints = [
            switch,
            self.radio.as_ref(),
            self.cable.as_ref().map(|p| &p.0),
            self.cable.as_ref().map(|p| &p.1),
        ];
        for (i, addr) in endpoints.iter().enumerate() {
            let Some(addr) = addr else { continue };
            if endpoints[..i]
                .iter()
                .chain(other)
                .flatten()
                .any(|peer| match (addr, peer) {
                    (IpcAddress::NamedPipe(a), IpcAddress::NamedPipe(b)) => {
                        a.eq_ignore_ascii_case(b)
                    }
                    _ => addr == peer,
                })
            {
                return Err("device and control IPC addresses must be distinct".into());
            }
        }
        Ok(())
    }
}

pub fn gpu_pool_size(raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .ok()
        .filter(|n| (2..=65536).contains(n) && n.is_multiple_of(2))
        .map(|n| n * fyrun_types::MemoryLayout::MIB)
        .ok_or_else(|| "--pool-mib must be even and in 2..=65536".into())
}

pub fn profile(path: &str) -> Result<fyrun_types::TuningProfile, String> {
    use fyrun_types::MAX_TUNING_PROFILE_BYTES;
    use std::{fs::File, io::Read};
    let file = File::open(path).map_err(|e| format!("--profile {path}: {e}"))?;
    if !file
        .metadata()
        .map_err(|e| format!("--profile: {e}"))?
        .is_file()
    {
        return Err("--profile requires a regular file".into());
    }
    let mut raw = String::new();
    file.take(MAX_TUNING_PROFILE_BYTES as u64 + 1)
        .read_to_string(&mut raw)
        .map_err(|e| format!("--profile: {e}"))?;
    fyrun_host::parse_tuning_profile(&raw).map_err(|e| format!("--profile: {e}"))
}

pub fn schema_v1() -> u32 {
    1
}

pub fn binary(path: &Path, flag: &str, limit: u64) -> Result<Vec<u8>, String> {
    use std::{fs, io::Read};
    let io_err = |e| format!("{flag} {}: {e}", path.display());
    let meta = fs::symlink_metadata(path).map_err(io_err)?;
    if !meta.is_file() || !(1..=limit).contains(&meta.len()) {
        return Err(format!(
            "{flag} requires a regular, non-symlink file of 1..={limit} bytes"
        ));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(limit + 1).read_to_end(&mut bytes))
        .map_err(io_err)?;
    if bytes.len() as u64 != meta.len() {
        return Err(format!("{flag} size changed during read"));
    }
    Ok(bytes)
}

pub struct Disk<'a> {
    pub path: &'a Path,
    pub ro: bool,
}

pub fn disk(value: &str) -> Result<Disk<'_>, String> {
    let (name, ro) = match value.rsplit_once(',') {
        Some((name, "ro")) if !name.is_empty() => (name, true),
        Some(_) => return Err("expected disk <path>[,ro]".into()),
        None => (value, false),
    };
    Ok(Disk {
        path: Path::new(name),
        ro,
    })
}

pub fn validate_disks(nvme: Option<&Disk<'_>>, blk: Option<&Disk<'_>>) -> Result<(), String> {
    if let (Some(nvme), Some(blk)) = (nvme, blk)
        && !(nvme.ro && blk.ro)
        && nvme.path == blk.path
    {
        return Err("a writable image cannot occupy both disk slots".into());
    }
    Ok(())
}
