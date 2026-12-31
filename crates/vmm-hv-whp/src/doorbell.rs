//! Hardware doorbells with an atomic Win10 duplicate-match check.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use vmm_contracts::{DoorbellMatch, DoorbellToken, NotifierHandle, VmmError};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Hypervisor::*;

use crate::ffi::{HR_HV_INVALID_PARAMETER, Partition, hr_err, report_teardown};

const MATCH_ON_VALUE: u32 = 1 << 0;
const MATCH_ON_LENGTH: u32 = 1 << 1;

#[derive(Default)]
struct DoorbellTable {
    next_token: u64,
    entries: HashMap<DoorbellToken, DoorbellMatch>,
}

/// Registered doorbells of one partition.
///
/// The mutex covers the duplicate check, the WHP call, and the table update as one step: on Win10
/// 1904x a second `(length, value)` tuple at another GPA reaching `WinHvPlatform.dll` ends the
/// process with 0xc0000409, so check-then-register must not interleave between threads.
pub(crate) struct Doorbells {
    part: Arc<Partition>,
    unique_match_only: bool,
    table: Mutex<DoorbellTable>,
}

impl Doorbells {
    pub(crate) fn new(part: Arc<Partition>, unique_match_only: bool) -> Self {
        Self {
            part,
            unique_match_only,
            table: Mutex::new(DoorbellTable::default()),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, DoorbellTable>, VmmError> {
        self.table
            .lock()
            .map_err(|_| VmmError::Device("doorbell lock poisoned".into()))
    }

    pub(crate) fn register(
        &self,
        desc: DoorbellMatch,
        notifier: NotifierHandle,
    ) -> Result<Option<DoorbellToken>, VmmError> {
        let NotifierHandle::WindowsEvent(event) = notifier else {
            return Err(VmmError::Device(
                "WHP doorbell requires NotifierHandle::WindowsEvent".into(),
            ));
        };
        let data = match_data(desc)?;
        let mut table = self.lock()?;
        let key = desc.win10_collision_key();
        if self.unique_match_only
            && table
                .entries
                .values()
                .any(|e| e.win10_collision_key() == key)
        {
            return Ok(None);
        }
        // SAFETY: `data` outlives the call; WHP validates and references the event handle.
        let hr =
            unsafe { WHvRegisterPartitionDoorbellEvent(self.part.handle, &data, event as HANDLE) };
        // The hypervisor refuses a match that conflicts with another one at the same GPA (say a
        // 2-byte one beside a 4-byte one). That doorbell has to stay on inline MMIO dispatch.
        if hr == HR_HV_INVALID_PARAMETER && table.entries.values().any(|e| e.gpa == desc.gpa) {
            return Ok(None);
        }
        hr_err("WHvRegisterPartitionDoorbellEvent", hr)?;
        table.next_token += 1;
        let token = DoorbellToken(table.next_token);
        table.entries.insert(token, desc);
        Ok(Some(token))
    }

    /// Unregisters `token`. The token survives a failed call so the caller can retry.
    pub(crate) fn unregister(&self, token: DoorbellToken) -> Result<(), VmmError> {
        let mut table = self.lock()?;
        let desc = *table
            .entries
            .get(&token)
            .ok_or_else(|| VmmError::Device(format!("unknown doorbell token {}", token.0)))?;
        let data = match_data(desc)?;
        // SAFETY: `data` is the exact match registered under `token`.
        hr_err("WHvUnregisterPartitionDoorbellEvent", unsafe {
            WHvUnregisterPartitionDoorbellEvent(self.part.handle, &data)
        })?;
        table.entries.remove(&token);
        Ok(())
    }

    /// Unregisters everything when the VM drops.
    pub(crate) fn unregister_all(&self) {
        let mut table = self
            .table
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (_, desc) in table.entries.drain() {
            if let Ok(data) = match_data(desc) {
                // SAFETY: `data` is a match still registered on the live partition.
                report_teardown("WHvUnregisterPartitionDoorbellEvent", unsafe {
                    WHvUnregisterPartitionDoorbellEvent(self.part.handle, &data)
                });
            }
        }
    }
}

fn match_data(desc: DoorbellMatch) -> Result<WHV_DOORBELL_MATCH_DATA, VmmError> {
    let value_fits = match (desc.length, desc.match_value) {
        (_, None) | (8, Some(_)) => true,
        (len @ 1..=7, Some(value)) => value >> (len * 8) == 0,
        _ => false,
    };
    if !matches!(desc.length, 0 | 1 | 2 | 4 | 8) || !value_fits {
        return Err(VmmError::InvalidConfig(format!(
            "invalid doorbell match: length {} value {:?}",
            desc.length, desc.match_value
        )));
    }
    let mut bits = 0;
    if desc.length != 0 {
        bits |= MATCH_ON_LENGTH;
    }
    if desc.match_value.is_some() {
        bits |= MATCH_ON_VALUE;
    }
    Ok(WHV_DOORBELL_MATCH_DATA {
        GuestAddress: desc.gpa.0,
        Value: desc.match_value.unwrap_or(0),
        Length: desc.length,
        _bitfield: bits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmm_contracts::Gpa;

    fn desc(length: u32, match_value: Option<u64>) -> DoorbellMatch {
        DoorbellMatch {
            gpa: Gpa(0x1000),
            length,
            match_value,
        }
    }

    #[test]
    fn match_flags_follow_length_and_value() {
        let flags = |d| match_data(d).map(|m| m._bitfield);
        assert_eq!(flags(desc(0, None)), Ok(0));
        assert_eq!(flags(desc(4, None)), Ok(MATCH_ON_LENGTH));
        assert_eq!(
            flags(desc(4, Some(0))),
            Ok(MATCH_ON_LENGTH | MATCH_ON_VALUE)
        );
        assert_eq!(
            flags(desc(8, Some(u64::MAX))),
            Ok(MATCH_ON_LENGTH | MATCH_ON_VALUE)
        );
    }

    #[test]
    fn impossible_matches_are_rejected() {
        for bad in [
            desc(3, None),
            desc(16, None),
            desc(0, Some(1)),
            desc(1, Some(0x100)),
            desc(4, Some(1 << 32)),
        ] {
            assert!(match_data(bad).is_err(), "{bad:?}");
        }
    }
}
