//! Adapter for the native graphics library. OS handles are supplied by the machine layer.
use std::io::{Read, Write};
use std::ptr::NonNull;
use std::sync::Arc;
use vmm_contracts::{Gpa, NotifierHandle, VmmError};

/// Non-owning descriptor. Copying it does not extend the life of the backend.
///
/// # Safety
/// Memory used through this descriptor must satisfy the backend or pool_add lifetime
/// contract. Only opaque guest memory operations may access mapped bytes.
#[derive(Clone, Copy, Debug)]
pub struct HostSpan {
    pub ptr: NonNull<u8>,
    pub len: u64,
}

// SAFETY: A span transfers only an address and length, never a Rust reference.
unsafe impl Send for HostSpan {}
// SAFETY: Sharing the descriptor gives no safe access to the pointed-to bytes.
unsafe impl Sync for HostSpan {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanoutBar {
    Region,
    Scanouts,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanoutSpan {
    pub bar: ScanoutBar,
    pub offset: u64,
    pub length: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoorbellSite {
    Register,
    Page(u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VramBudget {
    pub supported: bool,
    pub device_local_budget_bytes: u64,
    pub device_local_usage_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PersistentSuspendCaps {
    pub supported: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeWindowHandleKind {
    Win32Hwnd,
    WaylandSurface,
    X11Window,
}

/// Borrowed identifier. The backend retains ownership of the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeWindowHandle {
    pub kind: NativeWindowHandleKind,
    pub raw: u64,
}

/// # Safety
/// BAR descriptors are immutable, page aligned and live while any backend Arc exists.
/// BAR2 is always accessible. BAR5, if present, is accessible from first open through
/// destruction. Both permit concurrent opaque reads and writes. scanouts_open never
/// calls back. Pool allocations survive until pool_removed or final backend drop.
/// The adapter must retain usable notifier handles across remaps until route removal
/// or teardown, and retain callback context for any late calls from native threads.
// SAFETY: Implementors vouch for the allocation lifetimes and concurrent guest
// accesses described above. The transport cannot verify them from raw descriptors.
pub unsafe trait ReimsGpuBackend: Send + Sync {
    fn vram_budget(&self) -> VramBudget {
        VramBudget::default()
    }
    fn persistent_suspend_caps(&self) -> PersistentSuspendCaps {
        PersistentSuspendCaps {
            supported: false,
            reason: Some("backend lacks persistent suspend capability probe".into()),
        }
    }
    fn set_native_fullscreen(&self, _display: u32, _fullscreen: bool) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("native fullscreen control"))
    }
    fn set_exit_hotkey(&self, _chord: &str) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("native exit hotkey"))
    }
    fn native_window_handle(&self, _display: u32) -> Option<NativeWindowHandle> {
        None
    }
    fn region(&self) -> HostSpan;
    fn scanouts(&self) -> Option<HostSpan>;
    fn scanouts_open(&self) -> bool;
    fn mmio_read(&self, offset: u64) -> u32;
    fn mmio_write(&self, offset: u64, value: u32);
    fn doorbell_write(&self, offset: u64, value: u32);
    fn set_control_doorbell(&self, handle: NotifierHandle) -> Result<(), VmmError>;
    fn pool_range(&self) -> (Gpa, u64);
    fn pool_added(&self, gpa: Gpa) -> Result<(), VmmError>;
    fn pool_removed(&self, gpa: Gpa) -> Result<(), VmmError>;
    fn reset(&self) -> Result<(), VmmError>;
    fn snapshot_check(&self) -> Result<(), VmmError>;
    fn quiesce(&self) -> Result<(), VmmError>;
    fn unquiesce(&self) -> Result<(), VmmError>;
    fn snapshot_save(&self, writer: &mut dyn Write) -> Result<(), VmmError>;
    fn snapshot_load(&self, reader: &mut dyn Read) -> Result<(), VmmError>;
}

pub trait ReimsGpuHost: Send + Sync {
    fn raise_interrupt(&self, vector: u32);
    /// # Safety
    /// Supply a page-aligned, writable, exclusive pool allocation, valid for concurrent
    /// opaque guest access until pool_removed(gpa) or backend destruction. Never
    /// reuse the allocation before acknowledgement. Duplicate GPA registrations
    /// are protocol errors. Keep any unacknowledged duplicates until destruction.
    unsafe fn pool_add(&self, gpa: Gpa, host: NonNull<u8>, len: u64);
    fn pool_remove(&self, gpa: Gpa, len: u64);
    fn scanout_written(&self, display: u32, span: Option<ScanoutSpan>) -> bool;
    /// A false result never authorizes the adapter to close a previously
    /// accepted handle. This includes a rejected revoke during restore.
    fn route_doorbell(
        &self,
        route: u64,
        site: DoorbellSite,
        ring_id: u32,
        notifier: Option<NotifierHandle>,
    ) -> bool;
}

pub type BackendFactory =
    Box<dyn FnOnce(Arc<dyn ReimsGpuHost>) -> Result<Arc<dyn ReimsGpuBackend>, VmmError> + Send>;
