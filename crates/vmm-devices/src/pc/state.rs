use std::io::{Read, Write};
use std::sync::{Mutex, MutexGuard, PoisonError};
use vmm_contracts::{BusAccessResult, VmmError};

pub(super) fn poisoned<T>(_: PoisonError<T>) -> VmmError {
    VmmError::Device("platform state lock poisoned".into())
}
pub(super) fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, VmmError> {
    m.lock().map_err(poisoned)
}
pub(super) fn handled(r: Result<(), VmmError>) -> BusAccessResult {
    if r.is_ok() {
        BusAccessResult::Handled
    } else {
        BusAccessResult::Fault
    }
}
pub(super) fn bad_state() -> VmmError {
    VmmError::VmState("invalid or incompatible platform state".into())
}
pub(super) fn read<const N: usize>(reader: &mut dyn Read) -> Result<[u8; N], VmmError> {
    let mut bytes = [0; N];
    reader
        .read_exact(&mut bytes)
        .map_err(|e| VmmError::VmState(e.to_string()))?;
    Ok(bytes)
}
pub(super) fn write(writer: &mut dyn Write, bytes: &[u8]) -> Result<(), VmmError> {
    writer
        .write_all(bytes)
        .map_err(|e| VmmError::VmState(e.to_string()))
}
