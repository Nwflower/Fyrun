//! RAII partition handle, HRESULT mapping, and 16-byte-aligned register batches.

use std::mem::size_of;

use fyrun_types::VmmError;
use windows_sys::Win32::System::Hypervisor::*;

/// `HRESULT_FROM_WIN32(ERROR_INTERNAL_ERROR)`: Win10 19045 answers `WHvMapGpaRange` with it while
/// another partition of the same process still has guest memory mapped.
pub(crate) const HR_SECOND_MAPPED_PARTITION: i32 = 0x8007_054F_u32 as i32;
/// `HV_STATUS_INVALID_PARAMETER` surfaced as an HRESULT by `WinHvPlatform.dll`.
pub(crate) const HR_HV_INVALID_PARAMETER: i32 = 0xC035_0005_u32 as i32;
/// `HV_STATUS_FEATURE_UNAVAILABLE` surfaced as an HRESULT by `WinHvPlatform.dll`.
pub(crate) const HR_HV_FEATURE_UNAVAILABLE: i32 = 0xC035_0006_u32 as i32;
/// `WHV_E_UNKNOWN_PROPERTY`.
pub(crate) const HR_UNKNOWN_PROPERTY: i32 = 0x8037_0302_u32 as i32;
/// `WHV_E_INSUFFICIENT_BUFFER`.
pub(crate) const HR_INSUFFICIENT_BUFFER: i32 = 0x8037_0301_u32 as i32;

pub(crate) fn hv_err(op: &'static str, detail: impl Into<String>) -> VmmError {
    VmmError::HypervisorOp {
        op,
        detail: detail.into(),
    }
}

pub(crate) fn hr_err(op: &'static str, hr: i32) -> Result<(), VmmError> {
    if hr < 0 {
        Err(hv_err(op, format!("HRESULT=0x{hr:08x}")))
    } else {
        Ok(())
    }
}

/// Reports a failed teardown call from a `Drop` implementation, which cannot return it.
pub(crate) fn report_teardown(op: &'static str, hr: i32) {
    if hr < 0 {
        eprintln!("[fyrun-hypervisor-whp] {op} failed during teardown: HRESULT=0x{hr:08x}");
    }
}

/// Register values at the 16-byte alignment `WHV_REGISTER_VALUE` has in `WinHvPlatformDefs.h`.
///
/// `windows-sys` declares the union with 8-byte alignment, while `WinHvPlatform.dll` stores into
/// it with `movdqa`: a buffer at an address that is 8 mod 16 is an access violation.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub(crate) struct RegValues<const N: usize>(pub [WHV_REGISTER_VALUE; N]);

impl<const N: usize> Default for RegValues<N> {
    fn default() -> Self {
        Self([WHV_REGISTER_VALUE::default(); N])
    }
}

impl<const N: usize> RegValues<N> {
    pub(crate) fn from_u64s(values: [u64; N]) -> Self {
        Self(values.map(reg64))
    }

    /// Reads element `index` as a 64-bit register.
    pub(crate) fn u64_at(&self, index: usize) -> u64 {
        // SAFETY: every bit pattern is a valid `u64`, and the union is fully initialized.
        unsafe { self.0[index].Reg64 }
    }
}

pub(crate) fn reg64(value: u64) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE {
        Reg128: WHV_UINT128 {
            Anonymous: WHV_UINT128_0 {
                Low64: value,
                High64: 0,
            },
        },
    }
}

/// Exclusively owned WHP partition, deleted when the last VM, vCPU, or canceller drops.
pub(crate) struct Partition {
    pub(crate) handle: WHV_PARTITION_HANDLE,
}

impl Partition {
    pub(crate) fn create() -> Result<Self, VmmError> {
        let mut handle: WHV_PARTITION_HANDLE = 0;
        // SAFETY: `handle` is a writable out-pointer for the new partition handle.
        hr_err("WHvCreatePartition", unsafe {
            WHvCreatePartition(&mut handle)
        })?;
        Ok(Self { handle })
    }

    /// Sets a partition property and returns the raw HRESULT for callers probing support.
    pub(crate) fn try_set_property<T: Copy>(
        &self,
        code: WHV_PARTITION_PROPERTY_CODE,
        value: &[T],
    ) -> i32 {
        // SAFETY: the pointer and byte length describe exactly the live `value` slice.
        unsafe {
            WHvSetPartitionProperty(
                self.handle,
                code,
                value.as_ptr().cast(),
                size_of_val(value) as u32,
            )
        }
    }

    pub(crate) fn set_property<T: Copy>(
        &self,
        op: &'static str,
        code: WHV_PARTITION_PROPERTY_CODE,
        value: T,
    ) -> Result<(), VmmError> {
        hr_err(op, self.try_set_property(code, &[value]))
    }

    pub(crate) fn setup(&self) -> i32 {
        // SAFETY: `handle` is a live partition owned by `self`.
        unsafe { WHvSetupPartition(self.handle) }
    }

    pub(crate) fn try_get_regs<const N: usize>(
        &self,
        vcpu_id: u32,
        names: &[WHV_REGISTER_NAME; N],
        values: &mut RegValues<N>,
    ) -> i32 {
        // SAFETY: `names` and `values` both hold `N` elements and `values` is 16-byte aligned.
        unsafe {
            WHvGetVirtualProcessorRegisters(
                self.handle,
                vcpu_id,
                names.as_ptr(),
                N as u32,
                values.0.as_mut_ptr(),
            )
        }
    }

    pub(crate) fn try_set_regs<const N: usize>(
        &self,
        vcpu_id: u32,
        names: &[WHV_REGISTER_NAME; N],
        values: &RegValues<N>,
    ) -> i32 {
        // SAFETY: `names` and `values` both hold `N` initialized elements.
        unsafe {
            WHvSetVirtualProcessorRegisters(
                self.handle,
                vcpu_id,
                names.as_ptr(),
                N as u32,
                values.0.as_ptr(),
            )
        }
    }

    pub(crate) fn get_regs<const N: usize>(
        &self,
        op: &'static str,
        vcpu_id: u32,
        names: &[WHV_REGISTER_NAME; N],
    ) -> Result<RegValues<N>, VmmError> {
        let mut values = RegValues::default();
        hr_err(op, self.try_get_regs(vcpu_id, names, &mut values))?;
        Ok(values)
    }

    pub(crate) fn set_regs<const N: usize>(
        &self,
        op: &'static str,
        vcpu_id: u32,
        names: &[WHV_REGISTER_NAME; N],
        values: &RegValues<N>,
    ) -> Result<(), VmmError> {
        hr_err(op, self.try_set_regs(vcpu_id, names, values))
    }

    pub(crate) fn set_u64s<const N: usize>(
        &self,
        op: &'static str,
        vcpu_id: u32,
        names: &[WHV_REGISTER_NAME; N],
        values: [u64; N],
    ) -> Result<(), VmmError> {
        self.set_regs(op, vcpu_id, names, &RegValues::from_u64s(values))
    }
}

impl Drop for Partition {
    fn drop(&mut self) {
        // SAFETY: `handle` is uniquely owned and this is its only deletion.
        report_teardown("WHvDeletePartition", unsafe {
            WHvDeletePartition(self.handle)
        });
    }
}

/// Queries one fixed-size WHP capability.
pub(crate) fn capability(
    op: &'static str,
    code: WHV_CAPABILITY_CODE,
) -> Result<WHV_CAPABILITY, VmmError> {
    let mut value = WHV_CAPABILITY::default();
    let mut written = 0u32;
    // SAFETY: `value` is writable for the byte size passed alongside it.
    hr_err(op, unsafe {
        WHvGetCapability(
            code,
            (&raw mut value).cast(),
            size_of::<WHV_CAPABILITY>() as u32,
            &mut written,
        )
    })?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_batches_are_16_byte_aligned() {
        assert_eq!(align_of::<RegValues<1>>(), 16);
        assert_eq!(size_of::<RegValues<3>>(), 48);
    }

    #[test]
    fn hresult_failures_keep_their_code() {
        assert!(hr_err("op", 0).is_ok());
        assert_eq!(
            hr_err("op", HR_HV_INVALID_PARAMETER),
            Err(hv_err("op", "HRESULT=0xc0350005"))
        );
    }
}
