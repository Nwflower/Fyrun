use fyrun_control::protocol::{
    CONTROL_PROTOCOL_VERSION, ControlError, ControlHandler, DisplayInfoSnapshot, PortForwardInfo,
    StatusSnapshot, VmInfoSnapshot,
};
use fyrun_types::GuestArch;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
pub struct MockControl {
    pub acpi: AtomicUsize,
    pub force: AtomicUsize,
    pub reboots: AtomicUsize,
    pub paused: AtomicBool,
    pub serial: Mutex<Vec<u8>>,
    pub last_snapshot: Mutex<Option<String>>,
}

impl MockControl {
    pub fn new() -> Self {
        Self {
            acpi: AtomicUsize::new(0),
            force: AtomicUsize::new(0),
            reboots: AtomicUsize::new(0),
            paused: AtomicBool::new(false),
            serial: Mutex::new(Vec::new()),
            last_snapshot: Mutex::new(None),
        }
    }
}

impl ControlHandler for MockControl {
    fn status(&self) -> StatusSnapshot {
        StatusSnapshot {
            state: if self.paused.load(Ordering::SeqCst) {
                "paused".into()
            } else {
                "running".into()
            },
            cpus: 8,
            memory_mib: 4096,
            elapsed_ms: 1234,
            vm_exits: 42_000,
            forwards: self.forwards(),
        }
    }

    fn info(&self) -> VmInfoSnapshot {
        VmInfoSnapshot {
            protocol: CONTROL_PROTOCOL_VERSION,
            version: "0.1.0".into(),
            arch: GuestArch::X86_64,
            cpus: 8,
            memory_mib: 4096,
            pid: 9999,
        }
    }

    fn forwards(&self) -> Vec<PortForwardInfo> {
        vec![PortForwardInfo::tcp(50022, 22)]
    }

    fn shutdown_acpi(&self) -> Result<(), ControlError> {
        self.acpi.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn shutdown_force(&self) -> Result<(), ControlError> {
        self.force.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn reboot(&self) -> Result<(), ControlError> {
        self.reboots.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn serial_write(&self, data: &[u8]) -> Result<(), ControlError> {
        self.serial.lock().expect("lock").extend_from_slice(data);
        Ok(())
    }

    fn vm_pause(&self) -> Result<(), ControlError> {
        self.paused.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn vm_resume(&self) -> Result<(), ControlError> {
        self.paused.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn vm_snapshot_save(&self, path: &str) -> Result<u64, ControlError> {
        *self.last_snapshot.lock().expect("lock") = Some(path.to_owned());
        Ok(4096)
    }

    fn display_info(&self) -> Option<DisplayInfoSnapshot> {
        Some(DisplayInfoSnapshot {
            width: 1920,
            height: 1080,
            active: true,
            frame_count: 60,
        })
    }
}
