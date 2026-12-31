//! A participant joins only after successful quiesce. Failure must leave the
//! failing participant operational. Resume must be idempotent and must not panic.

use std::io::Write;
use std::sync::Arc;

use vmm_contracts::{VmStateCodec, VmmError};

/// Owns rollback for the successfully quiesced prefix in registration-key order.
/// Taking the prefix before resuming prevents Drop from replaying any callback.
pub(super) struct QuiesceGuard<'a> {
    prefix: &'a [Arc<dyn VmStateCodec>],
}

impl<'a> QuiesceGuard<'a> {
    pub(super) fn quiesce_all(devices: &'a [Arc<dyn VmStateCodec>]) -> Result<Self, VmmError> {
        let mut guard = Self { prefix: &[] };
        for (index, codec) in devices.iter().enumerate() {
            if let Err(err) = codec.quiesce() {
                return match guard.resume_all() {
                    Ok(()) => Err(err),
                    Err(resume_err) => Err(VmmError::VmState(format!(
                        "{err}; rollback resume also failed: {resume_err}"
                    ))),
                };
            }
            guard.prefix = &devices[..=index];
        }
        Ok(guard)
    }

    /// Keep rollback armed while the writer and codecs run, including on unwind.
    pub(super) fn save<T>(
        mut self,
        write: impl FnOnce() -> Result<T, VmmError>,
    ) -> Result<T, VmmError> {
        match (write(), self.resume_all()) {
            (Ok(value), Ok(())) => Ok(value),
            (Ok(_), Err(err)) | (Err(err), Ok(())) => Err(err),
            (Err(save_err), Err(resume_err)) => Err(VmmError::VmState(format!(
                "{save_err}; resume after failed save also failed: {resume_err}"
            ))),
        }
    }

    /// Disarm before even the first payload seek. After a partial load, neither
    /// an error nor an unwind can safely return these devices to live operation.
    pub(super) fn restore<T>(
        mut self,
        load: impl FnOnce() -> Result<T, VmmError>,
    ) -> Result<T, VmmError> {
        let devices = std::mem::take(&mut self.prefix);
        let value = load().map_err(|err| {
            VmmError::VmState(format!(
                "restore aborted mid-load (devices left quiesced): {err}"
            ))
        })?;
        resume_devices(devices)?;
        Ok(value)
    }

    fn resume_all(&mut self) -> Result<(), VmmError> {
        resume_devices(std::mem::take(&mut self.prefix))
    }
}

fn resume_devices(devices: &[Arc<dyn VmStateCodec>]) -> Result<(), VmmError> {
    let mut result = Ok(());
    for codec in devices.iter().rev() {
        // Try every device, retaining the first error.
        result = result.and(codec.resume());
    }
    result
}

impl Drop for QuiesceGuard<'_> {
    fn drop(&mut self) {
        if let Err(err) = self.resume_all() {
            // Only unwind reaches Drop with a nonempty prefix. A diagnostic
            // failure must not cause a second panic while unwinding.
            drop(writeln!(
                std::io::stderr(),
                "VMState rollback during unwind failed: {err}"
            ));
        }
    }
}
