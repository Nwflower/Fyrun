//! Native modules for trusted host plugins. Symbols borrow the module logically.
use std::ffi::{CStr, CString, c_void};
use std::path::Path;
use std::ptr::NonNull;
use vmm_contracts::VmmError;

pub struct HostLibrary(NonNull<c_void>);

// SAFETY: A loader reference is process-wide and can be released on any thread.
unsafe impl Send for HostLibrary {}
// SAFETY: Lookup preserves the reference. Both native loaders support concurrent
// lookup and Linux error handling is additionally serialized. Calling symbols is unsafe.
unsafe impl Sync for HostLibrary {}

impl HostLibrary {
    /// Loads trusted native code, including any module initializers.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, VmmError> {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Err(VmmError::InvalidConfig("empty library path".into()));
        }
        os::open(path).map(Self)
    }

    /// The returned pointer is only valid while this library remains loaded.
    pub fn symbol_ptr(&self, name: &str) -> Result<NonNull<c_void>, VmmError> {
        let name =
            CString::new(name).map_err(|_| VmmError::InvalidConfig("NUL in symbol name".into()))?;
        os::lookup(self, &name)
    }

    /// Resolves an exported pointer or function.
    ///
    /// # Safety
    /// T must be a pointer type matching the actual export, including its ABI,
    /// signature, and validity requirements. Keep the library alive for every
    /// use of the result or a copy, including callbacks and derived references.
    pub unsafe fn symbol<T: Copy>(&self, name: &str) -> Result<T, VmmError> {
        if size_of::<T>() != size_of::<*const c_void>() {
            return Err(VmmError::InvalidConfig(
                "symbol must be pointer-sized".into(),
            ));
        }
        let address = self.symbol_ptr(name)?.as_ptr();
        // SAFETY: Sizes match and the caller guarantees matching pointer representation and ABI.
        Ok(unsafe { std::mem::transmute_copy(&address) })
    }
}

impl Drop for HostLibrary {
    fn drop(&mut self) {
        if let Err(error) = os::close(self) {
            eprintln!("library unload failed: {error}");
        }
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::io;
    use std::path::Component;
    use std::ptr;
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };

    pub(super) fn open(path: &Path) -> Result<NonNull<c_void>, VmmError> {
        let flags = if path.is_absolute() {
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS
        } else if matches!(path.components().next(), Some(Component::Normal(name)) if name == path.as_os_str())
        {
            LOAD_LIBRARY_SEARCH_SYSTEM32
        } else {
            return Err(VmmError::InvalidConfig(
                "expected absolute DLL path or bare filename".into(),
            ));
        };
        let wide = crate::win32::wide(path.as_os_str())
            .map_err(|e| VmmError::InvalidConfig(e.to_string()))?;
        // SAFETY: The terminated UTF-16 buffer lives through loading. Drop owns the new reference.
        NonNull::new(unsafe { LoadLibraryExW(wide.as_ptr(), ptr::null_mut(), flags) }).ok_or_else(
            || {
                VmmError::Device(format!(
                    "LoadLibraryExW({path:?}): {}",
                    io::Error::last_os_error()
                ))
            },
        )
    }

    pub(super) fn lookup(lib: &HostLibrary, name: &CStr) -> Result<NonNull<c_void>, VmmError> {
        // SAFETY: The borrowed module and NUL-terminated export name outlive the lookup.
        unsafe { GetProcAddress(lib.0.as_ptr(), name.as_ptr().cast()) }
            .and_then(|p| NonNull::new(p as *mut c_void))
            .ok_or_else(|| {
                VmmError::Device(format!(
                    "GetProcAddress({name:?}): {}",
                    io::Error::last_os_error()
                ))
            })
    }

    pub(super) fn close(lib: &mut HostLibrary) -> io::Result<()> {
        // SAFETY: Drop exclusively releases the reference acquired by LoadLibraryExW once.
        if unsafe { FreeLibrary(lib.0.as_ptr()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod os {
    use super::*;
    use std::ffi::{c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::Mutex;

    const RTLD_NOW: c_int = 2;
    const RTLD_LOCAL: c_int = 0;
    static LOADER: Mutex<()> = Mutex::new(());

    #[link(name = "dl")]
    unsafe extern "C" {
        fn dlopen(path: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
        fn dlerror() -> *const c_char;
    }

    fn loader_call<T>(op: &str, call: impl FnOnce() -> Option<T>) -> Result<T, VmmError> {
        let _guard = LOADER.lock().unwrap_or_else(|poison| poison.into_inner());
        // SAFETY: Clear stale diagnostics before the operation while holding LOADER.
        unsafe { dlerror() };
        if let Some(value) = call() {
            return Ok(value);
        }
        // SAFETY: Copy any loader-owned C string before unlocking or calling the loader again.
        let error = unsafe { dlerror() };
        if !error.is_null() {
            // SAFETY: A non-null dlerror result remains terminated and valid in this critical section.
            let detail = unsafe { CStr::from_ptr(error) }.to_string_lossy();
            return Err(VmmError::Device(format!("{op}: {detail}")));
        }
        Err(VmmError::Device(format!(
            "{op}: null address or failed operation"
        )))
    }

    pub(super) fn open(path: &Path) -> Result<NonNull<c_void>, VmmError> {
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| VmmError::InvalidConfig("NUL in library path".into()))?;
        loader_call("dlopen", || {
            // SAFETY: path owns the terminated bytes and the returned reference goes to Drop.
            NonNull::new(unsafe { dlopen(path.as_ptr(), RTLD_NOW | RTLD_LOCAL) })
        })
    }

    pub(super) fn lookup(lib: &HostLibrary, name: &CStr) -> Result<NonNull<c_void>, VmmError> {
        loader_call("dlsym", || {
            // SAFETY: lib holds the loader reference and name remains valid throughout dlsym.
            NonNull::new(unsafe { dlsym(lib.0.as_ptr(), name.as_ptr()) })
        })
    }

    pub(super) fn close(lib: &mut HostLibrary) -> Result<(), VmmError> {
        loader_call("dlclose", || {
            // SAFETY: Only Drop releases this live dlopen reference, exactly once.
            (unsafe { dlclose(lib.0.as_ptr()) } == 0).then_some(())
        })
    }
}
