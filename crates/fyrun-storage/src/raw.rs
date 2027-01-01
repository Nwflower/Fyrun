mod binding;
mod device;
mod lock;
mod ranges;
pub(crate) use binding::{ensure_mtime_bumped, layer_binding};
pub(crate) use device::device_path;
pub use lock::ImageLock;
pub(crate) use lock::is_image_in_use;
use std::{fs::File, io, path::Path};

#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::{os::windows::fs::FileExt, sync::Mutex};

use super::{BlockBackend, BlockCaps, DiskFormat, VmmError, check_range, image_caps, read_only};

pub(crate) fn io_error(e: io::Error) -> VmmError {
    VmmError::Storage(e.to_string())
}

pub(crate) fn open_image(path: &Path, writable: bool) -> Result<(File, u64), VmmError> {
    let file = open_file(path, writable)?;
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_file() {
        return Err(VmmError::Storage("expected regular disk image".into()));
    }
    Ok((file, meta.len()))
}

fn open_file(path: &Path, writable: bool) -> Result<File, VmmError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if std::fs::metadata(path).is_ok_and(|m| m.file_type().is_fifo()) {
            return Err(VmmError::Storage("FIFO is not a disk image".into()));
        }
    }
    File::options()
        .read(true)
        .write(writable)
        .open(path)
        .map_err(|e| VmmError::Storage(format!("open {}: {e}", path.display())))
}

pub(crate) fn read_exact_at(
    file: &File,
    mut offset: u64,
    mut dst: &mut [u8],
) -> Result<(), VmmError> {
    while !dst.is_empty() {
        #[cfg(windows)]
        let result = file.seek_read(dst, offset);
        #[cfg(unix)]
        let result = file.read_at(dst, offset);
        match result {
            Ok(0) => return Err(VmmError::Storage(format!("unexpected EOF at {offset}"))),
            Ok(n) => {
                offset += n as u64;
                dst = &mut dst[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(VmmError::Storage(format!("read at {offset}: {e}"))),
        }
    }
    Ok(())
}

pub(crate) fn write_all_at(file: &File, mut offset: u64, mut src: &[u8]) -> Result<(), VmmError> {
    while !src.is_empty() {
        #[cfg(windows)]
        let result = file.seek_write(src, offset);
        #[cfg(unix)]
        let result = file.write_at(src, offset);
        match result {
            Ok(0) => return Err(VmmError::Storage(format!("short write at {offset}"))),
            Ok(n) => {
                offset += n as u64;
                src = &src[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(VmmError::Storage(format!("write at {offset}: {e}"))),
        }
    }
    Ok(())
}

/// On Windows each concurrent operation leases a distinct kernel file object.
/// ReOpenFile retains file identity even if the original path is replaced.
#[derive(Debug)]
pub(crate) struct ImageFile {
    pub file: File,
    device: bool,
    #[cfg(windows)]
    writable: bool,
    #[cfg(windows)]
    idle: Mutex<Vec<File>>,
}

impl ImageFile {
    pub fn new(file: File, _writable: bool) -> Self {
        Self {
            file,
            device: false,
            #[cfg(windows)]
            writable: _writable,
            #[cfg(windows)]
            idle: Mutex::new(Vec::new()),
        }
    }

    #[cfg(windows)]
    fn with_handle<T>(&self, op: impl FnOnce(&File) -> Result<T, VmmError>) -> Result<T, VmmError> {
        let pool = || self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if self.device {
            // ReOpenFile need not work for physical drives. Serialize access
            // to the synchronous handle's shared file position.
            let _guard = pool();
            return op(&self.file);
        }
        let available = pool().pop();
        let handle = match available {
            Some(file) => file,
            None => win::reopen(&self.file, self.writable, 0)?,
        };
        let result = op(&handle);
        let mut idle = pool();
        if idle.len() < 64 {
            idle.push(handle);
        }
        result
    }

    #[cfg(unix)]
    fn with_handle<T>(&self, op: impl FnOnce(&File) -> Result<T, VmmError>) -> Result<T, VmmError> {
        op(&self.file)
    }

    pub fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), VmmError> {
        self.with_handle(|f| read_exact_at(f, offset, buf))
    }
    pub fn write(&self, offset: u64, buf: &[u8]) -> Result<(), VmmError> {
        self.with_handle(|f| write_all_at(f, offset, buf))
    }
}

#[derive(Debug)]
pub struct RawImageBackend {
    image: ImageFile,
    caps: BlockCaps,
    _lock: Option<ImageLock>,
}

impl RawImageBackend {
    pub fn open_read_only(path: impl AsRef<Path>, sector_size: u32) -> Result<Self, VmmError> {
        Self::open(path.as_ref(), sector_size, false)
    }

    pub fn open_read_write(path: impl AsRef<Path>, sector_size: u32) -> Result<Self, VmmError> {
        Self::open(path.as_ref(), sector_size, true)
    }

    fn open(path: &Path, sector: u32, writable: bool) -> Result<Self, VmmError> {
        let file = open_file(path, writable)?;
        #[cfg(windows)]
        if device_path(path) {
            let size = device::length(&file)?;
            let mut image = ImageFile::new(file, writable);
            image.device = true;
            return Ok(Self {
                image,
                caps: Self::geometry(size, sector, writable)?,
                _lock: None,
            });
        }
        Self::from_file_at(file, path, sector, writable)
    }

    /// Takes ownership of a regular file or disk opened for positioned reads and, if
    /// writable, writes. Windows clients must supply a synchronous handle.
    pub fn from_file(file: File, sector: u32, writable: bool) -> Result<Self, VmmError> {
        Self::from_file_at(file, Path::new("<fd>"), sector, writable)
    }

    fn from_file_at(
        file: File,
        path: &Path,
        sector: u32,
        writable: bool,
    ) -> Result<Self, VmmError> {
        let (size, device) = device::geometry(&file)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            unsafe extern "C" {
                fn fcntl(fd: i32, cmd: i32, ...) -> i32;
            }
            // SAFETY: F_GETFL uses only the live fd and command, no varargs.
            let flags = unsafe { fcntl(file.as_raw_fd(), 3) };
            if flags < 0 {
                return Err(io_error(io::Error::last_os_error()));
            }
            if flags & 3 == 1 || (writable && (flags & 3 != 2 || flags & 0o2000 != 0)) {
                return Err(VmmError::Storage(
                    "incompatible RAW descriptor access or append mode".into(),
                ));
            }
        }
        let lock = (!device)
            .then(|| ImageLock::acquire_for_file(&file, path, writable))
            .transpose()?;
        let mut image = ImageFile::new(file, writable);
        image.device = device;
        Ok(Self {
            caps: Self::geometry(size, sector, writable)?,
            image,
            _lock: lock,
        })
    }

    #[cfg(windows)]
    pub(crate) fn async_file(&self) -> Result<File, VmmError> {
        const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
        win::reopen(&self.image.file, !self.caps.read_only, FILE_FLAG_OVERLAPPED)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn async_file(&self) -> Result<File, VmmError> {
        self.image.file.try_clone().map_err(io_error)
    }

    fn geometry(size: u64, sector: u32, writable: bool) -> Result<BlockCaps, VmmError> {
        if !matches!(sector, 512 | 4096) || size > i64::MAX as u64 {
            return Err(VmmError::Storage("unsupported RAW geometry".into()));
        }
        image_caps(DiskFormat::RawSparse, size, sector, writable)
    }

    /// Grow without truncating existing guest data.
    pub fn resize(&mut self, new_size: u64) -> Result<(), VmmError> {
        if self.caps.read_only {
            return Err(read_only());
        }
        if self.image.device {
            return Err(VmmError::Unsupported("cannot resize a block device"));
        }
        if new_size < self.caps.capacity_bytes {
            return Err(VmmError::Unsupported("RAW shrink unsupported"));
        }
        if new_size > crate::qcow2::header::MAX_VIRTUAL_SIZE {
            return Err(VmmError::Unsupported("RAW resize exceeds 64 TiB"));
        }
        let caps = Self::geometry(new_size, self.caps.sector_size, true)?;
        self.image.file.set_len(new_size).map_err(io_error)?;
        self.caps = caps;
        self.image.file.sync_all().map_err(io_error)
    }

    /// Creates a new file. Existing images are never truncated.
    pub fn create_sparse(
        path: impl AsRef<Path>,
        size: u64,
        sector_size: u32,
    ) -> Result<Self, VmmError> {
        let path = path.as_ref();
        let caps = Self::geometry(size, sector_size, true)?;
        let file = File::create_new(path).map_err(io_error)?;
        let lock = ImageLock::acquire_for_file(&file, path, true)?;
        #[cfg(windows)]
        win::mark_sparse(&file)?;
        file.set_len(size).map_err(io_error)?;
        Ok(Self {
            image: ImageFile::new(file, true),
            caps,
            _lock: Some(lock),
        })
    }
}

impl BlockBackend for RawImageBackend {
    fn caps(&self) -> BlockCaps {
        self.caps
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), VmmError> {
        check_range(self.caps, offset, buf.len() as u64)?;
        self.image.read(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<(), VmmError> {
        if self.caps.read_only {
            return Err(read_only());
        }
        check_range(self.caps, offset, buf.len() as u64)?;
        self.image.write(offset, buf)
    }

    fn flush(&self) -> Result<(), VmmError> {
        if !self.caps.read_only {
            self.image.file.sync_data().map_err(io_error)?;
        }
        Ok(())
    }

    fn discard(&self, offset: u64, len: u64) -> Result<(), VmmError> {
        if self.caps.read_only {
            return Err(read_only());
        }
        check_range(self.caps, offset, len)?;
        if len == 0 {
            return Ok(());
        }
        self.image.with_handle(|file| {
            #[cfg(windows)]
            if win::zero(file, offset, len)? {
                return Ok(());
            }
            #[cfg(target_os = "linux")]
            if punch(file, offset, len)? {
                return Ok(());
            }
            let zeros = [0; 65536];
            let mut done = 0;
            while done < len {
                let n = (len - done).min(zeros.len() as u64);
                write_all_at(file, offset + done, &zeros[..n as usize])?;
                done += n;
            }
            Ok(())
        })
    }

    fn snapshot_binding(&self) -> Result<Option<Vec<fyrun_types::DiskLayerBinding>>, VmmError> {
        if self.image.device {
            return Ok(None);
        }
        layer_binding(&self.image.file, self.caps.format).map(|l| Some(vec![l]))
    }

    fn bump_modified_before_run(&self) -> Result<(), VmmError> {
        if self.caps.read_only || self.image.device {
            return Ok(());
        }
        ensure_mtime_bumped(&self.image.file)
    }
}

#[cfg(unix)]
pub(crate) fn allocated_sectors(file: &File) -> Result<u64, VmmError> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata().map_err(io_error)?.blocks())
}

#[cfg(windows)]
pub(crate) use win::allocated_sectors;

#[cfg(target_os = "linux")]
fn punch(file: &File, offset: u64, len: u64) -> Result<bool, VmmError> {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn fallocate(fd: i32, mode: i32, offset: i64, len: i64) -> i32;
    }
    loop {
        // SAFETY: the live fd and checked signed range are valid for PUNCH_HOLE | KEEP_SIZE.
        if unsafe { fallocate(file.as_raw_fd(), 3, offset as i64, len as i64) } == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(4) => continue,
            Some(22 | 38 | 95) => return Ok(false),
            _ => return Err(io_error(e)),
        }
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, RawHandle},
        ptr,
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: RawHandle,
            class: i32,
            info: *mut StandardInfo,
            size: u32,
        ) -> i32;
        fn ReOpenFile(file: RawHandle, access: u32, share: u32, flags: u32) -> RawHandle;
        pub(super) fn DeviceIoControl(
            file: RawHandle,
            code: u32,
            input: *const u8,
            input_len: u32,
            out: *mut u8,
            out_len: u32,
            returned: *mut u32,
            overlapped: *mut u8,
        ) -> i32;
    }

    #[repr(C)]
    #[derive(Default)]
    struct StandardInfo {
        allocation_size: i64,
        end_of_file: i64,
        links: u32,
        delete_pending: u8,
        directory: u8,
    }

    pub(crate) fn allocated_sectors(file: &File) -> Result<u64, VmmError> {
        let mut info = StandardInfo::default();
        // SAFETY: FileStandardInfo (1) writes exactly one aligned FILE_STANDARD_INFO.
        if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                1,
                &mut info,
                size_of::<StandardInfo>() as u32,
            )
        } == 0
        {
            return Err(io_error(io::Error::last_os_error()));
        }
        let bytes = u64::try_from(info.allocation_size)
            .map_err(|_| VmmError::Storage("invalid filesystem allocation size".into()))?;
        Ok(bytes.div_ceil(512))
    }

    pub fn reopen(file: &File, writable: bool, flags: u32) -> Result<File, VmmError> {
        let access = if writable { 0xc0000000 } else { 0x80000000 };
        // SAFETY: borrowed handle stays valid through the call; share read/write/delete.
        let h = unsafe { ReOpenFile(file.as_raw_handle(), access, 7, flags) };
        if h as isize == -1 {
            return Err(io_error(io::Error::last_os_error()));
        }
        // SAFETY: ReOpenFile returned a new owned handle, transferred exactly once.
        Ok(unsafe { File::from_raw_handle(h) })
    }

    fn control(file: &File, code: u32, range: Option<[i64; 2]>) -> Result<bool, VmmError> {
        let mut returned = 0;
        let (input, len) = match &range {
            Some(data) => (data.as_ptr().cast(), 16),
            None => (ptr::null(), 0),
        };
        // SAFETY: synchronous file, live input (two LARGE_INTEGERs or none), no output buffer.
        if unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                code,
                input,
                len,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        } != 0
        {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(1 | 50 | 87) => Ok(false),
            _ => Err(io_error(e)),
        }
    }

    pub fn mark_sparse(file: &File) -> Result<(), VmmError> {
        control(file, 0x900c4, None).map(|_| ())
    }

    pub fn zero(file: &File, offset: u64, len: u64) -> Result<bool, VmmError> {
        control(file, 0x980c8, Some([offset as i64, (offset + len) as i64]))
    }
}

#[cfg(test)]
#[cfg(windows)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom};

    #[test]
    fn concurrent_windows_leases_have_independent_kernel_file_positions() {
        let file = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/src/raw.rs")).unwrap();
        let image = ImageFile::new(file, false);
        image
            .with_handle(|mut first| {
                first.seek(SeekFrom::Start(27)).unwrap();
                image.with_handle(|mut second| {
                    second.seek(SeekFrom::Start(103)).unwrap();
                    assert_eq!(first.stream_position().unwrap(), 27);
                    assert_eq!(second.stream_position().unwrap(), 103);
                    Ok(())
                })
            })
            .unwrap();
    }
}
