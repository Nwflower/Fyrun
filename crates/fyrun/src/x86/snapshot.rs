//! Stopped-machine snapshots for boot and run.
use crate::arm64::snapshot::publish_with;
#[cfg(windows)]
use std::path::{Component, Prefix};
use std::{
    fs::{self, File},
    io::BufReader,
    path::Path,
};
use vmm_contracts::VmmError;
use vmm_machine_x86::Machine;

type Result<T> = std::result::Result<T, VmmError>;
fn error(e: impl ToString) -> VmmError {
    VmmError::Device(e.to_string())
}

fn validate_path(target: &Path) -> Result<()> {
    let path = target.as_os_str().as_encoded_bytes();
    if path.len() > 4096 || path.contains(&0) || target.file_name().is_none() {
        return Err(error(
            "expected a snapshot filename of at most 4096 bytes without NUL",
        ));
    }
    if target
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(error("snapshot path forbids parent traversal"));
    }
    #[cfg(windows)]
    for part in target.components() {
        match part {
            Component::Prefix(p) if !matches!(p.kind(), Prefix::Disk(_)) => {
                return Err(error("expected a local snapshot path"));
            }
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                if name.contains(':') {
                    return Err(error("snapshot cannot name an alternate data stream"));
                }
                // Win32 resolves DOS device names even with an extension, e.g. NUL.bin.
                let stem = name
                    .split_once('.')
                    .map_or(name.as_ref(), |(s, _)| s)
                    .trim_end_matches(' ')
                    .to_ascii_uppercase();
                if matches!(
                    stem.as_str(),
                    "NUL" | "CON" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
                ) || stem
                    .strip_prefix("COM")
                    .or_else(|| stem.strip_prefix("LPT"))
                    .is_some_and(|n| {
                        matches!(
                            n,
                            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                        )
                    })
                {
                    return Err(error("snapshot cannot name a DOS device"));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn validate_snapshot_target(target: &Path) -> Result<()> {
    validate_path(target)?;
    match fs::symlink_metadata(target) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(error(e)),
        Ok(_) => Err(error(format!(
            "expected a new snapshot file: {}",
            target.display()
        ))),
    }
}

pub fn restore(machine: &mut Machine, path: &Path) -> Result<()> {
    validate_path(path)?;
    if !fs::symlink_metadata(path).map_err(error)?.is_file() {
        return Err(error("--load-state requires a regular non-symlink file"));
    }
    let file = File::open(path).map_err(error)?;
    machine.restore(&mut BufReader::new(file))?;
    Ok(())
}

pub fn publish(machine: &mut Machine, path: &Path) -> Result<()> {
    validate_snapshot_target(path)?;
    publish_with(path, "q35", |out| machine.save(out).map(drop))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn exit_snapshot_rejects_nonlocal_and_special_names_before_io() {
        for name in [
            r"\\.\pipe\vm",
            r"\\?\C:\snap",
            r"\\server\share\snap",
            r"C:\guest\state:stream",
            r"dir:stream\state",
            "aux",
            "NuL.snap",
            r"com1\state",
            "LPT².bin",
            "state\0x",
            &"é".repeat(2049),
        ] {
            assert!(
                validate_snapshot_target(Path::new(name)).is_err(),
                "{name:?}"
            );
        }
    }
}
