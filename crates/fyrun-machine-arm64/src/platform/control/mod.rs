//! ARM64 Control Plane v1. Only management calls serialize with snapshot I/O.
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod server;
pub mod vsock;
use crate::platform::{Arm64Machine, snapshot};
use fyrun_control::protocol::{
    CAP_VM_LOAD_STATE, CONTROL_PROTOCOL_VERSION, ControlError, ControlHandler, DisplayInfoSnapshot,
    PortForwardInfo, StatusSnapshot, VmInfoSnapshot,
};
use fyrun_types::{BlockBackend, GuestArch, VmmError};
use std::path::Path;
use std::sync::{
    Arc, MutexGuard,
    atomic::{AtomicU8, Ordering},
};
use std::time::Instant;

type Rpc<T> = Result<T, ControlError>;
fn failure(e: VmmError) -> ControlError {
    ControlError::vm_state(e.to_string())
}
const SHUTDOWN: u8 = 1;
const REBOOT: u8 = 2;

pub struct Arm64ControlHandler {
    machine: Arc<Arm64Machine>,
    started: Instant,
    terminal: AtomicU8,
    forwards: Vec<PortForwardInfo>,
    disks: Vec<Arc<dyn BlockBackend>>,
    snapshots_supported: bool,
}

impl Arm64ControlHandler {
    pub fn new(machine: Arc<Arm64Machine>) -> Self {
        Self {
            machine,
            started: Instant::now(),
            terminal: AtomicU8::new(0),
            forwards: Vec::new(),
            disks: vec![],
            snapshots_supported: true,
        }
    }

    pub fn with_snapshots_supported(mut self, enabled: bool) -> Self {
        self.snapshots_supported = enabled;
        self
    }

    pub fn with_forwards(mut self, forwards: Vec<PortForwardInfo>) -> Self {
        self.forwards = forwards;
        self
    }

    pub fn with_writable_disks(mut self, disks: Vec<Arc<dyn BlockBackend>>) -> Self {
        self.disks = disks;
        self
    }

    fn active(&self) -> Rpc<MutexGuard<'_, ()>> {
        let guard = self
            .machine
            .gate
            .management
            .lock()
            .map_err(|_| ControlError::vm_state("control lock poisoned"))?;
        if self.machine.wake().is_stopped() {
            return Err(ControlError::vm_state("machine stopped"));
        }
        Ok(guard)
    }

    fn stop(&self, reason: u8) -> Rpc<()> {
        let _guard = self.active()?;
        self.terminal.store(reason, Ordering::Release);
        self.machine.wake().request_stop();
        Ok(())
    }

    pub fn reboot_requested(&self) -> bool {
        self.terminal.load(Ordering::Acquire) == REBOOT
    }
}

impl ControlHandler for Arm64ControlHandler {
    fn capabilities(&self) -> Vec<String> {
        if self.snapshots_supported {
            vec![CAP_VM_LOAD_STATE.into()]
        } else {
            Vec::new()
        }
    }

    fn info(&self) -> VmInfoSnapshot {
        VmInfoSnapshot {
            protocol: CONTROL_PROTOCOL_VERSION,
            version: env!("CARGO_PKG_VERSION").into(),
            arch: GuestArch::Arm64,
            cpus: self.machine.config().vcpu_count,
            memory_mib: self.machine.config().platform.ram_size >> 20,
            pid: fyrun_host::current_host_pid(),
        }
    }
    fn status(&self) -> StatusSnapshot {
        let m = &self.machine;
        let state = if m.wake().is_stopped() {
            "stopped"
        } else if m.gate.frozen() {
            "paused"
        } else {
            "running"
        };
        StatusSnapshot {
            state: state.into(),
            cpus: m.config().vcpu_count,
            memory_mib: m.config().platform.ram_size >> 20,
            elapsed_ms: self.started.elapsed().as_millis() as u64,
            vm_exits: m.gate.exits.load(Ordering::Relaxed),
            forwards: self.forwards(),
        }
    }
    fn forwards(&self) -> Vec<PortForwardInfo> {
        self.forwards.clone()
    }
    fn stop_reason(&self) -> Option<&'static str> {
        match self.terminal.load(Ordering::Acquire) {
            SHUTDOWN => Some("shutdown"),
            REBOOT => Some("reboot"),
            _ => None,
        }
    }
    fn shutdown_acpi(&self) -> Rpc<()> {
        let Some(apple) = self.machine.vmapple() else {
            return self.stop(SHUTDOWN);
        };
        // Let the guest finish shutdown via PSCI SYSTEM_OFF.
        let _guard = self.active()?;
        apple.gpio.trigger_power_button().map_err(failure)?;
        self.machine.wake().notify_all();
        Ok(())
    }
    fn shutdown_force(&self) -> Rpc<()> {
        self.stop(SHUTDOWN)
    }
    fn reboot(&self) -> Rpc<()> {
        self.stop(REBOOT)
    }
    fn serial_write(&self, data: &[u8]) -> Rpc<()> {
        let _guard = self.active()?;
        self.machine.push_rx_bytes(data).map_err(failure)
    }
    fn input_key(&self, code: u16, pressed: bool) -> Rpc<()> {
        let _guard = self.active()?;
        if !(1..=248).contains(&code) {
            return Err(ControlError::new("E_INVALID_PARAMS", "unsupported key"));
        }
        self.machine
            .keyboard()
            .send_key(code, pressed)
            .map_err(failure)?;
        if self.machine.vmapple().is_some()
            && let Some(usage) = super::gpu::hid_keymap::evdev_to_hid_usage(code)
        {
            let _ = self
                .machine
                .devices()
                .xhci
                .key(super::UsbPorts::KEYBOARD, usage, pressed);
        }
        self.machine.wake().notify_all();
        Ok(())
    }
    fn input_pointer(&self, x: u32, y: u32, buttons: u8, scroll: i32) -> Rpc<()> {
        let _guard = self.active()?;
        if x > 32767 || y > 32767 || buttons > 7 {
            return Err(ControlError::new(
                "E_INVALID_PARAMS",
                "invalid tablet event",
            ));
        }
        let tablet = self.machine.tablet();
        tablet.send_pointer(x, y, buttons).map_err(failure)?;
        self.machine.wake().notify_all();
        tablet.send_scroll(scroll).map_err(failure)
    }
    fn display_info(&self) -> Option<DisplayInfoSnapshot> {
        let frame = self.machine.gpu_display(0).ok()?;
        let mode = self.machine.devices().display;
        Some(DisplayInfoSnapshot {
            width: if frame.active {
                frame.width
            } else {
                mode.width
            },
            height: if frame.active {
                frame.height
            } else {
                mode.height
            },
            active: frame.active,
            frame_count: frame.frame_count,
        })
    }
    fn display_screenshot(&self, path: &str) -> Rpc<usize> {
        use std::io::Write;
        let frame = {
            let _guard = self.active()?;
            self.machine.gpu_display(0).map_err(failure)?
        };
        if !frame.active {
            return Err(ControlError::no_display("scanout 0 inactive"));
        }
        let target = Path::new(path);
        snapshot::validate_new_target("screenshot", target).map_err(failure)?;
        let png = frame.encode_png().map_err(failure)?;
        snapshot::publish_with(target, "png", |out| {
            out.write_all(&png)
                .map_err(|e| VmmError::Device(e.to_string()))
        })
        .map_err(failure)?;
        Ok(png.len())
    }
    fn vm_pause(&self) -> Rpc<()> {
        let _guard = self.active()?;
        self.machine.gate.pause(&self.machine).map_err(failure)
    }
    fn vm_resume(&self) -> Rpc<()> {
        let _guard = self.active()?;
        self.machine.gate.resume(&self.machine).map_err(failure)
    }
    fn vm_snapshot_save(&self, path: &str) -> Rpc<u64> {
        if !self.snapshots_supported {
            return Err(ControlError::unsupported(
                "vm_snapshot_save is not supported by the active execution backend",
            ));
        }
        let _guard = self.active()?;
        let states = self.machine.gate.snapshot().map_err(failure)?;
        for disk in &self.disks {
            disk.flush().map_err(failure)?;
        }
        let target = Path::new(path);
        snapshot::save_snapshot(&self.machine, &states, target).map_err(failure)?;
        target
            .metadata()
            .map(|m| m.len())
            .map_err(|e| ControlError::vm_state(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{Arm64MachineConfig, RAM_BASE};

    #[test]
    fn disabled_snapshots_omit_capability_and_reject_save() {
        let machine =
            Arc::new(Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 16 << 20)).unwrap());
        let default_handler = Arm64ControlHandler::new(machine.clone());
        assert!(
            default_handler
                .capabilities()
                .iter()
                .any(|c| c == CAP_VM_LOAD_STATE)
        );

        let no_snap = Arm64ControlHandler::new(machine).with_snapshots_supported(false);
        assert!(no_snap.capabilities().is_empty());
        let err = no_snap.vm_snapshot_save("unused.snap").unwrap_err();
        assert_eq!(err.code, "E_UNSUPPORTED");
    }

    #[test]
    fn external_run_session_supports_pause_resume_and_exit_count() {
        let machine = Arc::new(
            Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 16 << 20).with_vcpus(2)).unwrap(),
        );
        let handler = Arc::new(Arm64ControlHandler::new(machine.clone()));
        let session = machine.begin_external_run(true).unwrap();
        session.add_exits(7);
        assert_eq!(handler.status().state, "running");
        assert_eq!(handler.status().vm_exits, 7);

        let pause_res = std::thread::scope(|s| {
            let h = handler.clone();
            let pauser = s.spawn(move || h.vm_pause());
            let w0 = s.spawn(|| {
                while !session.is_pause_requested() {
                    std::thread::yield_now();
                }
                session.checkpoint(0).unwrap();
            });
            let w1 = s.spawn(|| {
                while !session.is_pause_requested() {
                    std::thread::yield_now();
                }
                session.checkpoint(1).unwrap();
            });
            let paused = pauser.join().unwrap();
            assert!(paused.is_ok());
            assert_eq!(handler.status().state, "paused");
            handler.vm_resume().unwrap();
            assert_eq!(handler.status().state, "running");
            w0.join().unwrap();
            w1.join().unwrap();
            paused
        });
        assert!(pause_res.is_ok());
        drop(session);
        assert_eq!(handler.status().state, "stopped");
    }
}
