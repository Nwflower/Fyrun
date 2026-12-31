//! WFI scheduling for deterministic replay and interactive host-clock runs.
use super::{Arm64SmpRunner, VcpuWake, runner::SmpSync};
use crate::ExitReason;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use vmm_contracts::VmmError;

struct WorkerExitGuard<'a> {
    exited: &'a AtomicU64,
    jump_lock: &'a Mutex<()>,
    wake: &'a VcpuWake,
    bit: u64,
}

impl SmpSync<'_> {
    pub(super) fn worker_exit_guard<'a>(&'a self, vcpu: u16, wake: &'a VcpuWake) -> impl Drop + 'a {
        WorkerExitGuard {
            exited: self.exited_mask,
            jump_lock: self.wfi_jump_lock,
            wake,
            bit: 1u64 << vcpu,
        }
    }
}

impl Drop for WorkerExitGuard<'_> {
    fn drop(&mut self) {
        // Worker lifetime is per run. Budget exhaustion leaves PSCI power intact.
        {
            let _lock = self.jump_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.exited.fetch_or(self.bit, Ordering::AcqRel);
        }
        self.wake.notify_all();
    }
}

struct WfiParkGuard<'a> {
    mask: &'a AtomicU64,
    jump_lock: &'a Mutex<()>,
    bit: u64,
}

impl<'a> WfiParkGuard<'a> {
    fn park(mask: &'a AtomicU64, jump_lock: &'a Mutex<()>, vcpu: u16) -> Self {
        let bit = 1u64 << vcpu;
        mask.fetch_or(bit, Ordering::AcqRel);
        Self {
            mask,
            jump_lock,
            bit,
        }
    }
}

impl Drop for WfiParkGuard<'_> {
    fn drop(&mut self) {
        // No worker may resume guest execution during a deadline jump.
        let _lock = self.jump_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.mask.fetch_and(!self.bit, Ordering::AcqRel);
    }
}

#[derive(PartialEq, Eq)]
enum IdleState {
    Runnable,
    AllParked,
    BudgetExhausted,
}

impl Arm64SmpRunner<'_> {
    pub(super) fn advance_deterministic_slice(
        &self,
        vcpu: u16,
        retired: u64,
        sync: &SmpSync<'_>,
    ) -> Result<(), VmmError> {
        if self.realtime || retired == 0 {
            return Ok(());
        }
        // Only the lowest runnable CPU contributes to the shared counter.
        let psci = self.machine.psci();
        let exited = sync.exited_mask.load(Ordering::Acquire);
        // The BSP stops the whole session before publishing its exit. A
        // trailing AP batch ran concurrently with it and cannot inherit time.
        if exited & 1 != 0 {
            return Ok(());
        }
        let parked = sync.wfi_mask.load(Ordering::Acquire) | exited;
        for lower in 0..vcpu {
            if parked & (1u64 << lower) == 0 && psci.is_online(lower)? {
                return Ok(());
            }
        }
        if psci.is_online(vcpu)?
            && self
                .machine
                .timer()
                .advance_deterministic_retired(retired)?
        {
            // Both devices drive GicV3::refresh_flags, which notifies the
            // attached wake hub on rising IRQ and FIQ pending flags.
            self.machine.rtc().sync()?;
        }
        Ok(())
    }

    pub(super) fn deterministic_wfi(
        &self,
        vcpu: u16,
        sync: &SmpSync<'_>,
        wait: Duration,
    ) -> Result<Option<ExitReason>, VmmError> {
        let m = self.machine;
        let wake = m.wake();
        let _park = WfiParkGuard::park(sync.wfi_mask, sync.wfi_jump_lock, vcpu);
        loop {
            let seq = wake.current_seq();
            if m.gate.paused() || wake.is_stopped() || m.gic().isr_el1(vcpu)? != 0 {
                return Ok(None);
            }
            {
                // Park bits can only be added until we release this lock.
                // A successful CPU_ON also changes the wake sequence, so
                // discard an online scan spanning a power-state handoff.
                let _lock = sync
                    .wfi_jump_lock
                    .lock()
                    .map_err(|_| VmmError::Device("WFI clock jump lock poisoned".into()))?;
                let exited = sync.exited_mask.load(Ordering::Acquire);
                let state = self.online_state(sync.wfi_mask, exited)?;
                if state != IdleState::Runnable
                    && wake.current_seq() == seq
                    && !wake.is_stopped()
                    && !m.gate.paused()
                {
                    if self.advance_smp_clock(exited)? {
                        continue;
                    }
                    if state == IdleState::BudgetExhausted && wake.current_seq() == seq {
                        return Ok(Some(ExitReason::Budget));
                    }
                }
            }
            // A host timeout only retries the predicates, never resumes the guest.
            wake.wait_since(seq, wait)?;
            if !wake.is_stopped() && !m.gate.paused() {
                self.service_host(vcpu)?;
            }
        }
    }

    // An exited worker cannot service its own PPI or send a future SGI.
    // Any live runnable CPU still takes precedence over budget exhaustion.
    fn online_state(&self, wfi_mask: &AtomicU64, exited: u64) -> Result<IdleState, VmmError> {
        let m = self.machine;
        let parked = wfi_mask.load(Ordering::Acquire);
        let mut state = IdleState::AllParked;
        for id in 0..m.config().vcpu_count {
            if !m.psci().is_online(id)? {
                continue;
            }
            let bit = 1u64 << id;
            if exited & bit != 0 {
                state = IdleState::BudgetExhausted;
            } else if parked & bit == 0 || m.gic().isr_el1(id)? != 0 {
                return Ok(IdleState::Runnable);
            }
        }
        Ok(state)
    }

    fn advance_smp_clock(&self, exited: u64) -> Result<bool, VmmError> {
        let timer = self.machine.timer();
        let rtc = self.machine.rtc();
        let psci = self.machine.psci();
        timer.sync_all_lines()?;
        rtc.sync()?;
        let next = match (
            timer.next_future_deadline_tick_for_online(|v| {
                Ok(exited & (1u64 << v) == 0 && psci.is_online(v)?)
            })?,
            rtc.next_future_alarm_tick()?,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(tick) = next else {
            return Ok(false);
        };
        timer.advance_to_tick(tick)?;
        rtc.sync()?;
        self.machine.wake().notify_all();
        Ok(true)
    }

    pub(super) fn service_host(&self, vcpu: u16) -> Result<(), VmmError> {
        if self.realtime {
            self.machine.timer().sync_vcpu_line(vcpu)?;
            if vcpu == 0 {
                self.machine.rtc().sync()?;
            }
        }
        if vcpu == 0 {
            self.machine.service_peripherals()?;
            let devices = self.machine.devices();
            if let Some(vsock) = &devices.virtio_vsock {
                vsock.poll()?;
            }
            if devices.poll_net {
                devices.virtio_net.poll()?;
            }
            if devices.poll_audio {
                devices.virtio_sound.poll()?;
            }
        }
        Ok(())
    }

    pub(super) fn realtime_wfi(
        &self,
        vcpu: u16,
        sync: &SmpSync<'_>,
        fiq_poll: Option<Duration>,
    ) -> Result<Option<ExitReason>, VmmError> {
        let m = self.machine;
        let wake = m.wake();
        let _park = WfiParkGuard::park(sync.wfi_mask, sync.wfi_jump_lock, vcpu);
        let timer = m.timer();
        // RAM-only LPI property updates can bypass the wake hub. Bound that
        // latency, and service nonblocking host media on the BSP only.
        let poll = if vcpu == 0
            && (m.polls_peripherals()
                || m.devices().poll_net
                || m.devices().poll_audio
                || m.devices().virtio_vsock.is_some())
        {
            10
        } else {
            100
        };
        loop {
            let seq = wake.current_seq();
            if wake.is_stopped() || m.gate.paused() {
                return Ok(None);
            }
            let mut delay = fiq_poll.unwrap_or(Duration::from_millis(poll));
            let exited = sync.exited_mask.load(Ordering::Acquire);
            // Sample deadlines before syncing so an expiry during setup either
            // asserts the line below or leaves a timeout for the next iteration.
            let deadline = timer.next_future_deadline_tick_for_vcpu(vcpu)?;
            let alarm = if vcpu == 0 {
                m.rtc().next_future_alarm_tick()?
            } else {
                None
            };
            self.service_host(vcpu)?;
            if m.gic().isr_el1(vcpu)? != 0 {
                return Ok(None);
            }
            for tick in [deadline, alarm].into_iter().flatten() {
                delay = delay.min(timer.until(tick)?);
            }
            if exited != 0 && deadline.is_none() && alarm.is_none() {
                let _lock = sync
                    .wfi_jump_lock
                    .lock()
                    .map_err(|_| VmmError::Device("WFI clock jump lock poisoned".into()))?;
                if self.realtime_budget_exhausted(sync.wfi_mask, exited, seq)? {
                    return Ok(Some(ExitReason::Budget));
                }
            }
            // A sequence change only retries the predicates, including when
            // another CPU received an interrupt during the checks above.
            wake.wait_since(seq, delay)?;
        }
    }

    // Called under wfi_jump_lock after a worker has exited.
    fn realtime_budget_exhausted(
        &self,
        wfi_mask: &AtomicU64,
        exited: u64,
        seq: u64,
    ) -> Result<bool, VmmError> {
        let m = self.machine;
        let wake = m.wake();
        let can_exit = || -> Result<bool, VmmError> {
            let state = self.online_state(wfi_mask, exited)?;
            Ok(state == IdleState::BudgetExhausted
                && wake.current_seq() == seq
                && !wake.is_stopped()
                && !m.gate.paused())
        };
        // A running peer can arm a deadline and park without the jump lock.
        // Once all live peers are parked, the lock prevents them from resuming.
        if !can_exit()? {
            return Ok(false);
        }
        let timer = m.timer();
        let rtc = m.rtc();
        // Check future work before publishing elapsed lines. A deadline that
        // crosses during the scan must either defer teardown or raise its IRQ
        // here, even if the owning CPU has not returned from its timed wait.
        let peer_deadline = timer.next_future_deadline_tick_for_online(|v| {
            Ok(exited & (1u64 << v) == 0 && m.psci().is_online(v)?)
        })?;
        let rtc_alarm = rtc.next_future_alarm_tick()?;
        if peer_deadline.is_some() || rtc_alarm.is_some() {
            return Ok(false);
        }
        timer.sync_all_lines()?;
        rtc.sync()?;
        can_exit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SmpEngineKind;
    use crate::gic::sysreg::{ICC_IGRPEN1_EL1, ICC_PMR_EL1};
    use crate::platform::{
        Arm64Machine, Arm64MachineConfig, GICD_BASE, GICR_BASE, GICR_FRAME_SIZE, RAM_BASE,
        RTC_BASE,
        psci::PSCI_CPU_ON_64,
        rtc::RTC_SPI_INTID,
        timer::{CNTV_CTL_EL0, CNTV_CVAL_EL0, VIRTUAL_TIMER_PPI},
    };

    fn armed_machine(intid: u32) -> Result<Arm64Machine, VmmError> {
        let mut m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(3))?;
        for id in 1..=2 {
            let mut regs = [0; 31];
            regs[..3].copy_from_slice(&[PSCI_CPU_ON_64, id.into(), m.initial_cpu_state().pc]);
            m.psci().handle(0, &mut regs)?;
            assert!(m.psci().take_secondary_start(id)?.is_some());
        }
        let target = u16::from(intid == VIRTUAL_TIMER_PPI);
        let frame = GICR_BASE + u64::from(target) * GICR_FRAME_SIZE;
        m.write_u32(GICD_BASE, 2)?;
        m.write_u32(frame + 0x14, 0)?;
        m.gic().sysreg_write(target, ICC_PMR_EL1, 0xf8)?;
        m.gic().sysreg_write(target, ICC_IGRPEN1_EL1, 1)?;
        let deadline = m.timer().freq()?;
        m.timer().advance_to_tick(deadline - 1)?;
        if intid == VIRTUAL_TIMER_PPI {
            m.write_u32(frame + 0x1_0100, 1 << intid)?;
            m.timer().write_sysreg(target, CNTV_CVAL_EL0, deadline)?;
            m.timer().write_sysreg(target, CNTV_CTL_EL0, 1)?;
        } else {
            m.write_u32(GICD_BASE + 0x104, 1 << (intid - 32))?;
            m.write_u32(RTC_BASE + 4, 1)?;
            m.write_u32(RTC_BASE + 0x10, 1)?;
        }
        Ok(m)
    }

    fn expire_without_sync(m: &Arm64Machine) -> Result<(), VmmError> {
        // Let the counter cross the deadline without running the target's
        // service loop. No thread scheduling or timeout ordering is assumed.
        let deadline = m.timer().freq()?;
        m.timer().set_realtime(true)?;
        let start = std::time::Instant::now();
        while m.timer().now()? < deadline {
            assert!(start.elapsed() < Duration::from_secs(2), "counter stalled");
            std::thread::yield_now();
        }
        m.timer().freeze()
    }

    fn expired_peer_interrupt(intid: u32) -> Result<(), VmmError> {
        let m = armed_machine(intid)?;
        let target = u16::from(intid == VIRTUAL_TIMER_PPI);
        // CPU 2 exhausted its budget. CPU 0 and CPU 1 are both in WFI.
        let parked = AtomicU64::new(0b011);
        let exited = 0b100;
        let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter).with_realtime(true);
        let seq = m.wake().current_seq();
        assert!(!runner.realtime_budget_exhausted(&parked, exited, seq)?);
        expire_without_sync(&m)?;
        runner.service_host(1 - target)?;
        assert_eq!(m.gic().isr_el1(target)?, 0);
        assert_eq!(m.wake().current_seq(), seq);
        assert!(!runner.realtime_budget_exhausted(&parked, exited, seq)?);
        let notified = m.wake().current_seq();
        assert_ne!(notified, seq);
        assert!(!runner.realtime_budget_exhausted(&parked, exited, notified)?);
        assert_eq!(m.gic().acknowledge(target)?, intid);
        Ok(())
    }

    #[test]
    fn realtime_budget_preserves_expired_peer_ppi() -> Result<(), VmmError> {
        expired_peer_interrupt(VIRTUAL_TIMER_PPI)
    }

    #[test]
    fn realtime_budget_preserves_expired_rtc_on_ap_check() -> Result<(), VmmError> {
        expired_peer_interrupt(RTC_SPI_INTID)
    }

    #[test]
    fn realtime_budget_skips_expired_timer_on_runnable_peer() -> Result<(), VmmError> {
        let m = armed_machine(VIRTUAL_TIMER_PPI)?;
        let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter).with_realtime(true);
        let parked = AtomicU64::new(0b001);
        let exited = 0b100;
        expire_without_sync(&m)?;
        let seq = m.wake().current_seq();
        assert_eq!(m.gic().isr_el1(1)?, 0);
        assert!(!runner.realtime_budget_exhausted(&parked, exited, seq)?);
        assert_eq!(m.wake().current_seq(), seq);
        assert_eq!(m.gic().isr_el1(1)?, 0);
        // CPU 1 is still running and services its own elapsed PPI.
        runner.service_host(1)?;
        assert_ne!(m.wake().current_seq(), seq);
        assert_eq!(m.gic().acknowledge(1)?, VIRTUAL_TIMER_PPI);
        Ok(())
    }
}
