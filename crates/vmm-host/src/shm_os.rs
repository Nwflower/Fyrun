//! Platform-specific shareable memory backing for [`crate::shm`].

#[cfg(all(windows, target_arch = "x86_64"))]
mod imp {
    use std::io;
    use std::ptr;

    use vmm_contracts::{HostRegionKind, VmmError};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_ALL_ACCESS, FILE_MAP_EXECUTE, FILE_MAP_READ, FILE_MAP_WRITE,
        MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS,
        PAGE_READWRITE, UnmapViewOfFile,
    };

    const WIN_VIEW_GRANULARITY: u64 = 65536;

    pub(crate) struct Backing {
        handle: HANDLE,
    }

    impl Backing {
        pub(crate) fn create(len: usize, executable: bool) -> Result<Self, VmmError> {
            let len_u64 = len as u64;
            let hi = (len_u64 >> 32) as u32;
            let lo = len_u64 as u32;
            let prot: PAGE_PROTECTION_FLAGS = if executable {
                PAGE_EXECUTE_READWRITE
            } else {
                PAGE_READWRITE
            };
            // SAFETY: Anonymous pagefile-backed section with valid null security/name pointers.
            let handle = unsafe {
                CreateFileMappingW(INVALID_HANDLE_VALUE, ptr::null(), prot, hi, lo, ptr::null())
            };
            if handle.is_null() {
                return Err(VmmError::MemoryMap(format!(
                    "CreateFileMappingW(len={len}) failed: {}",
                    io::Error::last_os_error()
                )));
            }
            Ok(Self { handle })
        }

        pub(crate) fn import(resource: crate::ipc::Resource) -> Self {
            use std::os::windows::io::IntoRawHandle;
            Self {
                handle: resource.into_raw_handle(),
            }
        }

        pub(crate) fn export(
            &self,
            child: &crate::ContainedProcess,
            stream: &mut crate::IpcStream,
            writable: bool,
        ) -> io::Result<()> {
            use std::os::windows::io::BorrowedHandle;
            let access = FILE_MAP_READ | if writable { FILE_MAP_WRITE } else { 0 };
            // SAFETY: The section is owned by self throughout duplication.
            stream.export(
                child,
                unsafe { BorrowedHandle::borrow_raw(self.handle) },
                access,
            )
        }

        fn map_view(
            &self,
            offset: u64,
            len: usize,
            access: u32,
        ) -> Result<(*mut u8, *mut u8, usize), VmmError> {
            let aligned_offset = offset & !(WIN_VIEW_GRANULARITY - 1);
            let delta = (offset - aligned_offset) as usize;
            let map_len = delta
                .checked_add(len)
                .ok_or_else(|| VmmError::MemoryMap("view mapping length overflow".into()))?;
            let off_hi = (aligned_offset >> 32) as u32;
            let off_lo = aligned_offset as u32;
            // SAFETY: `self.handle` is a live section handle; `aligned_offset` is 64 KiB aligned
            // and `aligned_offset + map_len` stays within the validated section bounds.
            let view = unsafe { MapViewOfFile(self.handle, access, off_hi, off_lo, map_len) };
            if view.Value.is_null() {
                return Err(VmmError::MemoryMap(format!(
                    "MapViewOfFile(offset={offset:#x}, len={len}) failed: {}",
                    io::Error::last_os_error()
                )));
            }
            let base = view.Value.cast::<u8>();
            // SAFETY: `delta < map_len` so `base.add(delta)` lies inside the mapped view.
            let ptr = unsafe { base.add(delta) };
            Ok((base, ptr, map_len))
        }

        pub(crate) fn map_rw_primary(
            &self,
            len: usize,
        ) -> Result<(*mut u8, *mut u8, usize), VmmError> {
            self.map_view(0, len, FILE_MAP_ALL_ACCESS)
        }

        pub(crate) fn map_rw_view(
            &self,
            offset: u64,
            len: usize,
        ) -> Result<(*mut u8, *mut u8, usize), VmmError> {
            self.map_view(offset, len, FILE_MAP_READ | FILE_MAP_WRITE)
        }

        pub(crate) fn map_rx_view(
            &self,
            len: usize,
        ) -> Result<(*mut u8, *mut u8, usize), VmmError> {
            self.map_view(0, len, FILE_MAP_READ | FILE_MAP_EXECUTE)
        }

        pub(crate) fn region_kind(&self) -> HostRegionKind {
            HostRegionKind::WindowsSection {
                raw_handle: self.handle as usize,
            }
        }
    }

    impl Drop for Backing {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` is uniquely owned by `Backing` and closed once on drop.
                if unsafe { CloseHandle(self.handle) } == 0 {
                    eprintln!("close section: {}", io::Error::last_os_error());
                }
                self.handle = ptr::null_mut();
            }
        }
    }

    pub(crate) fn unmap_view(base: *mut u8, _map_len: usize) {
        if !base.is_null() {
            // SAFETY: `base` was returned directly by `MapViewOfFile` and is unmapped once.
            if unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: base.cast() }) } == 0 {
                eprintln!("unmap section: {}", io::Error::last_os_error());
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::ffi::{c_char, c_int, c_long, c_uint, c_void};
    use std::io;
    use std::ptr;

    use vmm_contracts::{HostRegionKind, VmmError};

    const MFD_CLOEXEC: c_uint = 0x0001;
    #[cfg(target_arch = "x86_64")]
    const MFD_ALLOW_SEALING: c_uint = 2;
    const PROT_READ: c_int = 1;
    const PROT_WRITE: c_int = 2;
    const PROT_EXEC: c_int = 4;
    const MAP_SHARED: c_int = 0x01;
    const MAP_FAILED: *mut c_void = !0usize as *mut c_void;

    #[cfg(target_arch = "x86_64")]
    const SYS_MEMFD_CREATE: c_long = 319;

    unsafe extern "C" {
        #[cfg(target_arch = "x86_64")]
        fn syscall(number: c_long, ...) -> c_long;
        #[cfg(not(target_arch = "x86_64"))]
        fn memfd_create(name: *const c_char, flags: c_uint) -> c_int;
        fn ftruncate(fd: c_int, length: i64) -> c_int;
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, length: usize) -> c_int;
        fn close(fd: c_int) -> c_int;
    }

    fn create_memfd(name: *const c_char) -> c_int {
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: `SYS_MEMFD_CREATE` takes a NUL-terminated C string and `MFD_CLOEXEC` flags.
            unsafe { syscall(SYS_MEMFD_CREATE, name, MFD_CLOEXEC | MFD_ALLOW_SEALING) as c_int }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            // SAFETY: `name` is a valid NUL-terminated static C string.
            unsafe { memfd_create(name, MFD_CLOEXEC) }
        }
    }

    pub(crate) struct Backing {
        fd: i32,
    }

    impl Backing {
        pub(crate) fn create(len: usize, executable: bool) -> Result<Self, VmmError> {
            let name = if executable {
                c"fyrun-jit".as_ptr()
            } else {
                c"fyrun-shm".as_ptr()
            };
            let fd = create_memfd(name);
            if fd < 0 {
                return Err(VmmError::MemoryMap(format!(
                    "memfd_create failed: {}",
                    io::Error::last_os_error()
                )));
            }
            let backing = Self { fd };
            let len_i64 = i64::try_from(len)
                .map_err(|_| VmmError::InvalidConfig("region length exceeds i64::MAX".into()))?;
            // SAFETY: `backing.fd` is a valid newly opened memfd descriptor.
            if unsafe { ftruncate(backing.fd, len_i64) } != 0 {
                return Err(VmmError::MemoryMap(format!(
                    "ftruncate(len={len}) failed: {}",
                    io::Error::last_os_error()
                )));
            }
            Ok(backing)
        }

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn import(resource: crate::ipc::Resource) -> Self {
            use std::os::fd::IntoRawFd;
            Self {
                fd: resource.into_raw_fd(),
            }
        }

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn export(
            &self,
            child: &crate::ContainedProcess,
            stream: &mut crate::IpcStream,
            writable: bool,
        ) -> io::Result<()> {
            use std::os::fd::{AsFd, BorrowedFd};
            unsafe extern "C" {
                fn fcntl(fd: i32, cmd: i32, ...) -> i32;
            }
            const F_ADD_SEALS: i32 = 1033;
            const F_SEAL_SHRINK: i32 = 2;
            const F_SEAL_GROW: i32 = 4;
            // SAFETY: Scalar seal mask for the live memfd. Prevent SIGBUS via truncation.
            if unsafe { fcntl(self.fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if writable {
                // SAFETY: Backing keeps its descriptor open until sendmsg returns.
                stream.send_fd(child, unsafe { BorrowedFd::borrow_raw(self.fd) })
            } else {
                let file = std::fs::File::open(format!("/proc/self/fd/{}", self.fd))?;
                stream.send_fd(child, file.as_fd())
            }
        }

        fn map_prot(
            &self,
            offset: u64,
            len: usize,
            prot: c_int,
        ) -> Result<(*mut u8, *mut u8, usize), VmmError> {
            let off_i64 = i64::try_from(offset)
                .map_err(|_| VmmError::InvalidConfig("view offset exceeds i64::MAX".into()))?;
            // SAFETY: `self.fd` is a live memfd sized to at least `offset + len`; `offset` is page-aligned.
            let addr = unsafe { mmap(ptr::null_mut(), len, prot, MAP_SHARED, self.fd, off_i64) };
            if addr == MAP_FAILED || addr.is_null() {
                return Err(VmmError::MemoryMap(format!(
                    "mmap(offset={offset:#x}, len={len}, prot={prot}) failed: {}",
                    io::Error::last_os_error()
                )));
            }
            let ptr = addr.cast::<u8>();
            Ok((ptr, ptr, len))
        }

        pub(crate) fn map_rw_primary(
            &self,
            len: usize,
        ) -> Result<(*mut u8, *mut u8, usize), VmmError> {
            self.map_prot(0, len, PROT_READ | PROT_WRITE)
        }

        pub(crate) fn map_rw_view(
            &self,
            offset: u64,
            len: usize,
        ) -> Result<(*mut u8, *mut u8, usize), VmmError> {
            self.map_prot(offset, len, PROT_READ | PROT_WRITE)
        }

        pub(crate) fn map_rx_view(
            &self,
            len: usize,
        ) -> Result<(*mut u8, *mut u8, usize), VmmError> {
            self.map_prot(0, len, PROT_READ | PROT_EXEC)
        }

        pub(crate) fn region_kind(&self) -> HostRegionKind {
            HostRegionKind::LinuxMemfd { raw_fd: self.fd }
        }
    }

    impl Drop for Backing {
        fn drop(&mut self) {
            if self.fd >= 0 {
                // SAFETY: `self.fd` is uniquely owned by `Backing` and closed once on drop.
                if unsafe { close(self.fd) } < 0 {
                    eprintln!("close memfd: {}", io::Error::last_os_error());
                }
                self.fd = -1;
            }
        }
    }

    pub(crate) fn unmap_view(base: *mut u8, map_len: usize) {
        if !base.is_null() && map_len > 0 {
            // SAFETY: `(base, map_len)` was returned by `mmap` and is unmapped once.
            if unsafe { munmap(base.cast(), map_len) } < 0 {
                eprintln!("unmap memfd: {}", io::Error::last_os_error());
            }
        }
    }
}

#[cfg(not(any(all(windows, target_arch = "x86_64"), target_os = "linux")))]
mod imp {
    use vmm_contracts::{HostRegionKind, VmmError};

    pub(crate) struct Backing;

    impl Backing {
        pub(crate) fn create(_len: usize, _executable: bool) -> Result<Self, VmmError> {
            Err(VmmError::Unsupported(
                "SharedRegion requires Windows x86_64 or Linux",
            ))
        }

        pub(crate) fn map_rw_primary(
            &self,
            _len: usize,
        ) -> Result<(*mut u8, *mut u8, usize), VmmError> {
            Err(VmmError::Unsupported(
                "SharedRegion requires Windows x86_64 or Linux",
            ))
        }

        pub(crate) fn map_rw_view(
            &self,
            _offset: u64,
            _len: usize,
        ) -> Result<(*mut u8, *mut u8, usize), VmmError> {
            Err(VmmError::Unsupported(
                "SharedRegion requires Windows x86_64 or Linux",
            ))
        }

        pub(crate) fn map_rx_view(
            &self,
            _len: usize,
        ) -> Result<(*mut u8, *mut u8, usize), VmmError> {
            Err(VmmError::Unsupported(
                "DualMappedCodeRegion requires Windows x86_64 or Linux",
            ))
        }

        pub(crate) fn region_kind(&self) -> HostRegionKind {
            HostRegionKind::Anonymous
        }
    }

    pub(crate) fn unmap_view(_base: *mut u8, _map_len: usize) {}
}

pub(crate) use imp::{Backing, unmap_view};
