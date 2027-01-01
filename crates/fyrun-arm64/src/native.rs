//! Execution boundary for a native backend borrowing the reference CPU.
//! Memory, live register state and translation results share a single entry lifetime.
use crate::atomic::{AtomicOp, ExclusiveMonitor};
pub use crate::decode::{ones, ror, sign};
pub use crate::exec::sys::SCTLR_TLB_MASK;
pub use crate::exit_profile::TOP_SLOW;
use crate::interp::Trap;
pub use crate::neon::exec_vector;
pub use crate::pauth::{PauthLayout, compute_pacga, compute_pauth, qarma5};
pub use crate::softtlb::{Mapping, SoftTlb, Tag};
pub use crate::state::DCZ_BS;
use crate::{
    AccessKind, CpuState, El0Trace, ExecutionStats, Interpreter, LocalIc, PauthPolicy, Platform,
};
use fyrun_memory::{GuestMemoryManager, RegionLease};
use fyrun_types::{BusAccessResult, Gpa, VmmError};

/// Disjoint borrows for a single dispatch. Native code may update registers
/// and counters but cannot replace the platform or mutate the reference TLB.
pub struct NativeEntry<'a, P> {
    pub cpu: &'a mut CpuState,
    pub stats: &'a mut ExecutionStats,
    pub platform: &'a P,
    pub soft: Option<&'a SoftTlb>,
    pub vcpu: u16,
    pub traced: bool,
}

impl<P> Interpreter<P> {
    #[inline]
    pub fn native_entry(&mut self) -> NativeEntry<'_, P> {
        NativeEntry {
            cpu: &mut self.cpu,
            stats: &mut self.stats,
            platform: &self.platform,
            soft: self.cache.as_ref(),
            vcpu: self.vcpu,
            traced: self.el0_trace.is_some(),
        }
    }
}

impl<P: Platform> Interpreter<P> {
    /// Resolve an aligned access without touching the data bus. Updated
    /// permissions, translation faults and Device mappings are handled by
    /// the reference instruction path before a native alias can be installed.
    pub fn native_data_pa(&mut self, va: u64, write: bool) -> Result<Option<u64>, VmmError> {
        let kind = if write {
            AccessKind::Write
        } else {
            AccessKind::Read
        };
        match self.translate_checked(va, kind, false, true) {
            Ok((pa, _)) => Ok(Some(pa)),
            Err(Trap::Host(err)) => Err(err),
            Err(_) => Ok(None),
        }
    }

    /// Return None on an architectural fault so the interpreter can inject it.
    pub fn translate_fetch(&mut self, pc: u64) -> Result<Option<u64>, VmmError> {
        match self.translate(pc, AccessKind::Fetch, false) {
            Ok((pa, _)) => Ok(Some(pa)),
            Err(Trap::Host(err)) => Err(err),
            Err(_) => Ok(None),
        }
    }

    pub fn soft_tlb(&self) -> Option<&SoftTlb> {
        self.cache.as_ref()
    }
    pub fn trace_sink(&self) -> Option<&El0Trace> {
        self.el0_trace.as_deref()
    }
    pub fn pauth_policy(&self) -> PauthPolicy {
        self.policy
    }
    pub fn tlbi_epoch(&self) -> u64 {
        self.tlbi_epoch
    }
    pub fn local_ic(&self) -> LocalIc {
        self.local_ic
    }
    pub fn writes_hit(&self, f: impl FnMut(u64) -> bool) -> bool {
        self.writes.hits(f)
    }
}

impl ExclusiveMonitor {
    fn native_rmw<T>(&self, pa: u64, bytes: u8, op: impl FnOnce() -> T) -> Result<T, VmmError> {
        self.with_atomic_ram(pa, u64::from(bytes), || Ok::<_, VmmError>(Some(op())))??
            .ok_or_else(|| VmmError::Device("native LSE returned no value".into()))
    }

    /// Execute a translated scalar LSE operation, including reservation invalidation
    /// on a failed comparison. Returns the zero-extended old value.
    ///
    /// # Safety
    /// `ptr` must point to naturally aligned, pinned read/write RAM backing
    /// `pa` for the entire call. The access must exclude code and be 1, 2, 4 or 8
    /// bytes wide. The caller must have released its native resident slot.
    #[inline]
    #[allow(unsafe_code)]
    pub unsafe fn native_lse(
        &self,
        pa: u64,
        ptr: *mut u8,
        op: AtomicOp,
        operand: u64,
        compare: u64,
        bytes: u8,
    ) -> Result<u64, VmmError> {
        debug_assert!(matches!(bytes, 1 | 2 | 4 | 8));
        self.native_rmw(pa, bytes, || {
            // SAFETY: The caller verified the pinned RAM access and width.
            unsafe { crate::atomic_ops::atomic_ram_op(ptr, op, operand, compare, bytes) }
        })
    }

    /// Execute a translated signed or unsigned atomic min/max.
    ///
    /// # Safety
    /// The alignment, RAM and resident requirements of [Self::native_lse] apply.
    #[allow(unsafe_code)]
    pub unsafe fn native_extrema(
        &self,
        pa: u64,
        ptr: *mut u8,
        operand: u64,
        bytes: u8,
        signed: bool,
        min: bool,
    ) -> Result<u64, VmmError> {
        let next = crate::atomic::extrema_update(operand, bytes, signed, min);
        self.native_rmw(pa, bytes, || {
            // SAFETY: The caller verified the pinned RAM access and width.
            unsafe { crate::atomic_ops::update(ptr, bytes, next) }
        })
    }

    /// Execute a translated pair CAS, invalidating reservations even on mismatch.
    ///
    /// # Safety
    /// The caller must release its resident and pin naturally aligned, non-code
    /// read/write RAM at `pa` for 8 or 16 bytes. The latter requires CMPXCHG16B.
    #[allow(unsafe_code)]
    pub unsafe fn native_casp(
        &self,
        pa: u64,
        ptr: *mut u8,
        expected: u128,
        desired: u128,
        bytes: u8,
    ) -> Result<u128, VmmError> {
        debug_assert!(matches!(bytes, 8 | 16));
        // SAFETY: The caller checked the mapping, alignment and host feature.
        self.native_rmw(pa, bytes, || unsafe {
            if bytes == 8 {
                u128::from(crate::atomic_ops::cas(
                    ptr,
                    expected as u64,
                    desired as u64,
                    8,
                ))
            } else {
                crate::atomic_ops::cas16(ptr, expected, desired)
            }
        })
    }

    /// Execute an already translated LDXR/STXR under the reservation gates.
    /// A load returns the value, a store returns its architectural status.
    ///
    /// # Safety
    /// `ptr` must point at the pinned RAM backing `pa` for the entire call.
    /// The access must be naturally aligned, 1/2/4/8 bytes wide and authorized
    /// for reading (load) or atomic update (store). Stores must exclude code.
    #[inline]
    #[allow(unsafe_code)]
    pub unsafe fn native_exclusive(
        &self,
        vcpu: usize,
        pa: u64,
        ptr: *mut u8,
        bytes: u8,
        store: Option<u64>,
    ) -> Result<u64, VmmError> {
        if let Some(desired) = store {
            let success = self.try_store(vcpu, pa, bytes.into(), |expected| {
                // SAFETY: The caller checked alignment, width and write access.
                let old = unsafe { crate::atomic_ops::cas(ptr, expected, desired, bytes) };
                Ok::<_, VmmError>(old == expected)
            })??;
            Ok(u64::from(!success))
        } else {
            self.record_with(vcpu, pa, bytes.into(), || {
                let mut buf = [0; 8];
                // SAFETY: The caller checked alignment, width and read access.
                unsafe { crate::atomic_ops::load_aligned(ptr, &mut buf[..usize::from(bytes)]) };
                Ok(u64::from_le_bytes(buf))
            })?
        }
    }
}

/// Native EL1 HVC #0 service. A successful call may change only X0, X2,
/// X3, the caller's keys and private PAC state. Never access guest memory,
/// reenter the engine or change power state. Declines and errors have no effects.
pub trait PacHvcFast: Send + Sync {
    fn handle_pac_hvc(
        &self,
        vcpu: u16,
        x: &mut [u64; 31],
        keys: &mut crate::PauthKeys,
    ) -> Result<bool, VmmError>;
}

/// The VMApple calls with the restricted PAC-only side effects.
pub fn is_pac_hvc_fn(id: u64) -> bool {
    matches!(
        id,
        0xc100_0000 | 0xc100_0001 | 0xc100_0003 | 0xc100_0004 | 0xc100_0005
    )
}

/// Return only contiguous, side-effect-free RAM. The physical bus must agree
/// with this range. DMA, external writers and remapping require quiescing
/// the CPU and calling invalidate_all before resumption.
pub trait JitPlatform: Platform {
    /// Opt in only when platform hooks never override core system registers.
    /// Keep this choice stable throughout a native entry, including trap transitions.
    const INLINE_CORE_REGS: bool = false;

    /// The handler remains bound for the engine lifetime, like the monitor.
    fn pac_hvc_fast(&self) -> Option<std::sync::Arc<dyn PacHvcFast>> {
        None
    }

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
pub struct Window {
    pub base: u64,
    pub len: usize,
    pub write: bool,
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
    pub fn window(&self) -> Window {
        match self {
            Self::Slice(gpa, data) => Window {
                base: gpa.0,
                len: data.len(),
                write: true,
            },
            Self::Lease(l) | Self::DualLease { ram: l, .. } => Self::lease_window(l),
        }
    }
    fn words(&self, pa: u64, max: usize, words: &mut Vec<u32>) -> Result<(), VmmError> {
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
    pub fn fetch_words(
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
        crate::leased_ram::ram_read_scalar(&self.0, pa, bytes)
    }
    fn write_ram_scalar(&mut self, pa: Gpa, bytes: &[u8]) -> Result<bool, VmmError> {
        crate::leased_ram::ram_write_scalar(&self.0, pa, bytes)
    }
    fn atomic_ram(
        &mut self,
        pa: Gpa,
        op: crate::atomic::AtomicOp,
        operand: u64,
        compare: u64,
        bytes: u8,
    ) -> Result<Option<u64>, VmmError> {
        crate::leased_ram::ram_atomic_rmw(&self.0, pa, op, operand, compare, bytes)
    }
}

impl JitPlatform for LeasedRam {
    const INLINE_CORE_REGS: bool = true;

    fn ram(&self) -> Option<Ram<'_>> {
        Some(Ram::Lease(&self.0))
    }
}
