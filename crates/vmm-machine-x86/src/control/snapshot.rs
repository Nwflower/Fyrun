//! Publish a complete snapshot without replacing a host file or following
//! an existing destination symlink. The endpoint is for trusted local clients.
use crate::{Machine, Result, vmstate::state};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

struct Pending(PathBuf);
impl Drop for Pending {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_file(&self.0) {
            eprintln!("snapshot cleanup {:?}: {e}", self.0)
        }
    }
}
pub(super) struct Bounded {
    file: BufWriter<File>,
    pos: u64,
    max: u64,
}
impl Seek for Bounded {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.pos = self.file.seek(to)?;
        Ok(self.pos)
    }
}
impl Write for Bounded {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if b.len() as u64 > self.max.saturating_sub(self.pos) {
            return Err(io::Error::other("snapshot exceeds byte budget"));
        }
        let written = self.file.write(b)?;
        self.pos += written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub(super) fn save(machine: &mut Machine, path: &str) -> Result<u64> {
    let max = machine.topology.ram.saturating_add(64 << 30);
    publish(path, max, |w| machine.save(w).map(drop))
}

#[cfg(windows)]
fn dos_device(name: &str) -> bool {
    // A directory or an extension does not disambiguate a DOS device.
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
    ) || matches!(
        stem.strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT")),
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    )
}

pub(super) fn publish(
    path: &str,
    max: u64,
    write: impl FnOnce(&mut Bounded) -> Result<()>,
) -> Result<u64> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let target = Path::new(path);
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        for component in target.components() {
            match component {
                Component::Prefix(p) if !matches!(p.kind(), Prefix::Disk(_)) => {
                    return Err(state("expected a local output path"));
                }
                Component::Normal(name) => {
                    let name = name.to_string_lossy();
                    if name.contains(':') {
                        return Err(state("output cannot name an alternate data stream"));
                    }
                    if dos_device(&name) {
                        return Err(state("output cannot name a DOS device"));
                    }
                }
                _ => {}
            }
        }
    }
    if path.len() > 4096
        || path.contains('\0')
        || target.file_name().is_none()
        || target.try_exists().map_err(state)?
    {
        return Err(state("expected a new output file"));
    }
    let temp = target.with_file_name(format!(
        ".q35-{}-{}.partial",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&temp).map_err(state)?;
    let pending = Pending(temp);
    let mut writer = Bounded {
        file: BufWriter::new(file),
        pos: 0,
        max,
    };
    write(&mut writer)?;
    writer.flush().map_err(state)?;
    writer.file.get_ref().sync_all().map_err(state)?;
    let bytes = writer.file.get_ref().metadata().map_err(state)?.len();
    drop(writer);
    fs::hard_link(&pending.0, target).map_err(state)?;
    Ok(bytes)
}

#[cfg(test)]
#[test]
fn failed_write_unlinks_staging_file() -> io::Result<()> {
    let dir = format!("../../.debug/tmp/failed-publish-{}", std::process::id());
    fs::create_dir_all(&dir)?;
    let result = publish(&format!("{dir}/frame.png"), 4, |writer| {
        writer.write_all(b"test").map_err(state)?;
        Err(state("injected write failure"))
    });
    assert_eq!(result, Err(state("injected write failure")));
    fs::remove_dir(dir) // Requires an empty directory.
}
