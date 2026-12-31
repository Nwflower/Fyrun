//! Publish snapshots and screenshots through a same-directory staging file.
//! A hard link commits the completed output only if the destination is still free.
use fyrun_types::VmmError;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicUsize, Ordering};

type Result<T> = std::result::Result<T, VmmError>;

fn err(msg: impl ToString) -> VmmError {
    VmmError::Device(msg.to_string())
}

fn io_err(ctx: &str) -> impl Fn(io::Error) -> VmmError + '_ {
    move |e| err(format!("{ctx}: {e}"))
}

pub fn combine<T>(res: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (res, cleanup) {
        (Err(e), Err(other)) => Err(err(format!("{e}, cleanup: {other}"))),
        (Ok(_), Err(e)) => Err(e),
        (r, Ok(())) => r,
    }
}

fn is_dos_device(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim_end();
    let up = base.to_ascii_uppercase();
    matches!(
        up.as_str(),
        "NUL" | "CON" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
    ) || up
        .strip_prefix("COM")
        .or_else(|| up.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

pub fn validate_new_target(label: &str, target: &Path) -> Result<()> {
    let raw = target.as_os_str().as_encoded_bytes();
    if raw.len() > 4096 || raw.contains(&0) || target.file_name().is_none() {
        return Err(err(format!("invalid {label} filename")));
    }
    for part in target.components() {
        match part {
            Component::ParentDir => return Err(err(format!("{label} forbids '..' traversal"))),
            Component::Prefix(p) if !matches!(p.kind(), Prefix::Disk(_)) => {
                return Err(err(format!("expected local {label} path")));
            }
            Component::Normal(name) => {
                let s = name.to_string_lossy();
                if s.contains(':') || is_dos_device(&s) {
                    return Err(err(format!("disallowed {label} path component")));
                }
            }
            _ => {}
        }
    }
    if target.try_exists().map_err(err)? {
        return Err(err(format!(
            "expected new {label} file: {}",
            target.display()
        )));
    }
    Ok(())
}

fn stage_file(target: &Path, tag: &str) -> Result<(PathBuf, File)> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    for _ in 0..64 {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp =
            target.with_file_name(format!(".fyrun-{tag}-{}-{seq}.partial", std::process::id()));
        match File::create_new(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(err(e)),
        }
    }
    Err(err(format!("no free {tag} staging name")))
}

pub fn publish_with<F: FnOnce(&mut BufWriter<File>) -> Result<()>>(
    target: &Path,
    tag: &str,
    f: F,
) -> Result<()> {
    let (temp, file) = stage_file(target, tag)?;
    let saved = (|| {
        let mut out = BufWriter::new(file);
        f(&mut out)?;
        out.flush().map_err(err)?;
        out.get_ref().sync_all().map_err(err)?;
        drop(out);
        fs::hard_link(&temp, target).map_err(io_err("publish"))
    })();
    combine(saved, fs::remove_file(&temp).map_err(err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_write_and_publication_race_leave_existing_snapshot_intact() {
        let root = std::env::temp_dir().join(format!("fyrun-output-{}", std::process::id()));
        fs::create_dir(&root).expect("create test directory");
        let target = root.join("guest.bin");
        validate_new_target("snapshot", &target).expect("free");
        let failed = publish_with(&target, "snapshot", |out| {
            out.write_all(b"partial").map_err(err)?;
            Err(err("injected write failure"))
        });
        assert!(failed.is_err());
        assert_eq!(fs::read_dir(&root).expect("directory").count(), 0);
        let race = publish_with(&target, "snapshot", |out| {
            out.write_all(b"new").map_err(err)?;
            fs::write(&target, b"existing").map_err(err)
        });
        assert!(race.is_err());
        assert_eq!(fs::read(&target).expect("preserved"), b"existing");
        assert!(validate_new_target("snapshot", &target).is_err());
        assert_eq!(fs::read_dir(&root).expect("directory").count(), 1);
        fs::remove_file(target).expect("remove file");
        fs::remove_dir(root).expect("remove directory");
    }
}
