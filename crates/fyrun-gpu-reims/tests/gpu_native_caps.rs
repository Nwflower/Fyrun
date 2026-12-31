use fyrun_gpu_reims::*;
use fyrun_types::{Gpa, NotifierHandle, VmmError};
use std::{
    io::{Read, Write},
    ptr::NonNull,
    sync::{Arc, Mutex},
};

struct Host;
impl ReimsGpuHost for Host {
    fn raise_interrupt(&self, _: u32) {}
    unsafe fn pool_add(&self, _: Gpa, _: NonNull<u8>, _: u64) {}
    fn pool_remove(&self, _: Gpa, _: u64) {}
    fn scanout_written(&self, _: u32, _: Option<ScanoutSpan>) -> bool {
        false
    }
    fn route_doorbell(&self, _: u64, _: DoorbellSite, _: u32, _: Option<NotifierHandle>) -> bool {
        false
    }
}

struct Native {
    mock: MockReimsGpuBackend,
    window: Mutex<(u32, bool, String)>,
}

// SAFETY: All storage, pool and notifier operations use the owned mock unchanged.
unsafe impl ReimsGpuBackend for Native {
    fn vram_budget(&self) -> VramBudget {
        VramBudget {
            supported: true,
            device_local_budget_bytes: 12 << 30,
            device_local_usage_bytes: 5 << 30,
        }
    }
    fn persistent_suspend_caps(&self) -> PersistentSuspendCaps {
        PersistentSuspendCaps {
            supported: true,
            reason: None,
        }
    }
    fn set_native_fullscreen(&self, display: u32, fullscreen: bool) -> Result<(), VmmError> {
        let mut window = self.window.lock().unwrap();
        window.0 = display;
        window.1 = fullscreen;
        Ok(())
    }
    fn set_exit_hotkey(&self, chord: &str) -> Result<(), VmmError> {
        self.window.lock().unwrap().2 = chord.to_owned();
        Ok(())
    }
    fn native_window_handle(&self, display: u32) -> Option<NativeWindowHandle> {
        (display == self.window.lock().unwrap().0).then_some(NativeWindowHandle {
            kind: NativeWindowHandleKind::WaylandSurface,
            raw: 1 << 35,
        })
    }
    fn region(&self) -> HostSpan {
        self.mock.region()
    }
    fn scanouts(&self) -> Option<HostSpan> {
        self.mock.scanouts()
    }
    fn scanouts_open(&self) -> bool {
        self.mock.scanouts_open()
    }
    fn mmio_read(&self, offset: u64) -> u32 {
        self.mock.mmio_read(offset)
    }
    fn mmio_write(&self, offset: u64, value: u32) {
        self.mock.mmio_write(offset, value)
    }
    fn doorbell_write(&self, offset: u64, value: u32) {
        self.mock.doorbell_write(offset, value)
    }
    fn set_control_doorbell(&self, handle: NotifierHandle) -> Result<(), VmmError> {
        self.mock.set_control_doorbell(handle)
    }
    fn pool_range(&self) -> (Gpa, u64) {
        self.mock.pool_range()
    }
    fn pool_added(&self, gpa: Gpa) -> Result<(), VmmError> {
        self.mock.pool_added(gpa)
    }
    fn pool_removed(&self, gpa: Gpa) -> Result<(), VmmError> {
        self.mock.pool_removed(gpa)
    }
    fn reset(&self) -> Result<(), VmmError> {
        self.mock.reset()
    }
    fn snapshot_check(&self) -> Result<(), VmmError> {
        self.mock.snapshot_check()
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        self.mock.quiesce()
    }
    fn unquiesce(&self) -> Result<(), VmmError> {
        self.mock.unquiesce()
    }
    fn snapshot_save(&self, w: &mut dyn Write) -> Result<(), VmmError> {
        self.mock.snapshot_save(w)
    }
    fn snapshot_load(&self, r: &mut dyn Read) -> Result<(), VmmError> {
        self.mock.snapshot_load(r)
    }
}

#[test]
fn mock_defaults_decline_native_features() {
    let mock = MockReimsGpuBackend::new(Arc::new(Host), false, (Gpa(0), 0)).unwrap();
    let backend: &dyn ReimsGpuBackend = &mock;
    assert_eq!(backend.vram_budget(), VramBudget::default());
    assert_eq!(
        backend.persistent_suspend_caps(),
        PersistentSuspendCaps {
            supported: false,
            reason: Some("backend lacks persistent suspend capability probe".into())
        }
    );
    assert_eq!(
        backend.set_native_fullscreen(0, true),
        Err(VmmError::Unsupported("native fullscreen control"))
    );
    assert_eq!(
        backend.set_exit_hotkey("Esc"),
        Err(VmmError::Unsupported("native exit hotkey"))
    );
    assert_eq!(backend.native_window_handle(0), None);
}

#[test]
fn native_overrides_round_trip_through_trait_object() {
    let native = Native {
        mock: MockReimsGpuBackend::new(Arc::new(Host), false, (Gpa(0), 0)).unwrap(),
        window: Mutex::default(),
    };
    let backend: &dyn ReimsGpuBackend = &native;
    assert_eq!(backend.vram_budget().device_local_budget_bytes, 12 << 30);
    assert_eq!(backend.vram_budget().device_local_usage_bytes, 5 << 30);
    assert!(backend.persistent_suspend_caps().supported);
    backend.set_native_fullscreen(2, true).unwrap();
    backend.set_exit_hotkey("Ctrl+Esc").unwrap();
    assert_eq!(*native.window.lock().unwrap(), (2, true, "Ctrl+Esc".into()));
    assert_eq!(backend.native_window_handle(0), None);
    assert_eq!(
        backend.native_window_handle(2),
        Some(NativeWindowHandle {
            kind: NativeWindowHandleKind::WaylandSurface,
            raw: 1 << 35
        })
    );
}
