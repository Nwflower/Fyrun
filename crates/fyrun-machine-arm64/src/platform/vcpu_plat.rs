//! Per-vCPU `Platform` / `JitPlatform` handle and hardware-atomic RAM operations for SMP.
use super::Arm64AddressMap;
use super::psci::{PSCI_CPU_ON, PSCI_CPU_ON_64, Psci};
use super::rtc::Pl031;
use super::timer::{CNTFRQ_EL0, GenericTimer};
use crate::atomic::{AtomicOp, ExclusiveMonitor};
use crate::gic::GicV3;
use crate::smp::{TlbiBroadcast, VcpuWake};
use crate::{HvcOutcome, Invalidate, Platform};
use fyrun_core::bus::DeviceBus;
use fyrun_memory::{GuestMemoryManager, RegionLease};
use fyrun_types::{BusAccessResult, Gpa, GuestMemory, VmmError};
use std::sync::Arc;
use std::sync::atomic::AtomicU32;

use crate::leased_ram::{lease_cas_pair, ram_atomic_rmw, ram_read_scalar, ram_write_scalar};

pub(crate) fn fallback_access(err: VmmError) -> Result<BusAccessResult, VmmError> {
    match err {
        VmmError::MemoryMap(msg) if msg.contains("unmapped guest GPA") => {
            Ok(BusAccessResult::Unmapped)
        }
        other => Err(other),
    }
}

pub type Arm64VcpuPlatform = PlatformContext;

/// One RAM lease per executor. A standalone machine advances virtual time
/// itself, while an SMP runner coordinates WFI across its vCPU handles.
pub struct PlatformContext {
    pub(super) standalone: bool,
    pub(super) addr_map: Arm64AddressMap,
    pub(crate) ram_base: u64,
    pub(crate) ram_size: u64,
    pub(crate) vcpu_count: u16,
    pub(crate) memory: Arc<GuestMemoryManager>,
    pub(crate) bus: Arc<DeviceBus>,
    pub(crate) gic: Arc<GicV3>,
    pub(crate) timer: Arc<GenericTimer>,
    pub(crate) rtc: Arc<Pl031>,
    pub(crate) psci: Arc<Psci>,
    pub(crate) monitor: Arc<ExclusiveMonitor>,
    pub(crate) tlbi: Arc<TlbiBroadcast>,
    pub(crate) wake: Arc<VcpuWake>,
    pub(crate) ram_lease: RegionLease,
    pub(super) fw_lease: Option<RegionLease>,
    // Retained for machine.rs struct literal compatibility; dual-window JIT never switches windows.
    #[allow(dead_code)]
    pub(super) fw_window: bool,
}

impl PlatformContext {
    fn psci_call(
        &mut self,
        vcpu: u16,
        imm: u16,
        registers: &mut [u64; 31],
        caller: Option<&crate::PauthKeys>,
    ) -> Result<HvcOutcome, VmmError> {
        if imm != 0 {
            return Ok(HvcOutcome::Exit);
        }
        let fn_id = registers[0];
        let outcome = self.psci.handle_call(vcpu, registers, caller)?;
        match outcome {
            HvcOutcome::SystemOff | HvcOutcome::SystemReset => self.monitor.clear_all()?,
            HvcOutcome::CpuOff => {
                self.monitor.clear_vcpu(usize::from(vcpu))?;
                self.timer.quiesce_vcpu(vcpu)?;
            }
            _ => {}
        }
        if matches!(fn_id, PSCI_CPU_ON | PSCI_CPU_ON_64) && registers[0] == 0 {
            self.wake.notify_all();
        }
        Ok(outcome)
    }

    pub(super) fn fork(&self) -> Result<Self, VmmError> {
        Ok(Self {
            standalone: false,
            addr_map: self.addr_map,
            ram_base: self.ram_base,
            ram_size: self.ram_size,
            vcpu_count: self.vcpu_count,
            memory: self.memory.clone(),
            bus: self.bus.clone(),
            gic: self.gic.clone(),
            timer: self.timer.clone(),
            rtc: self.rtc.clone(),
            psci: self.psci.clone(),
            monitor: self.monitor.clone(),
            tlbi: self.tlbi.clone(),
            wake: self.wake.clone(),
            fw_window: self.fw_window,
            fw_lease: self
                .fw_lease
                .as_ref()
                .map(|l| self.memory.acquire_lease(l.gpa(), l.len()))
                .transpose()?,
            ram_lease: self
                .memory
                .acquire_lease(self.ram_lease.gpa(), self.ram_lease.len())?,
        })
    }
    pub fn gic(&self) -> &Arc<GicV3> {
        &self.gic
    }
    pub fn timer(&self) -> &Arc<GenericTimer> {
        &self.timer
    }
    pub fn rtc(&self) -> &Arc<Pl031> {
        &self.rtc
    }
    fn lease_for(&self, pa: Gpa) -> &RegionLease {
        self.fw_lease
            .as_ref()
            .filter(|l| pa.0.wrapping_sub(l.gpa().0) < l.len() as u64)
            .unwrap_or(&self.ram_lease)
    }
    fn in_ram(&self, gpa: Gpa, len: usize) -> bool {
        gpa.0
            .checked_sub(self.ram_base)
            .and_then(|offset| offset.checked_add(len as u64))
            .is_some_and(|end| end <= self.ram_size)
    }
}

impl Platform for PlatformContext {
    fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        if self.in_ram(gpa, bytes.len()) {
            self.memory.read_gpa(gpa, bytes)?;
            return Ok(BusAccessResult::Handled);
        }
        let status = self.bus.mmio_read(gpa, bytes);
        if status != BusAccessResult::Unmapped {
            return Ok(status);
        }
        match self.memory.read_gpa(gpa, bytes) {
            Ok(()) => Ok(BusAccessResult::Handled),
            Err(err) => fallback_access(err),
        }
    }
    fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError> {
        if self.in_ram(gpa, bytes.len()) {
            self.memory.write_gpa(gpa, bytes)?;
            return Ok(BusAccessResult::Handled);
        }
        // SMP attaches at runner creation. Standalone machines also need the
        // rising-edge notification when MMIO unmasks a pending interrupt.
        if self.standalone && self.addr_map.is_gic_write(gpa.0) {
            self.gic.attach_wake(&self.wake);
        }
        let status = self.bus.mmio_write(gpa, bytes);
        if status != BusAccessResult::Unmapped {
            return Ok(status);
        }
        match self.memory.write_gpa(gpa, bytes) {
            Ok(()) => Ok(BusAccessResult::Handled),
            Err(err) => fallback_access(err),
        }
    }
    fn cntvct(&mut self, _vcpu: u16, _retired: u64) -> Result<u64, VmmError> {
        self.timer.now()
    }
    fn cntvct_fast_path(&self) -> crate::CntvctFastPath {
        crate::CntvctFastPath::Timer(self.timer.clone())
    }
    fn hvc(
        &mut self,
        vcpu: u16,
        imm: u16,
        registers: &mut [u64; 31],
    ) -> Result<HvcOutcome, VmmError> {
        self.psci_call(vcpu, imm, registers, None)
    }
    fn smc_with_pauth(
        &mut self,
        vcpu: u16,
        imm: u16,
        registers: &mut [u64; 31],
        pauth: &crate::PauthKeys,
    ) -> Result<HvcOutcome, VmmError> {
        self.psci_call(vcpu, imm, registers, Some(pauth))
    }
    fn hvc_with_pauth(
        &mut self,
        vcpu: u16,
        imm: u16,
        registers: &mut [u64; 31],
        pauth: &mut crate::PauthKeys,
    ) -> Result<HvcOutcome, VmmError> {
        if imm == 0 && self.psci.pac_hvc(vcpu, registers, pauth)? {
            return Ok(HvcOutcome::Continue);
        }
        self.psci_call(vcpu, imm, registers, Some(pauth))
    }
    fn sysreg_read(&mut self, vcpu: u16, id: u16) -> Result<Option<u64>, VmmError> {
        if let Some(value) = self.gic.sysreg_read(vcpu, id)? {
            return Ok(Some(value));
        }
        self.timer.read_sysreg(vcpu, id)
    }
    fn sysreg_write(&mut self, vcpu: u16, id: u16, value: u64) -> Result<bool, VmmError> {
        if self.gic.sysreg_write(vcpu, id, value)? {
            return Ok(true);
        }
        let handled = self.timer.write_sysreg(vcpu, id, value)?;
        // Only the shared counter frequency changes other CPUs' wait durations.
        if id == CNTFRQ_EL0 && value != 0 && !self.standalone {
            self.wake.notify_all();
        }
        Ok(handled)
    }
    fn pending_irq(&mut self, vcpu: u16) -> Result<Option<u32>, VmmError> {
        self.gic.pending_irq(vcpu)
    }
    fn pending_fiq(&mut self, vcpu: u16) -> Result<Option<u32>, VmmError> {
        self.gic.pending_fiq(vcpu)
    }
    fn isr_el1(&mut self, vcpu: u16) -> Result<u64, VmmError> {
        self.gic.isr_el1(vcpu)
    }
    fn wfi(&mut self, vcpu: u16) -> Result<bool, VmmError> {
        if self.isr_el1(vcpu)? != 0 {
            return Ok(true);
        }
        if !self.standalone && (self.vcpu_count > 1 || self.timer.realtime()?) {
            return Ok(false);
        }
        for _ in 0..8 {
            self.timer.sync_all_lines()?;
            self.rtc.sync()?;
            if self.isr_el1(vcpu)? != 0 {
                return Ok(true);
            }
            let next = match (
                self.timer.next_future_deadline_tick()?,
                self.rtc.next_future_alarm_tick()?,
            ) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let Some(tick) = next else {
                return Ok(false);
            };
            self.timer.advance_to_tick(tick)?;
            self.rtc.sync()?;
        }
        Ok(self.isr_el1(vcpu)? != 0)
    }
    fn irq_flag(&self, vcpu: u16) -> Option<Arc<AtomicU32>> {
        self.gic.irq_flag(vcpu)
    }
    fn isr_flag(&self, vcpu: u16) -> Option<Arc<AtomicU32>> {
        self.gic.isr_flag(vcpu)
    }
    fn exclusive_monitor(&self) -> Option<&Arc<ExclusiveMonitor>> {
        Some(&self.monitor)
    }
    fn is_ram_pa(&self, pa: Gpa, len: usize) -> bool {
        let l = self.lease_for(pa);
        len > 0
            && (pa.0.wrapping_sub(l.gpa().0).saturating_add(len as u64) <= l.len() as u64
                || self.memory.acquire_lease(pa, len).is_ok())
    }
    fn is_smp(&self) -> bool {
        self.vcpu_count > 1
    }
    fn read_ram_scalar(&mut self, pa: Gpa, bytes: &mut [u8]) -> Result<bool, VmmError> {
        if ram_read_scalar(self.lease_for(pa), pa, bytes)? {
            return Ok(true);
        }
        // BAR2 and pool slices can move. Pin only for this access, never across instructions.
        match self.memory.acquire_lease(pa, bytes.len()) {
            Ok(lease) => ram_read_scalar(&lease, pa, bytes),
            Err(_) => Ok(false),
        }
    }
    fn write_ram_scalar(&mut self, pa: Gpa, bytes: &[u8]) -> Result<bool, VmmError> {
        if ram_write_scalar(self.lease_for(pa), pa, bytes)? {
            return Ok(true);
        }
        match self.memory.acquire_lease(pa, bytes.len()) {
            Ok(lease) => ram_write_scalar(&lease, pa, bytes),
            Err(_) => Ok(false),
        }
    }
    fn atomic_ram(
        &mut self,
        pa: Gpa,
        op: AtomicOp,
        operand: u64,
        compare: u64,
        bytes: u8,
    ) -> Result<Option<u64>, VmmError> {
        let rmw = |lease: &RegionLease| ram_atomic_rmw(lease, pa, op, operand, compare, bytes);
        if let Some(old) = rmw(self.lease_for(pa))? {
            return Ok(Some(old));
        }
        match self.memory.acquire_lease(pa, usize::from(bytes)) {
            Ok(lease) => rmw(&lease),
            Err(_) => Ok(None),
        }
    }
    fn cas_pair_ram(
        &mut self,
        pa: Gpa,
        expected: u128,
        desired: u128,
        bytes: u8,
    ) -> Result<Option<u128>, VmmError> {
        let cas = |l: &RegionLease| lease_cas_pair(l, pa, expected, desired, bytes);
        if let Some(old) = cas(self.lease_for(pa))? {
            return Ok(Some(old));
        }
        match self.memory.acquire_lease(pa, usize::from(bytes)) {
            Ok(lease) => cas(&lease),
            Err(_) => Ok(None),
        }
    }
    fn tlbi_broadcast(&self, kind: Invalidate, operand: u64) {
        self.tlbi.broadcast_tlbi(kind, operand);
    }
    fn ic_broadcast(&self, pa: Option<u64>) {
        self.tlbi.broadcast_ic(pa);
    }
    fn tlbi_sync(&self) -> Option<&Arc<TlbiBroadcast>> {
        Some(&self.tlbi)
    }
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
impl fyrun_jit::JitPlatform for PlatformContext {
    const INLINE_CORE_REGS: bool = true;

    fn pac_hvc_fast(&self) -> Option<Arc<dyn fyrun_arm64::native::PacHvcFast>> {
        self.psci.fast_handler()
    }

    fn ram(&self) -> Option<fyrun_jit::Ram<'_>> {
        Some(match &self.fw_lease {
            Some(fw) => fyrun_jit::Ram::DualLease {
                ram: &self.ram_lease,
                code: fw,
            },
            None => fyrun_jit::Ram::Lease(&self.ram_lease),
        })
    }
    fn firmware_ram(&self) -> Option<fyrun_jit::Ram<'_>> {
        self.fw_lease.as_ref().map(fyrun_jit::Ram::Lease)
    }
}

fn mmio_err(gpa: u64, kind: &str, status: BusAccessResult) -> VmmError {
    VmmError::Device(format!("MMIO {kind} {gpa:#x} not handled: {status:?}"))
}

impl super::Arm64Machine {
    fn read_mmio<const N: usize>(&mut self, gpa: u64) -> Result<[u8; N], VmmError> {
        let mut buf = [0u8; N];
        let s = self.read(Gpa(gpa), &mut buf)?;
        (s == BusAccessResult::Handled)
            .then_some(buf)
            .ok_or_else(|| mmio_err(gpa, "read", s))
    }
    fn write_mmio(&mut self, gpa: u64, bytes: &[u8]) -> Result<(), VmmError> {
        let s = self.write(Gpa(gpa), bytes)?;
        (s == BusAccessResult::Handled)
            .then_some(())
            .ok_or_else(|| mmio_err(gpa, "write", s))
    }
    pub fn read_u8(&mut self, gpa: u64) -> Result<u8, VmmError> {
        Ok(self.read_mmio::<1>(gpa)?[0])
    }
    pub fn write_u8(&mut self, gpa: u64, value: u8) -> Result<(), VmmError> {
        self.write_mmio(gpa, &[value])
    }
    pub fn read_u16(&mut self, gpa: u64) -> Result<u16, VmmError> {
        Ok(u16::from_le_bytes(self.read_mmio(gpa)?))
    }
    pub fn write_u16(&mut self, gpa: u64, value: u16) -> Result<(), VmmError> {
        self.write_mmio(gpa, &value.to_le_bytes())
    }
    pub fn read_u32(&mut self, gpa: u64) -> Result<u32, VmmError> {
        Ok(u32::from_le_bytes(self.read_mmio(gpa)?))
    }
    pub fn write_u32(&mut self, gpa: u64, value: u32) -> Result<(), VmmError> {
        self.write_mmio(gpa, &value.to_le_bytes())
    }
    pub fn read_u64(&mut self, gpa: u64) -> Result<u64, VmmError> {
        Ok(u64::from_le_bytes(self.read_mmio(gpa)?))
    }
    pub fn write_u64(&mut self, gpa: u64, value: u64) -> Result<(), VmmError> {
        self.write_mmio(gpa, &value.to_le_bytes())
    }
}
