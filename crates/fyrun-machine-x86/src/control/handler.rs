//! Control operations serialize with migration, never with the vCPU exit loop.
use crate::control::{display as control_display, snapshot as control_snapshot};
use crate::{Machine, device};
use fyrun_control::protocol::{
    CONTROL_PROTOCOL_VERSION, ControlError, ControlHandler, PersistentSuspendInfo, PortForwardInfo,
    StatusSnapshot, VmInfoSnapshot,
};
use fyrun_types::{GuestArch, VcpuRunControl as Run, VmmError};
use std::{
    sync::{Mutex, MutexGuard, atomic::Ordering},
    time::Instant,
};

type Rpc<T> = Result<T, ControlError>;
fn failure(e: VmmError) -> ControlError {
    ControlError::vm_state(e.to_string())
}
fn bad_input() -> ControlError {
    ControlError::new("E_INVALID_PARAMS", "input outside device range")
}

pub struct MachineControlHandle {
    machine: Mutex<Machine>,
    info: VmInfoSnapshot,
    started: Instant,
    forwards: Vec<PortForwardInfo>,
}
impl MachineControlHandle {
    pub fn new(machine: Machine) -> Self {
        let info = VmInfoSnapshot {
            protocol: CONTROL_PROTOCOL_VERSION,
            version: env!("CARGO_PKG_VERSION").into(),
            arch: GuestArch::X86_64,
            cpus: machine.topology.blueprint.vcpu_count,
            memory_mib: machine.topology.ram >> 20,
            pid: fyrun_host::current_host_pid(),
        };
        Self {
            machine: Mutex::new(machine),
            info,
            started: Instant::now(),
            forwards: vec![],
        }
    }
    pub fn with_forwards(mut self, forwards: Vec<PortForwardInfo>) -> Self {
        self.forwards = forwards;
        self
    }
    pub fn into_machine(self) -> crate::Result<Machine> {
        self.machine
            .into_inner()
            .map_err(|_| device("machine control poisoned"))
    }
    pub fn display_frame(&self) -> Rpc<fyrun_devices::virtio::GpuDisplay> {
        control_display::frame(&*self.active()?)
    }
    fn machine(&self) -> Rpc<MutexGuard<'_, Machine>> {
        crate::lock(&self.machine).map_err(failure)
    }
    fn active(&self) -> Rpc<MutexGuard<'_, Machine>> {
        let m = self.machine()?;
        if matches!(m.terminal().map_err(failure)?, Run::Shutdown | Run::Reboot)
            || m.failed_load
            || m.rejected_load
        {
            return Err(ControlError::vm_state("machine stopped or restore failed"));
        }
        Ok(m)
    }
    fn end(&self, why: Run) -> Rpc<()> {
        let mut m = self.active()?;
        // Same stop and cancellation path as S5 or a reset-port strobe.
        m.control.stop(why);
        let outcome = m.join().map_err(failure)?;
        if outcome != why {
            return Err(ControlError::vm_state("guest already stopped"));
        }
        Ok(())
    }
}
impl ControlHandler for MachineControlHandle {
    fn info(&self) -> VmInfoSnapshot {
        self.info.clone()
    }
    fn persistent_suspend_info(&self) -> Option<PersistentSuspendInfo> {
        let machine = self.machine().ok()?;
        let gpu = machine.gpu.as_ref()?;
        let caps = gpu.persistent_suspend_caps();
        Some(PersistentSuspendInfo {
            supported: caps.supported,
            reason: caps.reason,
        })
    }
    fn status(&self) -> StatusSnapshot {
        let (state, vm_exits) = match self.machine() {
            Ok(m) => {
                let state = match m.terminal() {
                    Err(_) => "failed",
                    _ if m.failed_load || m.rejected_load => "failed",
                    Ok(Run::Shutdown | Run::Reboot) => "stopped",
                    _ if m.is_stopped() => "paused",
                    _ => "running",
                };
                (
                    state,
                    m.cpus
                        .iter()
                        .map(|cpu| cpu.exits.load(Ordering::Relaxed))
                        .sum(),
                )
            }
            Err(_) => ("failed", 0),
        };
        StatusSnapshot {
            state: state.into(),
            cpus: self.info.cpus,
            memory_mib: self.info.memory_mib,
            elapsed_ms: self.started.elapsed().as_millis() as u64,
            vm_exits,
            forwards: self.forwards(),
        }
    }
    fn forwards(&self) -> Vec<PortForwardInfo> {
        self.forwards.clone()
    }
    fn stop_reason(&self) -> Option<&'static str> {
        match self.machine().and_then(|m| m.terminal().map_err(failure)) {
            Ok(Run::Shutdown) => Some("shutdown"),
            Ok(Run::Reboot) => Some("reboot"),
            Err(_) => Some("error"),
            _ => None,
        }
    }
    fn shutdown_acpi(&self) -> Rpc<()> {
        self.active()?
            .acpi_pm()
            .press_power_button()
            .map_err(failure)
    }
    fn shutdown_force(&self) -> Rpc<()> {
        self.end(Run::Shutdown)
    }
    fn reboot(&self) -> Rpc<()> {
        self.end(Run::Reboot)
    }
    fn serial_write(&self, data: &[u8]) -> Rpc<()> {
        self.active()?.platform.isa.receive(data).map_err(failure)
    }
    fn vm_pause(&self) -> Rpc<()> {
        self.active()?.pause().map(drop).map_err(failure)
    }
    fn vm_resume(&self) -> Rpc<()> {
        let mut m = self.active()?;
        if !m.is_stopped() {
            return Err(ControlError::vm_state("machine already running"));
        }
        // Reap a spontaneous halt before starting a new set of workers.
        if m.join().map_err(failure)? != Run::Stop {
            return Err(ControlError::vm_state("machine stopped"));
        }
        m.resume().map_err(failure)
    }
    fn vm_snapshot_save(&self, path: &str) -> Rpc<u64> {
        let mut m = self.active()?;
        control_snapshot::save(&mut m, path).map_err(failure)
    }
    fn display_info(&self) -> Option<fyrun_control::protocol::DisplayInfoSnapshot> {
        control_display::info(&*self.machine().ok()?)
    }
    fn display_screenshot(&self, path: &str) -> Rpc<usize> {
        let frame = control_display::frame(&*self.active()?)?;
        control_display::save(frame, path)
    }
    fn input_key(&self, code: u16, pressed: bool) -> Rpc<()> {
        let m = self.active()?;
        if let Some(keyboard) = &m.endpoints.keyboard {
            if !(1..=248).contains(&code) {
                return Err(bad_input());
            }
            return keyboard.send_key(code, pressed).map_err(failure);
        }
        let hc = m
            .endpoints
            .xhci
            .as_ref()
            .ok_or_else(|| ControlError::no_input("no keyboard"))?;
        hc.key(8, code.try_into().map_err(|_| bad_input())?, pressed)
            .map_err(failure)
    }
    fn input_pointer(&self, x: u32, y: u32, buttons: u8, scroll: i32) -> Rpc<()> {
        if x > 32767 || y > 32767 || buttons > 31 {
            return Err(bad_input());
        }
        let m = self.active()?;
        if let Some(tablet) = &m.endpoints.tablet {
            if buttons > 7 {
                return Err(bad_input());
            }
            tablet.send_pointer(x, y, buttons).map_err(failure)?;
            return tablet.send_scroll(scroll).map_err(failure);
        }
        let hc = m
            .endpoints
            .xhci
            .as_ref()
            .ok_or_else(|| ControlError::no_input("no tablet"))?;
        hc.pointer(
            9,
            buttons,
            x as u16,
            y as u16,
            scroll.try_into().map_err(|_| bad_input())?,
        )
        .map_err(failure)
    }
}
