//! Native graphics callbacks. The registry lock never spans a host or native call.
use crate::{Result, abi::*, device};
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::NonNull,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use vmm_contracts::{Gpa, ReimsGpuBarLayout as Bar, ReimsGpuConfig, SharedPoolSlice};
use vmm_reims_gpu::{DoorbellSite, ReimsGpuHost, ScanoutBar, ScanoutSpan};

pub fn guarded<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(payload) => {
            // Even a user-supplied panic payload's destructor can panic.
            std::mem::forget(payload);
            fallback
        }
    }
}

// ctx is an opaque, never reused cookie. The header permits late callbacks even
// after release. They find no entry, and never dereference an expired pointer.
static LIVE: RwLock<BTreeMap<usize, Arc<Context>>> = RwLock::new(BTreeMap::new());

struct Context {
    host: Arc<dyn ReimsGpuHost>,
    arm64: bool,
    failed: AtomicBool,
    #[cfg(windows)]
    routes: std::sync::Mutex<BTreeMap<u64, (DoorbellSite, u32, OwnedHandle)>>,
    #[cfg(target_os = "linux")]
    routes: std::sync::Mutex<BTreeMap<u64, (DoorbellSite, u32, std::os::fd::OwnedFd)>>,
}
pub(super) struct Registration(usize, Arc<Context>);
impl Registration {
    pub fn new(host: Arc<dyn ReimsGpuHost>, arm64: bool) -> Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| device("GPU callback IDs exhausted"))?;
        let ctx = Arc::new(Context {
            host,
            arm64,
            failed: AtomicBool::new(false),
            #[cfg(any(windows, target_os = "linux"))]
            routes: Default::default(),
        });
        LIVE.write()
            .map_err(|_| device("GPU callback registry poisoned"))?
            .insert(id, ctx.clone());
        Ok(Self(id, ctx))
    }
    pub fn table(&self, cfg: &ReimsGpuConfig, abi_caps: u64) -> RvgGraphicsCallbacks {
        RvgGraphicsCallbacks {
            struct_size: size_of::<RvgGraphicsCallbacks>() as u32,
            ctx: std::ptr::without_provenance_mut(self.0),
            raise_interrupt: Some(raise),
            cursor_glyph: None,
            cursor_show: None,
            cursor_move: None,
            route_doorbell: (cfg.enable_route_doorbell
                && (!cfg!(windows) || abi_caps & RVG_ABI_CAP_WIN32_ROUTE_DOORBELL_HANDLE != 0))
                .then_some(route),
            pool_add: Some(add),
            pool_remove: Some(remove),
            scanout_written: cfg.enable_dirty_scanout_watch.then_some(scanout),
        }
    }
    pub fn check(&self) -> Result<()> {
        if self.1.failed.load(Ordering::Acquire) {
            Err(device("GPU host callback failed"))
        } else {
            Ok(())
        }
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        LIVE.write()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.0);
    }
}

fn callback<T: Copy>(
    ctx: Handle,
    fallback: T,
    nonblocking: bool,
    f: impl FnOnce(&Context) -> T,
) -> T {
    guarded(fallback, || {
        let entry = if nonblocking {
            LIVE.try_read()
                .ok()
                .and_then(|m| m.get(&ctx.addr()).cloned())
        } else {
            LIVE.read()
                .unwrap_or_else(|p| p.into_inner())
                .get(&ctx.addr())
                .cloned()
        };
        let Some(c) = entry else { return fallback };
        guarded(None, || Some(f(&c))).unwrap_or_else(|| {
            c.failed.store(true, Ordering::Release);
            fallback
        })
    })
}

unsafe extern "C" fn raise(ctx: Handle, v: u32) {
    callback(ctx, (), false, |c| {
        if !c.arm64 || v == 0 {
            c.host.raise_interrupt(v)
        } else {
            c.failed.store(true, Ordering::Release)
        }
    })
}
unsafe extern "C" fn add(ctx: Handle, address: u64, ptr: Handle, len: u64) {
    callback(ctx, (), false, |c| {
        let gpa = Gpa(address);
        let span = SharedPoolSlice { gpa, length: len };
        if let Some(host) = NonNull::new(ptr.cast::<u8>())
            && ptr.addr().is_multiple_of(4096)
            && ptr.addr().checked_add(len as usize).is_some()
            && span.validate().is_ok()
        {
            // SAFETY: pool_add supplies exclusive, writable storage until pool_removed
            // or destruction. The native library waits for pool callbacks at release.
            unsafe { c.host.pool_add(gpa, host, len) }
        } else {
            c.failed.store(true, Ordering::Release)
        }
    })
}
unsafe extern "C" fn remove(ctx: Handle, address: u64, len: u64) {
    callback(ctx, (), false, |c| {
        let span = SharedPoolSlice {
            gpa: Gpa(address),
            length: len,
        };
        if !c.arm64 || span.validate().is_ok() {
            c.host.pool_remove(span.gpa, len)
        } else {
            c.failed.store(true, Ordering::Release)
        }
    })
}
unsafe extern "C" fn scanout(
    ctx: Handle,
    display: u32,
    bar: u32,
    offset: u64,
    length: u64,
) -> bool {
    callback(ctx, true, true, |c| {
        let span = if length == 0 {
            None
        } else {
            let (bar, limit) = match bar {
                2 => (ScanoutBar::Region, Bar::BAR2_REGION_SIZE),
                5 => (ScanoutBar::Scanouts, vmm_reims_gpu::BAR5_SIZE),
                _ => return true,
            };
            if offset.checked_add(length).is_none_or(|end| end > limit) {
                return true;
            }
            Some(ScanoutSpan {
                bar,
                offset,
                length,
            })
        };
        c.host.scanout_written(display, span)
    })
}
unsafe extern "C" fn route(ctx: Handle, id: u64, page: u32, ring: u32, bell: Bell) -> bool {
    callback(ctx, false, false, |c| {
        let site = match page {
            Bar::DOORBELL_REGISTER_PAGE => DoorbellSite::Register,
            0..=255 => DoorbellSite::Page(page as u8),
            _ => return false,
        };
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::{AsRawFd, BorrowedFd};
            use vmm_contracts::NotifierHandle;
            let Ok(mut routes) = c.routes.lock() else {
                c.failed.store(true, Ordering::Release);
                return false;
            };
            if bell == -1 {
                let removed = c.host.route_doorbell(id, site, ring, None);
                if removed {
                    routes.remove(&id);
                }
                return removed;
            }
            if bell < 0 {
                return false;
            }
            // SAFETY: The ABI lends an open eventfd for this callback only. The
            // duplicate stays live through host unregistration, including BAR remaps.
            let fd = unsafe { BorrowedFd::borrow_raw(bell) }.try_clone_to_owned();
            let Ok(fd) = fd else { return false };
            let handle = NotifierHandle::LinuxEventFd(fd.as_raw_fd());
            if !c.host.route_doorbell(id, site, ring, Some(handle)) {
                return false;
            }
            routes.retain(|_, (s, r, _)| (*s, *r) != (site, ring));
            routes.insert(id, (site, ring, fd));
            true
        }
        #[cfg(windows)]
        {
            use vmm_contracts::NotifierHandle;
            let Ok(mut routes) = c.routes.lock() else {
                c.failed.store(true, Ordering::Release);
                return false;
            };
            if bell.is_null() {
                if !c.host.route_doorbell(id, site, ring, None) {
                    return false;
                }
                routes.remove(&id);
                return true;
            }
            let Some(event) = duplicate_event(bell) else {
                return false;
            };
            let notifier = NotifierHandle::WindowsEvent(event.as_raw_handle().addr());
            if !c.host.route_doorbell(id, site, ring, Some(notifier)) {
                return false;
            }
            // Acceptance supersedes both the old match and any prior use of this ID.
            routes.retain(|_, (s, r, _)| (*s, *r) != (site, ring));
            routes.insert(id, (site, ring, event));
            true
        }
    })
}

#[cfg(windows)]
fn duplicate_event(bell: Handle) -> Option<OwnedHandle> {
    const DUPLICATE_SAME_ACCESS: u32 = 2;
    // SAFETY: Kernel32 declarations use the Windows SDK HANDLE, DWORD and BOOL widths.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn DuplicateHandle(
            source: Handle,
            handle: Handle,
            target: Handle,
            out: *mut Handle,
            access: u32,
            inherit: i32,
            options: u32,
        ) -> i32;
    }

    // Do not duplicate INVALID_HANDLE_VALUE as the current-process pseudo-handle.
    if bell.is_null() || bell.addr() == usize::MAX {
        return None;
    }
    let mut copy = std::ptr::null_mut();
    // SAFETY: Native lends the event through this callback. The process pseudo-handle
    // needs no release and the writable output receives a non-inheritable duplicate.
    let ok = unsafe {
        let process = GetCurrentProcess();
        DuplicateHandle(
            process,
            bell,
            process,
            &mut copy,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 || copy.is_null() || copy.addr() == usize::MAX {
        return None;
    }
    // SAFETY: Successful duplication transfers sole ownership of the new handle.
    Some(unsafe { OwnedHandle::from_raw_handle(copy) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmm_contracts::{GuestArch, NotifierHandle};

    #[derive(Default)]
    struct Host(AtomicUsize);
    impl ReimsGpuHost for Host {
        fn raise_interrupt(&self, vector: u32) {
            self.0.store(vector as usize, Ordering::Relaxed);
        }
        unsafe fn pool_add(&self, _: Gpa, _: NonNull<u8>, _: u64) {}
        fn pool_remove(&self, _: Gpa, _: u64) {}
        fn scanout_written(&self, _: u32, _: Option<ScanoutSpan>) -> bool {
            false
        }
        fn route_doorbell(
            &self,
            _: u64,
            _: DoorbellSite,
            _: u32,
            _: Option<NotifierHandle>,
        ) -> bool {
            false
        }
    }

    #[test]
    fn callbacks_keep_vector_policy_and_retire_cookies_across_guests() {
        let host = Arc::new(Host::default());
        let x86 = Registration::new(host.clone(), false).unwrap();
        let arm = Registration::new(host.clone(), true).unwrap();
        let cfg = ReimsGpuConfig {
            guest_arch: GuestArch::X86_64,
            displays: vec![],
            pool_base: Gpa(0),
            pool_size: 0,
            enable_dirty_scanout_watch: false,
            enable_route_doorbell: true,
        };
        let table = x86.table(&cfg, 0);
        assert_eq!(table.route_doorbell.is_some(), !cfg!(windows));
        assert!(
            x86.table(&cfg, RVG_ABI_CAP_WIN32_ROUTE_DOORBELL_HANDLE)
                .route_doorbell
                .is_some()
        );
        assert!(table.scanout_written.is_none());
        let other = arm.table(&cfg, 0);
        assert_ne!(table.ctx, other.ctx);
        // SAFETY: Both callbacks accept opaque cookies and scalar vectors.
        unsafe {
            raise(table.ctx, 7);
            raise(other.ctx, 8);
        }
        assert!(x86.check().is_ok());
        assert!(arm.check().is_err());
        drop(x86);
        // SAFETY: Late callbacks must ignore the retired opaque cookie.
        unsafe { raise(table.ctx, 9) }
        assert_eq!(host.0.load(Ordering::Relaxed), 7);
    }
}
