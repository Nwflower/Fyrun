//! Private spill files shared by VMState staging and rollback journals.
use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

/// Only the original handle is ever read, including during rollback.
/// The runtime temporary directory need not be on the build machine.
pub fn restore_scratch() -> io::Result<File> {
    let root = std::env::temp_dir();
    open_in(&root).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("restore scratch in {}: {e}", root.display()),
        )
    })
}

fn open_in(root: &Path) -> io::Result<File> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        options
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    for _ in 0..64 {
        let path = root.join(format!(
            "fyrun-restore-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match options.open(&path) {
            Ok(file) => {
                #[cfg(not(windows))]
                std::fs::remove_file(path)?;
                return Ok(file);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, Write};
    #[test]
    fn journals_are_independent_and_removed_on_close() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("fyrun-journal-test-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let mut first = open_in(&root)?;
        let second = open_in(&root)?;
        first.write_all(&[42; 8193])?;
        assert_eq!(second.metadata()?.len(), 0);
        first.rewind()?;
        let mut data = Vec::new();
        first.read_to_end(&mut data)?;
        assert_eq!(data, vec![42; 8193]);
        drop((first, second));
        std::fs::remove_dir(&root)?;
        assert!(open_in(&root).is_err());
        Ok(())
    }
}
