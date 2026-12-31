use crate::Platform;
use vmm_contracts::{BusAccessResult, Gpa, VmmError};
use vmm_core::memory::{GuestMemoryManager, RegionLease};

/// Return only contiguous, side-effect-free RAM. The physical bus must agree
/// with this range. DMA, external writers and remapping require quiescing
/// the CPU and calling invalidate_all before resumption.
pub trait JitPlatform: Platform {
    fn ram(&self) -> Option<Ram<'_>>;

    /// Optional secondary contiguous code-fetch region (for example VMApple
    /// firmware at `FW_BASE`) disjoint from primary `ram()`.
    ///
    /// `FastTlb` and native data accesses remain bound to primary `ram()`;
    /// this region is consulted only for instruction fetches outside `ram()`.
    fn firmware_ram(&self) -> Option<Ram<'_>> {
        None
    }
}

/// A fresh borrow is acquired for each entry. Native pointers never survive it.
pub enum Ram<'a> {
    Slice(Gpa, &'a mut [u8]),
    Lease(&'a RegionLease),
    /// Primary guest RAM lease paired with a secondary code-fetch lease.
    /// `FastTlb` and native data accesses bind only `ram`; `code` serves
    /// instruction fetches outside `ram`.
    DualLease {
        ram: &'a RegionLease,
        code: &'a RegionLease,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Window {
    pub base: u64,
    pub len: usize,
    pub write: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CodeWindows {
    pub primary: Window,
    pub secondary: Option<Window>,
}

impl CodeWindows {
    pub fn new(ram: &Ram<'_>, firmware: Option<&Ram<'_>>) -> Self {
        Self {
            primary: ram.window(),
            secondary: firmware
                .map(Ram::window)
                .or_else(|| ram.extra_code_window()),
        }
    }

    pub fn contains_fetch(self, pa: u64) -> bool {
        self.primary.index(pa, 4).is_some()
            || self.secondary.is_some_and(|w| w.index(pa, 4).is_some())
    }
}

impl Window {
    pub fn index(self, pa: u64, len: usize) -> Option<usize> {
        let index = pa.checked_sub(self.base)? as usize;
        (index.checked_add(len)? <= self.len).then_some(index)
    }
}

impl Ram<'_> {
    fn lease_window(l: &RegionLease) -> Window {
        Window {
            base: l.gpa().0,
            len: if l.prot().read { l.len() } else { 0 },
            write: l.prot().write,
        }
    }
    pub(super) fn window(&self) -> Window {
        match self {
            Self::Slice(gpa, data) => Window {
                base: gpa.0,
                len: data.len(),
                write: true,
            },
            Self::Lease(l) | Self::DualLease { ram: l, .. } => Self::lease_window(l),
        }
    }
    pub(super) fn extra_code_window(&self) -> Option<Window> {
        match self {
            Self::DualLease { code, .. } => Some(Self::lease_window(code)),
            Self::Slice(_, _) | Self::Lease(_) => None,
        }
    }
    pub(super) fn pointer(&mut self) -> *mut u8 {
        match self {
            Self::Slice(_, data) => data.as_mut_ptr(),
            Self::Lease(l) | Self::DualLease { ram: l, .. } => l.host_ptr(),
        }
    }
    pub(super) fn extra_code_pointer(&self, firmware: Option<&mut Ram<'_>>) -> Option<usize> {
        if let Some(fw) = firmware {
            return Some(fw.pointer() as usize);
        }
        match self {
            Self::DualLease { code, .. } => Some(code.host_ptr() as usize),
            Self::Slice(_, _) | Self::Lease(_) => None,
        }
    }
    pub(super) fn words(&self, pa: u64, max: usize, words: &mut Vec<u32>) -> Result<(), VmmError> {
        let window = self.window();
        for i in 0..max {
            let Some(addr) = pa.checked_add(4 * i as u64) else {
                break;
            };
            let Some(index) = window.index(addr, 4) else {
                break;
            };
            let mut bytes = [0; 4];
            match self {
                Self::Slice(_, data) => read_word_atomic(&data[index..index + 4], &mut bytes),
                Self::Lease(l) | Self::DualLease { ram: l, .. } => {
                    read_lease_word_atomic(l, addr, index, &mut bytes)?
                }
            }
            words.push(u32::from_le_bytes(bytes));
        }
        Ok(())
    }
    pub(super) fn fetch_words(
        &self,
        firmware: Option<&Ram<'_>>,
        pa: u64,
        max: usize,
        words: &mut Vec<u32>,
    ) -> Result<(), VmmError> {
        if self.window().index(pa, 4).is_some() {
            return self.words(pa, max, words);
        }
        if let Some(fw) = firmware {
            return if fw.window().index(pa, 4).is_some() {
                fw.words(pa, max, words)
            } else {
                Ok(())
            };
        }
        if let Self::DualLease { code, .. } = self {
            let fw = Ram::Lease(code);
            if fw.window().index(pa, 4).is_some() {
                return fw.words(pa, max, words);
            }
        }
        Ok(())
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
fn read_word_atomic(src: &[u8], dst: &mut [u8; 4]) {
    if (src.as_ptr() as usize).is_multiple_of(4) {
        // SAFETY: `src` is a live 4-byte slice with verified 4-byte alignment.
        unsafe { crate::atomic_ops::load_aligned(src.as_ptr(), dst) };
    } else {
        dst.copy_from_slice(src);
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn read_word_atomic(src: &[u8], dst: &mut [u8; 4]) {
    dst.copy_from_slice(src);
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
fn read_lease_word_atomic(
    lease: &RegionLease,
    pa: u64,
    index: usize,
    dst: &mut [u8; 4],
) -> Result<(), VmmError> {
    if !lease.prot().read {
        return Err(VmmError::MemoryMap(
            "guest RAM region is not readable".into(),
        ));
    }
    let ptr = lease.host_ptr().wrapping_add(index);
    if pa.is_multiple_of(4) {
        if !(ptr as usize).is_multiple_of(4) {
            return Err(VmmError::MemoryMap(
                "guest RAM backing is not naturally aligned for atomic access".into(),
            ));
        }
        // SAFETY: Caller verified `index + 4 <= lease.len()`, 4-byte aligned pinned readable RAM.
        unsafe { crate::atomic_ops::load_aligned(ptr, dst) };
        Ok(())
    } else {
        lease.read(index, dst)
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn read_lease_word_atomic(
    lease: &RegionLease,
    _pa: u64,
    index: usize,
    dst: &mut [u8; 4],
) -> Result<(), VmmError> {
    lease.read(index, dst)
}

/// RAM-only machine over one pinned region of the core memory manager.
pub struct LeasedRam(RegionLease);

impl LeasedRam {
    pub fn new(memory: &GuestMemoryManager, start: Gpa, len: usize) -> Result<Self, VmmError> {
        Ok(Self(memory.acquire_lease(start, len)?))
    }
    fn offset(&self, gpa: Gpa) -> Result<usize, VmmError> {
        gpa.0
            .checked_sub(self.0.gpa().0)
            .map(|v| v as usize)
            .ok_or_else(|| VmmError::MemoryMap("access below leased RAM".into()))
    }
}

impl Platform for LeasedRam {
    fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        self.0.read(self.offset(gpa)?, bytes)?;
        Ok(BusAccessResult::Handled)
    }
    fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.0.write(self.offset(gpa)?, bytes)?;
        Ok(BusAccessResult::Handled)
    }
    fn is_ram_pa(&self, pa: Gpa, len: usize) -> bool {
        let base = self.0.gpa().0;
        let end = base.saturating_add(self.0.len() as u64);
        pa.0 >= base
            && pa
                .0
                .checked_add(len as u64)
                .is_some_and(|access_end| access_end <= end)
    }
    fn read_ram_scalar(&mut self, pa: Gpa, bytes: &mut [u8]) -> Result<bool, VmmError> {
        crate::platform::ram_read_scalar(&self.0, pa, bytes)
    }
    fn write_ram_scalar(&mut self, pa: Gpa, bytes: &[u8]) -> Result<bool, VmmError> {
        crate::platform::ram_write_scalar(&self.0, pa, bytes)
    }
    fn atomic_ram(
        &mut self,
        pa: Gpa,
        op: crate::atomic::AtomicOp,
        operand: u64,
        compare: u64,
        bytes: u8,
    ) -> Result<Option<u64>, VmmError> {
        crate::platform::ram_atomic_rmw(&self.0, pa, op, operand, compare, bytes)
    }
}

impl JitPlatform for LeasedRam {
    fn ram(&self) -> Option<Ram<'_>> {
        Some(Ram::Lease(&self.0))
    }
}
