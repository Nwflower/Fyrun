//! Translate interactive console bytes into serial input or a local escape request.
use fyrun_control::protocol::ControlHandler;
use fyrun_host::console::RawConsole;
use fyrun_machine_x86::MachineControlHandle;
use fyrun_types::VmmError;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;

pub(crate) struct RawConsoleGuard(RawConsole);

impl RawConsoleGuard {
    pub(crate) fn try_enter() -> Option<Self> {
        RawConsole::try_enter().map(Self)
    }

    pub(crate) fn spawn_pump(
        &self,
        stop: Arc<AtomicBool>,
        escape_requested: Arc<AtomicBool>,
        control: Arc<MachineControlHandle>,
    ) -> Result<JoinHandle<()>, VmmError> {
        self.0
            .spawn_key_pump(stop, move |ch| {
                if ch == 0x1D {
                    escape_requested.store(true, Ordering::Release);
                    return false;
                }
                if let Err(error) = control.serial_write(&[ch]) {
                    eprintln!("console serial write failed: {}", error.message);
                    return false;
                }
                true
            })
            .map_err(|e| VmmError::Device(format!("spawn boot-console thread: {e}")))
    }
}
