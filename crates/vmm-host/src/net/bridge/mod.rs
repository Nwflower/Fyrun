use super::HostNet;
use super::queue::{MAX_FRAME, Queues};
use super::worker::{BATCH, Link};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use vmm_contracts::VmmError;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as os;

pub(super) fn validate(interface: &str) -> Result<(), VmmError> {
    if !os::valid(interface) {
        return Err(VmmError::InvalidConfig(format!(
            "invalid TAP interface {interface:?}"
        )));
    }
    Ok(())
}

pub(super) fn open(interface: &str) -> Result<HostNet, VmmError> {
    validate(interface)?;
    let mut tap = os::Tap::open(interface)
        .map_err(|e| VmmError::Device(format!("open TAP {interface}: {e}")))?;
    let wake = crate::HostEvent::new()?;
    HostNet::ethernet("reims-tap", move |queues| {
        queues
            .tap_wake
            .set(wake)
            .map_err(|_| VmmError::Device("duplicate TAP pump".into()))?;
        pump(&mut tap, queues).map_err(|e| VmmError::Device(format!("TAP I/O: {e}")))
    })
}

fn pump(tap: &mut os::Tap, queues: &mut Arc<Queues>) -> io::Result<()> {
    let mut input = [0; MAX_FRAME + 1];
    let mut batch = Vec::new();
    while queues.next(Duration::ZERO, &mut batch).is_some() {
        // Keep servicing RX during TX bursts without sleeping between full batches.
        let wait_for_rx = batch.len() < BATCH;
        for frame in batch.drain(..) {
            if !queues.link_up() {
                return Ok(());
            }
            if tap.write(&frame)? != frame.len() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short TAP packet write",
                ));
            }
        }
        let wake = queues
            .tap_wake
            .get()
            .ok_or_else(|| io::Error::other("missing TAP wake"))?;
        if let Some(n) = tap.read(&mut input, wait_for_rx, wake)? {
            if !(14..=MAX_FRAME).contains(&n) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid TAP packet size",
                ));
            }
            queues.emit(input[..n].to_vec());
        }
    }
    Ok(())
}
