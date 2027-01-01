//! ARM Generic Timer (virtual/physical EL1 timers) driving GICv3 PPI 27 and PPI 30.
use crate::gic::GicV3;
use crate::gic::snapshot::{Reader, Writer};
use fyrun_types::{GicV3InterruptSink, GicV3IrqKind, VmStateCodec, VmmError};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub use crate::arch::{
    CNTFRQ_EL0, CNTP_CTL_EL0, CNTP_CVAL_EL0, CNTP_TVAL_EL0, CNTPCT_EL0, CNTV_CTL_EL0,
    CNTV_CVAL_EL0, CNTV_TVAL_EL0,
};
pub const VIRTUAL_TIMER_PPI: u32 = 27;
pub const PHYSICAL_TIMER_PPI: u32 = 30;
pub const DEFAULT_FREQ_HZ: u64 = 24_000_000;

/// One 24 MHz tick per 64 retirements models 1.536 GIPS at the default frequency.
const DET_INSNS_PER_TICK: u64 = 64;

const ENABLE: u64 = 1 << 0;
const IMASK: u64 = 1 << 1;
const ISTATUS: u64 = 1 << 2;

#[derive(Clone, Copy, Default)]
struct TimerCpu {
    virt_ctl: u64,
    virt_cval: u64,
    phys_ctl: u64,
    phys_cval: u64,
}

impl TimerCpu {
    fn next_future_deadline(&self, now: u64) -> Option<u64> {
        [
            (self.virt_ctl, self.virt_cval),
            (self.phys_ctl, self.phys_cval),
        ]
        .into_iter()
        .filter_map(|(ctl, tick)| (ctl & (ENABLE | IMASK) == ENABLE && tick > now).then_some(tick))
        .min()
    }
}

struct TimerState {
    realtime: bool,
    anchor: Option<(Instant, u64)>,
    freq: u64,
    counter: u64,
    det_retired_rem: u64,
    cpus: Vec<TimerCpu>,
}

pub struct GenericTimer {
    state: Mutex<TimerState>,
    gic: Arc<GicV3>,
}

pub fn handles(id: u16) -> bool {
    matches!(
        id,
        CNTFRQ_EL0
            | CNTPCT_EL0
            | CNTP_TVAL_EL0
            | CNTP_CTL_EL0
            | CNTP_CVAL_EL0
            | CNTV_TVAL_EL0
            | CNTV_CTL_EL0
            | CNTV_CVAL_EL0
    )
}

fn sign_extend_tval(value: u64) -> u64 {
    (value as u32 as i32 as i64) as u64
}

fn ctl_read(ctl: u64, cval: u64, counter: u64) -> u64 {
    let istatus = if ctl & ENABLE != 0 && counter >= cval {
        ISTATUS
    } else {
        0
    };
    (ctl & (ENABLE | IMASK)) | istatus
}

fn level(ctl: u64, cval: u64, counter: u64) -> bool {
    ctl & ENABLE != 0 && ctl & IMASK == 0 && counter >= cval
}

impl TimerState {
    fn reanchor(&mut self) {
        if self.anchor.is_some() {
            self.anchor = Some((Instant::now(), self.counter));
        }
    }
}

impl crate::CounterSource for GenericTimer {
    fn now(&self) -> Result<u64, VmmError> {
        GenericTimer::now(self)
    }
    fn read_sysreg(&self, vcpu: u16, id: u16) -> Result<Option<u64>, VmmError> {
        GenericTimer::read_sysreg(self, vcpu, id)
    }
}

impl GenericTimer {
    pub fn new(vcpu_count: u16, freq: u64, gic: Arc<GicV3>) -> Result<Arc<Self>, VmmError> {
        if vcpu_count == 0 || vcpu_count > 64 {
            return Err(VmmError::InvalidConfig(format!(
                "timer vcpu_count {vcpu_count} outside 1..=64"
            )));
        }
        if freq == 0 {
            return Err(VmmError::InvalidConfig(
                "timer frequency must be non-zero".into(),
            ));
        }
        if vcpu_count != gic.vcpu_count() {
            return Err(VmmError::InvalidConfig(
                "timer/GIC vCPU count mismatch".into(),
            ));
        }
        Ok(Arc::new(Self {
            state: Mutex::new(TimerState {
                realtime: false,
                anchor: None,
                freq,
                counter: 0,
                det_retired_rem: 0,
                cpus: vec![TimerCpu::default(); usize::from(vcpu_count)],
            }),
            gic,
        }))
    }

    fn lock(&self) -> Result<MutexGuard<'_, TimerState>, VmmError> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| VmmError::Device("timer lock poisoned".into()))?;
        if let Some((since, base)) = st.anchor {
            let delta = since
                .elapsed()
                .as_nanos()
                .saturating_mul(u128::from(st.freq))
                / 1_000_000_000;
            st.counter = base.wrapping_add(delta as u64);
        }
        Ok(st)
    }

    /// Switch the device clock between host time and explicit guest advances.
    /// Call at a session boundary with all vCPUs stopped.
    pub fn set_realtime(&self, enabled: bool) -> Result<(), VmmError> {
        let mut st = self.lock()?;
        // Session begin/end also call this for consecutive deterministic runs.
        if st.realtime != enabled {
            st.det_retired_rem = 0;
        }
        st.realtime = enabled;
        st.anchor = enabled.then(|| (Instant::now(), st.counter));
        Ok(())
    }

    pub(crate) fn realtime(&self) -> Result<bool, VmmError> {
        Ok(self.lock()?.realtime)
    }

    pub(crate) fn freeze(&self) -> Result<(), VmmError> {
        self.lock()?.anchor = None;
        Ok(())
    }

    pub(crate) fn thaw(&self) -> Result<(), VmmError> {
        let mut st = self.lock()?;
        st.anchor = st.realtime.then(|| (Instant::now(), st.counter));
        Ok(())
    }

    pub(crate) fn until(&self, tick: u64) -> Result<Duration, VmmError> {
        let st = self.lock()?;
        let nanos = (u128::from(tick.saturating_sub(st.counter)) * 1_000_000_000)
            .div_ceil(u128::from(st.freq));
        Ok(Duration::from_nanos(nanos.min(u128::from(u64::MAX)) as u64))
    }

    fn check_vcpu(&self, vcpu: u16) -> Result<usize, VmmError> {
        let index = usize::from(vcpu);
        if index >= self.gic.vcpu_count() as usize {
            return Err(VmmError::InvalidConfig(format!(
                "timer vCPU {vcpu} out of range"
            )));
        }
        Ok(index)
    }

    pub fn freq(&self) -> Result<u64, VmmError> {
        Ok(self.lock()?.freq)
    }

    pub fn now(&self) -> Result<u64, VmmError> {
        Ok(self.lock()?.counter)
    }

    fn sync_vcpu(&self, st: &TimerState, vcpu: usize) -> Result<(), VmmError> {
        let cpu = st.cpus[vcpu];
        let virt = level(cpu.virt_ctl, cpu.virt_cval, st.counter);
        let phys = level(cpu.phys_ctl, cpu.phys_cval, st.counter);
        self.gic.set_irq(
            GicV3IrqKind::Ppi,
            VIRTUAL_TIMER_PPI,
            Some(vcpu as u32),
            virt,
        )?;
        self.gic.set_irq(
            GicV3IrqKind::Ppi,
            PHYSICAL_TIMER_PPI,
            Some(vcpu as u32),
            phys,
        )?;
        Ok(())
    }

    fn sync_all(&self, st: &TimerState) -> Result<(), VmmError> {
        for vcpu in 0..st.cpus.len() {
            self.sync_vcpu(st, vcpu)?;
        }
        Ok(())
    }

    /// Returns whether whole ticks elapsed and the caller should sync PL031.
    pub(crate) fn advance_deterministic_retired(&self, retired: u64) -> Result<bool, VmmError> {
        let mut st = self.lock()?;
        if st.realtime {
            return Ok(false);
        }
        // Split before adding the carry so even u64::MAX retirements fit.
        let rem = st.det_retired_rem + retired % DET_INSNS_PER_TICK;
        let ticks = retired / DET_INSNS_PER_TICK + rem / DET_INSNS_PER_TICK;
        st.det_retired_rem = rem % DET_INSNS_PER_TICK;
        if ticks == 0 {
            return Ok(false);
        }
        st.counter = st.counter.wrapping_add(ticks);
        self.sync_all(&st)?;
        Ok(true)
    }

    /// Advances the virtual counter by `ticks` and re-evaluates timer lines.
    pub fn advance(&self, ticks: u64) -> Result<(), VmmError> {
        let mut st = self.lock()?;
        st.counter = st.counter.wrapping_add(ticks);
        st.reanchor();
        self.sync_all(&st)
    }

    /// Earliest enabled unmasked virtual/physical timer deadline, if any.
    pub fn next_deadline_tick(&self) -> Result<Option<u64>, VmmError> {
        let st = self.lock()?;
        let mut next: Option<u64> = None;
        for cpu in &st.cpus {
            if cpu.virt_ctl & ENABLE != 0 && cpu.virt_ctl & IMASK == 0 {
                next = Some(next.map_or(cpu.virt_cval, |v| v.min(cpu.virt_cval)));
            }
            if cpu.phys_ctl & ENABLE != 0 && cpu.phys_ctl & IMASK == 0 {
                next = Some(next.map_or(cpu.phys_cval, |v| v.min(cpu.phys_cval)));
            }
        }
        Ok(next)
    }

    /// Earliest enabled unmasked virtual/physical timer deadline strictly after `now`.
    pub fn next_future_deadline_tick(&self) -> Result<Option<u64>, VmmError> {
        self.next_future_deadline_tick_for_online(|_| Ok(true))
    }

    /// Only this CPU's unmasked physical and virtual deadlines can raise its PPIs.
    pub fn next_future_deadline_tick_for_vcpu(&self, vcpu: u16) -> Result<Option<u64>, VmmError> {
        let index = self.check_vcpu(vcpu)?;
        let st = self.lock()?;
        Ok(st.cpus[index].next_future_deadline(st.counter))
    }

    /// Earliest enabled unmasked virtual/physical timer deadline strictly after `now`
    /// across currently online vCPUs only (ignoring `CPU_OFF` vCPUs).
    pub fn next_future_deadline_tick_for_online(
        &self,
        is_online: impl Fn(u16) -> Result<bool, VmmError>,
    ) -> Result<Option<u64>, VmmError> {
        let st = self.lock()?;
        let mut next: Option<u64> = None;
        for (idx, cpu) in st.cpus.iter().enumerate() {
            if is_online(idx as u16)?
                && let Some(tick) = cpu.next_future_deadline(st.counter)
            {
                next = Some(next.map_or(tick, |v| v.min(tick)));
            }
        }
        Ok(next)
    }

    /// Disables and deasserts virtual/physical timer lines for a vCPU entering `CPU_OFF`.
    pub fn quiesce_vcpu(&self, vcpu: u16) -> Result<(), VmmError> {
        let index = self.check_vcpu(vcpu)?;
        let mut st = self.lock()?;
        st.cpus[index].virt_ctl = 0;
        st.cpus[index].phys_ctl = 0;
        self.sync_vcpu(&st, index)
    }

    /// Re-evaluates both private timer lines for a single vCPU.
    pub fn sync_vcpu_line(&self, vcpu: u16) -> Result<(), VmmError> {
        let index = self.check_vcpu(vcpu)?;
        let st = self.lock()?;
        self.sync_vcpu(&st, index)
    }

    /// Re-evaluates all virtual/physical timer lines against the current counter.
    pub fn sync_all_lines(&self) -> Result<(), VmmError> {
        let st = self.lock()?;
        self.sync_all(&st)
    }

    /// Advances the counter to `tick` (if later) and re-evaluates every timer line.
    pub fn advance_to_tick(&self, tick: u64) -> Result<(), VmmError> {
        let mut st = self.lock()?;
        if tick > st.counter {
            st.det_retired_rem = 0;
            st.counter = tick;
            st.reanchor();
        }
        self.sync_all(&st)
    }

    /// Deterministic WFI behavior: jump to the earliest enabled unmasked deadline.
    pub fn advance_to_next_deadline(&self) -> Result<bool, VmmError> {
        let Some(deadline) = self.next_deadline_tick()? else {
            return Ok(false);
        };
        self.advance_to_tick(deadline)?;
        Ok(true)
    }

    pub fn read_sysreg(&self, vcpu: u16, id: u16) -> Result<Option<u64>, VmmError> {
        if !handles(id) {
            return Ok(None);
        }
        let index = self.check_vcpu(vcpu)?;
        let st = self.lock()?;
        let cpu = st.cpus[index];
        let value = match id {
            CNTFRQ_EL0 => st.freq,
            CNTPCT_EL0 => st.counter,
            CNTP_TVAL_EL0 => cpu.phys_cval.wrapping_sub(st.counter) as u32 as u64,
            CNTP_CTL_EL0 => ctl_read(cpu.phys_ctl, cpu.phys_cval, st.counter),
            CNTP_CVAL_EL0 => cpu.phys_cval,
            CNTV_TVAL_EL0 => cpu.virt_cval.wrapping_sub(st.counter) as u32 as u64,
            CNTV_CTL_EL0 => ctl_read(cpu.virt_ctl, cpu.virt_cval, st.counter),
            CNTV_CVAL_EL0 => cpu.virt_cval,
            _ => return Ok(None),
        };
        Ok(Some(value))
    }

    pub fn write_sysreg(&self, vcpu: u16, id: u16, value: u64) -> Result<bool, VmmError> {
        if !handles(id) {
            return Ok(false);
        }
        let index = self.check_vcpu(vcpu)?;
        let mut st = self.lock()?;
        let counter = st.counter;
        match id {
            CNTFRQ_EL0 => {
                if value != 0 {
                    st.freq = value;
                    st.reanchor();
                }
            }
            CNTP_TVAL_EL0 => {
                st.cpus[index].phys_cval = counter.wrapping_add(sign_extend_tval(value));
            }
            CNTP_CTL_EL0 => st.cpus[index].phys_ctl = value & (ENABLE | IMASK),
            CNTP_CVAL_EL0 => st.cpus[index].phys_cval = value,
            CNTV_TVAL_EL0 => {
                st.cpus[index].virt_cval = counter.wrapping_add(sign_extend_tval(value));
            }
            CNTV_CTL_EL0 => st.cpus[index].virt_ctl = value & (ENABLE | IMASK),
            CNTV_CVAL_EL0 => st.cpus[index].virt_cval = value,
            CNTPCT_EL0 => {}
            _ => return Ok(false),
        }
        self.sync_vcpu(&st, index)?;
        Ok(true)
    }
}

impl VmStateCodec for GenericTimer {
    fn device_kind(&self) -> &'static str {
        "arm64-generic-timer"
    }
    fn instance_id(&self) -> String {
        "timer0".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        let st = self.lock()?;
        let mut w = Writer::new();
        w.u64(st.freq);
        w.u64(st.counter);
        w.u16(st.cpus.len() as u16);
        for cpu in &st.cpus {
            w.u64(cpu.virt_ctl);
            w.u64(cpu.virt_cval);
            w.u64(cpu.phys_ctl);
            w.u64(cpu.phys_cval);
        }
        writer
            .write_all(&w.buf)
            .map_err(|e| VmmError::VmState(format!("write timer state: {e}")))
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        if version != 1 {
            return Err(VmmError::VmState(format!(
                "unsupported timer state version {version}"
            )));
        }
        let mut bytes = Vec::new();
        reader
            .take(1024 * 1024)
            .read_to_end(&mut bytes)
            .map_err(|e| VmmError::VmState(format!("read timer state: {e}")))?;
        let mut r = Reader::new(&bytes);
        let freq = r.u64()?;
        let counter = r.u64()?;
        let count = usize::from(r.u16()?);
        if count != usize::from(self.gic.vcpu_count()) || freq == 0 {
            return Err(VmmError::VmState("timer state vcpu mismatch".into()));
        }
        let mut cpus = Vec::with_capacity(count);
        for _ in 0..count {
            cpus.push(TimerCpu {
                virt_ctl: r.u64()?,
                virt_cval: r.u64()?,
                phys_ctl: r.u64()?,
                phys_cval: r.u64()?,
            });
        }
        if !r.finished() {
            return Err(VmmError::VmState("trailing bytes in timer state".into()));
        }
        let mut st = self.lock()?;
        st.freq = freq;
        st.counter = counter;
        st.det_retired_rem = 0; // VMState v1 stores whole ticks only.
        st.reanchor();
        st.cpus = cpus;
        self.sync_all(&st)?;
        Ok(())
    }
}
