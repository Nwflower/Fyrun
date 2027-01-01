//! Optional host persistence for the writable OVMF mapping. The CODE region
//! ends at 4 GiB. Only the lower VARS region may be copied back to disk.
use crate::{Machine, Result, device, invalid, topology::FOUR_G};
use fyrun_host::fs_ops::{atomic_publish, file_identity};
use fyrun_types::{AddressRangeKind, Gpa, GuestMemory};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) struct VarsStore {
    path: PathBuf,
    base: Gpa,
    original: Vec<u8>,
}

impl Machine {
    /// Opt in before restore/resume. In-memory firmware users and synthesized
    /// VARS never acquire a backing file. Read-only images remain guest-writable.
    pub fn bind_firmware_vars(&mut self, code: &Path, path: &Path) -> Result<()> {
        self.idle()?;
        let path = path.canonicalize().map_err(device)?;
        if !writable(&path).map_err(device)? {
            return Ok(());
        }
        if file_identity(code)? == file_identity(&path)? {
            return Err(invalid("OVMF CODE and VARS require distinct files"));
        }
        let range = self
            .topology
            .plan
            .ranges
            .iter()
            .find(|r| r.kind == AddressRangeKind::Firmware && r.start + r.size < FOUR_G)
            .ok_or_else(|| invalid("missing OVMF VARS mapping"))?;
        let base = Gpa(range.start);
        let mut original = vec![0; range.size as usize];
        self.memory().read_gpa(base, &mut original)?;
        if fs::read(&path).map_err(device)? != original {
            return Err(invalid("OVMF VARS differs from initial guest mapping"));
        }
        self.vars = Some(VarsStore {
            path,
            base,
            original,
        });
        Ok(())
    }
}

fn writable(path: &Path) -> io::Result<bool> {
    if path.metadata()?.permissions().readonly() {
        return Ok(false);
    }
    match File::options().write(true).open(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(false),
        Err(e) => Err(e),
    }
}

impl VarsStore {
    pub(crate) fn flush(self, memory: &dyn GuestMemory) -> Result<()> {
        let mut bytes = vec![0; self.original.len()];
        memory.read_gpa(self.base, &mut bytes)?;
        if bytes != self.original {
            self.replace(&bytes)
                .map_err(|e| device(format!("save OVMF VARS {}: {e}", self.path.display())))?;
        }
        Ok(())
    }

    fn replace(&self, data: &[u8]) -> io::Result<()> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        if !writable(&self.path)? {
            return Ok(());
        }
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let (temp, mut file) = loop {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let temp = self
                .path
                .with_file_name(format!(".fyrun-vars-{}-{seq}.tmp", std::process::id()));
            match options.open(&temp) {
                Ok(file) => break (temp, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let result = (|| {
            file.write_all(data)?;
            file.set_permissions(self.path.metadata()?.permissions())?;
            file.sync_all()?;
            drop(file);
            if fs::read(&self.path)? != self.original {
                return Err(io::Error::other("VARS changed on disk during execution"));
            }
            atomic_publish(&temp, &self.path, true)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}
