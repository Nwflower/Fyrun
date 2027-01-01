//! Platform bus and architectural event facade for ARM64 execution.
use crate::atomic::{AtomicOp, ExclusiveMonitor};
use crate::coherence::TlbiBroadcast;
use crate::{HvcOutcome, Invalidate};
use fyrun_types::{BusAccessResult, Gpa, GuestMemory, VmmError};
use std::sync::Arc;
use std::sync::atomic::AtomicU32;

/// Read-only timer access for native code. Clock updates and IRQ delivery stay on the board.
pub trait CounterSource: Send + Sync {
    fn now(&self) -> Result<u64, VmmError>;
    fn read_sysreg(&self, vcpu: u16, id: u16) -> Result<Option<u64>, VmmError>;
}

/// Opt-in contract for a whole native entry. Both accelerated modes leave
/// TPIDR* to the core. Retired also leaves CNTFRQ and CNTPCT to the core
/// and uses the default cntvct. Timer delegates timer reads to this device.
pub enum CntvctFastPath {
    Slow,
    Retired,
    Timer(Arc<dyn CounterSource>),
}

/// Physical bus. Unmapped/Fault signal a guest external abort. Err is a host failure.
/// A machine may route RAM through GuestMemory and MMIO through its physical bus.
pub trait Platform {
    fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError>;
    fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError>;
    fn cntvct(&mut self, _vcpu: u16, retired: u64) -> Result<u64, VmmError> {
        Ok(retired)
    }
    /// Custom clocks and sysreg hooks must be honored unless explicitly opted in.
    fn cntvct_fast_path(&self) -> CntvctFastPath {
        CntvctFastPath::Slow
    }
    fn hvc(
        &mut self,
        _vcpu: u16,
        _imm: u16,
        _registers: &mut [u64; 31],
    ) -> Result<HvcOutcome, VmmError> {
        Ok(HvcOutcome::Exit)
    }
    fn hvc_with_pauth(
        &mut self,
        vcpu: u16,
        imm: u16,
        registers: &mut [u64; 31],
        _pauth: &mut crate::PauthKeys,
    ) -> Result<HvcOutcome, VmmError> {
        self.hvc(vcpu, imm, registers)
    }
    fn smc(
        &mut self,
        vcpu: u16,
        imm: u16,
        registers: &mut [u64; 31],
    ) -> Result<HvcOutcome, VmmError> {
        self.hvc(vcpu, imm, registers)
    }
    /// SMC cannot modify the caller's keys. A platform starting another vCPU
    /// may copy the caller state synchronously while handling this instruction.
    fn smc_with_pauth(
        &mut self,
        vcpu: u16,
        imm: u16,
        registers: &mut [u64; 31],
        _pauth: &crate::PauthKeys,
    ) -> Result<HvcOutcome, VmmError> {
        self.smc(vcpu, imm, registers)
    }
    /// Platform-owned system register read (ICC_*_EL1, Generic Timer). `None` falls back to core.
    fn sysreg_read(&mut self, _vcpu: u16, _id: u16) -> Result<Option<u64>, VmmError> {
        Ok(None)
    }
    /// Platform-owned system register write. `true` means the write was consumed.
    fn sysreg_write(&mut self, _vcpu: u16, _id: u16, _value: u64) -> Result<bool, VmmError> {
        Ok(false)
    }
    /// Peeks the highest-priority pending Group 1 IRQ without acknowledging it.
    fn pending_irq(&mut self, _vcpu: u16) -> Result<Option<u32>, VmmError> {
        Ok(None)
    }
    /// Platforms without a GIC default to no FIQ. Machine wrappers that
    /// forward the shared interrupt flag and ICC registers can peek HPPIR0.
    fn pending_fiq(&mut self, vcpu: u16) -> Result<Option<u32>, VmmError> {
        if self
            .irq_flag(vcpu)
            .is_some_and(|f| f.load(std::sync::atomic::Ordering::Acquire) & 2 != 0)
        {
            return Ok(self
                .sysreg_read(vcpu, crate::arch::ICC_HPPIR0_EL1)?
                .filter(|&id| id < u64::from(crate::arch::NUM_INTID))
                .map(|id| id as u32));
        }
        Ok(None)
    }
    fn isr_el1(&mut self, vcpu: u16) -> Result<u64, VmmError> {
        if let Some(status) = self.sysreg_read(vcpu, crate::arch::ISR_EL1)? {
            return Ok(status);
        }
        let irq = self.pending_irq(vcpu)?.is_some();
        let fiq = self.pending_fiq(vcpu)?.is_some();
        Ok((u64::from(irq) << 7) | (u64::from(fiq) << 6))
    }
    /// WFI hint. `true` means the vCPU woke immediately and must not exit to the host.
    fn wfi(&mut self, _vcpu: u16) -> Result<bool, VmmError> {
        Ok(false)
    }
    /// Per-vCPU atomic pending-IRQ hint for inline Tier1/Tier2 JIT guards.
    fn irq_flag(&self, _vcpu: u16) -> Option<Arc<AtomicU32>> {
        None
    }
    /// Per-vCPU atomic hint for the `MRS Xt, ISR_EL1` JIT fast path.
    /// `flag & 0x7 == 0` (no IRQ, FIQ, or pending LPI) must imply `isr_el1(vcpu) == Ok(0)`.
    fn isr_flag(&self, _vcpu: u16) -> Option<Arc<AtomicU32>> {
        None
    }
    /// Shared cross-vCPU exclusive reservation monitor (`None` uses per-vCPU local monitor).
    fn exclusive_monitor(&self) -> Option<&Arc<ExclusiveMonitor>> {
        None
    }
    /// Returns `true` when `[pa, pa + len)` lies entirely inside ordinary guest RAM.
    /// Exclusive and LSE atomic instructions Data-Abort before touching non-RAM MMIO.
    fn is_ram_pa(&self, _pa: Gpa, _len: usize) -> bool {
        false
    }
    /// Returns `true` when multiple vCPUs execute concurrently against shared guest RAM.
    fn is_smp(&self) -> bool {
        false
    }
    /// Reads a naturally aligned 1/2/4/8-byte scalar directly from guest RAM with single-copy
    /// atomicity. Returns `Ok(false)` to fall back to `read()`.
    fn read_ram_scalar(&mut self, _pa: Gpa, _bytes: &mut [u8]) -> Result<bool, VmmError> {
        Ok(false)
    }
    /// Writes a naturally aligned 1/2/4/8-byte scalar directly to guest RAM with single-copy
    /// atomicity. Returns `Ok(false)` to fall back to `write()`.
    fn write_ram_scalar(&mut self, _pa: Gpa, _bytes: &[u8]) -> Result<bool, VmmError> {
        Ok(false)
    }
    /// Performs a hardware-atomic LSE operation directly on pinned guest RAM when available.
    /// Returns `Ok(Some(old_value))` if handled, `Ok(None)` to fall back to `read`/`write`.
    fn atomic_ram(
        &mut self,
        _pa: Gpa,
        _op: AtomicOp,
        _operand: u64,
        _compare: u64,
        _bytes: u8,
    ) -> Result<Option<u64>, VmmError> {
        Ok(None)
    }
    /// Performs a single-copy hardware-atomic 8-byte or 16-byte pair CAS (`CASP`/`STXP`) on
    /// pinned guest RAM when available. Returns `Ok(Some(old_value))` if handled, `Ok(None)` to
    /// fall back to `read`/`write`.
    fn cas_pair_ram(
        &mut self,
        _pa: Gpa,
        _expected: u128,
        _desired: u128,
        _bytes: u8,
    ) -> Result<Option<u128>, VmmError> {
        Ok(None)
    }
    /// Broadcasts an inner-shareable `TLBI *IS` invalidation to sibling vCPUs.
    fn tlbi_broadcast(&self, _kind: Invalidate, _operand: u64) {}
    /// Broadcasts an inner-shareable `IC` invalidation (`pa = None` for `IALLUIS`).
    fn ic_broadcast(&self, _pa: Option<u64>) {}
    /// Shared `TLBI *IS` / `IC` broadcast receiver for SMP vCPU loops.
    fn tlbi_sync(&self) -> Option<&Arc<TlbiBroadcast>> {
        None
    }
}

/// Adapter for a RAM-only machine. GuestMemory errors propagate unchanged.
impl<T: GuestMemory + ?Sized> Platform for &T {
    fn cntvct_fast_path(&self) -> CntvctFastPath {
        CntvctFastPath::Retired
    }
    fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        self.read_gpa(gpa, bytes)?;
        Ok(BusAccessResult::Handled)
    }
    fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.write_gpa(gpa, bytes)?;
        Ok(BusAccessResult::Handled)
    }
    fn is_ram_pa(&self, _pa: Gpa, _len: usize) -> bool {
        true
    }
    #[cfg(target_arch = "x86_64")]
    fn read_ram_scalar(&mut self, pa: Gpa, bytes: &mut [u8]) -> Result<bool, VmmError> {
        let len = bytes.len();
        if !matches!(len, 1 | 2 | 4 | 8) || !pa.0.is_multiple_of(len as u64) {
            return Ok(false);
        }
        let slice = self.pin_range(pa, len)?;
        crate::atomic_ops::pinned_read_scalar(&slice, 0, bytes)
    }
    #[cfg(target_arch = "x86_64")]
    fn write_ram_scalar(&mut self, pa: Gpa, bytes: &[u8]) -> Result<bool, VmmError> {
        let len = bytes.len();
        if !matches!(len, 1 | 2 | 4 | 8) || !pa.0.is_multiple_of(len as u64) {
            return Ok(false);
        }
        let slice = self.pin_range(pa, len)?;
        crate::atomic_ops::pinned_write_scalar(&slice, 0, bytes)
    }
    #[cfg(target_arch = "x86_64")]
    fn atomic_ram(
        &mut self,
        pa: Gpa,
        op: AtomicOp,
        operand: u64,
        compare: u64,
        bytes: u8,
    ) -> Result<Option<u64>, VmmError> {
        if !matches!(bytes, 1 | 2 | 4 | 8) || !pa.0.is_multiple_of(u64::from(bytes)) {
            return Ok(None);
        }
        let slice = self.pin_range(pa, usize::from(bytes))?;
        crate::atomic_ops::pinned_atomic_rmw(&slice, 0, op, operand, compare, bytes)
    }
    #[cfg(target_arch = "x86_64")]
    fn cas_pair_ram(
        &mut self,
        pa: Gpa,
        expected: u128,
        desired: u128,
        bytes: u8,
    ) -> Result<Option<u128>, VmmError> {
        if !matches!(bytes, 8 | 16) || !pa.0.is_multiple_of(u64::from(bytes)) {
            return Ok(None);
        }
        let slice = self.pin_range(pa, usize::from(bytes))?;
        crate::atomic_ops::pinned_cas_pair(&slice, 0, expected, desired, bytes)
    }
}
