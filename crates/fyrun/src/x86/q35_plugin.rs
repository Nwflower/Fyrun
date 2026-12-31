//! Bounded configuration input. Worker::launch checks the executable it actually starts.
use fyrun_host::IpcAddress;
use fyrun_machine_x86::PluginSpec;
use fyrun_types::RdbpHandshake;
use serde::Deserialize;
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    #[serde(default = "crate::shared::device_options::schema_v1")]
    schema: u32,
    executable: PathBuf,
    #[serde(alias = "sha256")]
    artifact_sha256: String,
    #[serde(default)]
    args: Vec<String>,
    address: String,
    handshake: RdbpHandshake,
}

pub(super) fn address(s: &str) -> Result<IpcAddress, String> {
    #[cfg(windows)]
    {
        let pipe = s.strip_prefix("pipe:").unwrap_or(s);
        if pipe.starts_with(r"\\.\pipe\") {
            return super::q35_args::control(&format!("pipe:{pipe}"));
        }
        if pipe.contains([':', '\0']) {
            return Err("invalid local named pipe".into());
        }
        if pipe.encode_utf16().count() > 247 {
            return Err("pipe name too long".into());
        }
        IpcAddress::local(pipe).map_err(|e| e.to_string())
    }
    #[cfg(target_os = "linux")]
    {
        let path = s.strip_prefix("unix:").unwrap_or(s);
        if path.len() >= 108 || path.contains('\0') || path.starts_with("pipe:") {
            return Err("invalid Unix socket path".into());
        }
        super::q35_args::control(&format!("unix:{path}"))
    }
}

pub(super) fn read(path: &Path) -> Result<PluginSpec, String> {
    const LIMIT: u64 = 65536;
    let mut buf = Vec::new();
    File::open(path)
        .and_then(|f| f.take(LIMIT + 1).read_to_end(&mut buf))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if buf.len() as u64 > LIMIT {
        return Err("spec exceeds 64 KiB".into());
    }
    let input: Spec = serde_json::from_slice(&buf).map_err(|e| e.to_string())?;
    if input.schema != 1 {
        return Err(format!("unsupported plugin schema {}", input.schema));
    }
    let spec = PluginSpec {
        executable: input.executable,
        artifact_sha256: input.artifact_sha256,
        args: input.args,
        address: address(&input.address)?,
        hello: input.handshake,
    };
    spec.validate().map_err(|e| e.to_string())?;
    Ok(spec)
}
