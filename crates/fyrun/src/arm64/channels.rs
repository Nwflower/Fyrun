//! Strict local endpoint and RDBP launch manifest parsing.
use fyrun_host::IpcAddress;
use fyrun_machine_arm64::platform::plugin::{self, Plugin};
use fyrun_types::{RdbpHandshake, VmmError};
use serde::Deserialize;
use std::{fs, io::Read, path::PathBuf};

pub(super) fn address(raw: &str) -> Result<IpcAddress, String> {
    #[cfg(windows)]
    {
        let name = raw.strip_prefix(r"\\.\pipe\").unwrap_or(raw);
        if name.encode_utf16().count() <= 247 {
            return IpcAddress::local(name).map_err(|e| e.to_string());
        }
    }
    #[cfg(target_os = "linux")]
    if !raw.contains('\0')
        && raw.len() < 108
        && !raw.ends_with('/')
        && std::path::Path::new(raw).file_name().is_some()
    {
        return Ok(IpcAddress::UnixSocket(raw.into()));
    }
    Err("invalid local IPC address".into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    #[serde(default = "crate::shared::device_options::schema_v1")]
    schema: u32,
    executable: PathBuf,
    #[serde(alias = "artifact_sha256")]
    sha256: String,
    #[serde(default)]
    args: Vec<String>,
    address: String,
    handshake: RdbpHandshake,
}

pub struct PluginSpec {
    manifest: Manifest,
    pub(super) endpoint: IpcAddress,
}

impl PluginSpec {
    pub(super) fn parse(path: &str) -> Result<Self, String> {
        const MAX: u64 = 65536;
        if !fs::metadata(path).map_err(|e| e.to_string())?.is_file() {
            return Err("expected a regular manifest file".into());
        }
        let mut bytes = Vec::new();
        fs::File::open(path)
            .and_then(|f| f.take(MAX + 1).read_to_end(&mut bytes))
            .map_err(|e| e.to_string())?;
        if bytes.len() > MAX as usize {
            return Err("manifest exceeds 64 KiB".into());
        }
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if manifest.schema != 1
            || !manifest.executable.is_file()
            || manifest.args.iter().any(|arg| arg.contains('\0'))
            || manifest.sha256.len() != 64
            || !manifest
                .sha256
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err("invalid RDBP manifest schema, executable, arguments or SHA-256".into());
        }
        plugin::validate(&manifest.handshake).map_err(|e| e.to_string())?;
        let endpoint = address(&manifest.address)?;
        Ok(Self { manifest, endpoint })
    }

    pub fn launch(self) -> Result<Plugin, VmmError> {
        let m = self.manifest;
        Plugin::launch(
            &m.executable,
            &m.sha256,
            &m.args,
            &self.endpoint,
            m.handshake,
        )
    }
}
