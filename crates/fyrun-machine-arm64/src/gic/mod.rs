//! ARM GICv3 interrupt controller: Distributor, Redistributor, ITS, and CPU interface.
pub mod dist;
pub mod v2m;
pub use v2m::GicV2m;
mod its;
mod its_cmd;
mod its_ops;
mod its_pending;
pub mod redist;
pub(crate) mod snapshot;
pub mod state;
pub mod sysreg;

use crate::smp::VcpuWake;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use fyrun_types::{
    BusAccessResult, GicV3InterruptSink, GicV3IrqKind, GuestMemory, MmioHandler, VmStateCodec,
    VmmError,
};
use state::{GicState, LpiState, MAX_LPI_EXCLUSIVE, SPI_FIRST, vcpu_affinity};

pub use its::{GITS_TRANSLATER, GITS_TRANSLATER_OFFSET, ITS_SIZE};

fn device_err(message: &str) -> VmmError {
    VmmError::Device(format!("GICv3: {message}"))
}

const FLAG_IRQ: u32 = 1 << 0;
const FLAG_FIQ: u32 = 1 << 1;
const FLAG_PENDING_LPI: u32 = 1 << 2;

/// Input to an external distributor. The SPI index is the INTID minus 32.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpiSignal {
    Level(bool),
    /// A single MSI edge, independent of the current line level.
    Pulse,
}

pub type SpiSink = Box<dyn Fn(u32, SpiSignal) + Send + Sync>;

pub struct GicV3 {
    v2m: OnceLock<Arc<GicV2m>>,
    state: Mutex<GicState>,
    vcpu_count: u16,
    mem: Arc<dyn GuestMemory>,
    wake: OnceLock<Arc<VcpuWake>>,
    irq_flags: Vec<Arc<AtomicU32>>,
    poll_flags: Vec<Arc<AtomicU32>>,
    spi_sink: OnceLock<SpiSink>,
}

impl GicV3 {
    pub fn new(vcpu_count: u16, mem: Arc<dyn GuestMemory>) -> Result<Arc<Self>, VmmError> {
        if vcpu_count == 0 || vcpu_count > 64 {
            return Err(VmmError::InvalidConfig(format!(
                "GICv3 vcpu_count {vcpu_count} outside 1..=64"
            )));
        }
        let irq_flags = (0..vcpu_count)
            .map(|_| Arc::new(AtomicU32::new(0)))
            .collect();
        let poll_flags = (0..vcpu_count)
            .map(|_| Arc::new(AtomicU32::new(0)))
            .collect();
        Ok(Arc::new(Self {
            v2m: OnceLock::new(),
            state: Mutex::new(GicState::new(usize::from(vcpu_count))),
            vcpu_count,
            mem,
            wake: OnceLock::new(),
            irq_flags,
            poll_flags,
            spi_sink: OnceLock::new(),
        }))
    }

    /// Transfer SPI delivery (including v2m) to another controller before starting
    /// devices. The sink owns routing and wakeups and may be called concurrently.
    /// Existing pending interrupts are not replayed. Use weak captures for owners.
    pub fn set_spi_sink(&self, sink: SpiSink) -> Result<(), VmmError> {
        self.spi_sink
            .set(sink)
            .map_err(|_| device_err("SPI sink already installed"))
    }

    pub fn vcpu_count(&self) -> u16 {
        self.vcpu_count
    }

    pub(crate) fn attach_wake(&self, wake: &Arc<VcpuWake>) {
        self.wake.get_or_init(|| wake.clone());
    }

    /// JIT guard hint. Bit 0 signals IRQ, bit 1 signals FIQ.
    pub fn irq_flag(&self, vcpu: u16) -> Option<Arc<AtomicU32>> {
        self.irq_flags.get(usize::from(vcpu)).cloned()
    }

    /// JIT fast-path hint for `ISR_EL1`. Bits 0..=2 signal IRQ, FIQ, and pending LPIs.
    pub fn isr_flag(&self, vcpu: u16) -> Option<Arc<AtomicU32>> {
        self.poll_flags.get(usize::from(vcpu)).cloned()
    }

    fn refresh_flags(&self, st: &GicState) {
        let mut raised = 0;
        for (vcpu, flag) in self.irq_flags.iter().enumerate() {
            let has_lpi = st
                .lpis
                .values()
                .any(|lpi| lpi.pending && usize::from(lpi.target) == vcpu);
            let irq = sysreg::pending_irq(st, vcpu, self.mem.as_ref()).is_some();
            let fiq = sysreg::pending_fiq(st, vcpu, self.mem.as_ref()).is_some();
            let next = (u32::from(irq) * FLAG_IRQ) | (u32::from(fiq) * FLAG_FIQ);
            let poll = next | (u32::from(has_lpi) * FLAG_PENDING_LPI);
            self.poll_flags[vcpu].store(poll, Ordering::Release);
            let old = flag.load(Ordering::Relaxed);
            if next != old {
                flag.store(next, Ordering::Release);
                raised |= next & !old;
            }
        }
        if raised != 0
            && let Some(wake) = self.wake.get()
        {
            wake.notify_all();
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, GicState>, VmmError> {
        self.state
            .lock()
            .map_err(|_| device_err("state lock poisoned"))
    }

    fn check_vcpu(&self, vcpu: u16) -> Result<usize, VmmError> {
        let index = usize::from(vcpu);
        if index >= usize::from(self.vcpu_count) {
            return Err(device_err("vCPU index out of range"));
        }
        Ok(index)
    }

    pub fn dist_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        let Ok(mut st) = self.lock() else {
            return BusAccessResult::Fault;
        };
        dist::read(&mut st, offset, data)
    }

    pub fn dist_write(&self, offset: u64, data: &[u8]) -> BusAccessResult {
        let Ok(mut st) = self.lock() else {
            return BusAccessResult::Fault;
        };
        let status = dist::write(&mut st, offset, data);
        self.refresh_flags(&st);
        status
    }

    pub fn redist_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        let Ok(mut st) = self.lock() else {
            return BusAccessResult::Fault;
        };
        redist::read(&mut st, offset, data)
    }

    pub fn redist_write(&self, offset: u64, data: &[u8]) -> BusAccessResult {
        let Ok(mut st) = self.lock() else {
            return BusAccessResult::Fault;
        };
        let status = redist::write(&mut st, offset, data);
        self.refresh_flags(&st);
        status
    }

    pub fn its_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        let Ok(st) = self.lock() else {
            return BusAccessResult::Fault;
        };
        its::read(&st, offset, data)
    }

    pub fn its_write(&self, offset: u64, data: &[u8]) -> BusAccessResult {
        let Ok(mut st) = self.lock() else {
            return BusAccessResult::Fault;
        };
        let status = its::write(&mut st, self.mem.as_ref(), offset, data);
        self.refresh_flags(&st);
        status
    }

    pub fn sysreg_read(&self, vcpu: u16, id: u16) -> Result<Option<u64>, VmmError> {
        if id == sysreg::ISR_EL1 {
            return self.isr_el1(vcpu).map(Some);
        }
        if !sysreg::handles(id) {
            return Ok(None);
        }
        let vcpu = self.check_vcpu(vcpu)?;
        let mut st = self.lock()?;
        let value = sysreg::read(&mut st, vcpu, id, self.mem.as_ref())?;
        self.refresh_flags(&st);
        Ok(value)
    }

    pub fn sysreg_write(&self, vcpu: u16, id: u16, value: u64) -> Result<bool, VmmError> {
        if !sysreg::handles(id) {
            return Ok(false);
        }
        let vcpu = self.check_vcpu(vcpu)?;
        let mut st = self.lock()?;
        let handled = sysreg::write(&mut st, vcpu, id, value);
        self.refresh_flags(&st);
        Ok(handled)
    }

    pub fn pending_irq(&self, vcpu: u16) -> Result<Option<u32>, VmmError> {
        let vcpu = self.check_vcpu(vcpu)?;
        if self.poll_flags[vcpu].load(Ordering::Acquire) & (FLAG_IRQ | FLAG_PENDING_LPI) == 0 {
            return Ok(None);
        }
        let st = self.lock()?;
        Ok(self.live_irq(&st, vcpu))
    }

    fn live_irq(&self, st: &GicState, vcpu: usize) -> Option<u32> {
        let pending = sysreg::pending_irq(st, vcpu, self.mem.as_ref());
        // A RAM-only LPI disable must clear stale IRQ hints before WFI, or
        // the next IRQ could look like an already asserted line.
        let irq = u32::from(pending.is_some()) * FLAG_IRQ;
        let old = self.poll_flags[vcpu].load(Ordering::Relaxed);
        if old & FLAG_IRQ != irq {
            self.poll_flags[vcpu].store((old & !FLAG_IRQ) | irq, Ordering::Release);
            self.irq_flags[vcpu].store((old & FLAG_FIQ) | irq, Ordering::Release);
            if irq != 0
                && let Some(wake) = self.wake.get()
            {
                wake.notify_all();
            }
        }
        pending
    }

    pub(crate) fn fiq_enabled(&self, vcpu: u16) -> Result<bool, VmmError> {
        let index = self.check_vcpu(vcpu)?;
        // IGRPEN0 cannot change while this CPU is parked. Other CPUs can
        // still enable the distributor or reclassify an interrupt.
        Ok(self.lock()?.cpuif[index].igrpen0 != 0)
    }

    pub fn pending_fiq(&self, vcpu: u16) -> Result<Option<u32>, VmmError> {
        let index = self.check_vcpu(vcpu)?;
        if self.irq_flags[index].load(Ordering::Acquire) & FLAG_FIQ == 0 {
            return Ok(None);
        }
        let st = self.lock()?;
        Ok(sysreg::pending_fiq(&st, index, self.mem.as_ref()))
    }

    pub fn isr_el1(&self, vcpu: u16) -> Result<u64, VmmError> {
        let vcpu = self.check_vcpu(vcpu)?;
        // Pending LPIs still need a live RAM property lookup even with both lines low.
        let poll = self.poll_flags[vcpu].load(Ordering::Acquire);
        if poll & (FLAG_IRQ | FLAG_FIQ | FLAG_PENDING_LPI) == 0 {
            return Ok(0);
        }
        let st = self.lock()?;
        let irq = self.live_irq(&st, vcpu).is_some();
        let fiq = sysreg::pending_fiq(&st, vcpu, self.mem.as_ref()).is_some();
        Ok((u64::from(irq) << 7) | (u64::from(fiq) << 6))
    }

    pub fn acknowledge(&self, vcpu: u16) -> Result<u32, VmmError> {
        let vcpu = self.check_vcpu(vcpu)?;
        let mut st = self.lock()?;
        let intid = sysreg::acknowledge(&mut st, vcpu, self.mem.as_ref())?;
        self.refresh_flags(&st);
        Ok(intid)
    }

    pub fn map_msi_event(
        &self,
        device_id: u32,
        event_id: u32,
        lpi: u32,
        vcpu: u16,
    ) -> Result<(), VmmError> {
        let vcpu = self.check_vcpu(vcpu)?;
        let mut st = self.lock()?;
        its::map_event(&mut st, device_id, event_id, lpi, vcpu as u16)?;
        self.refresh_flags(&st);
        Ok(())
    }

    pub fn deliver_msi(&self, device_id: u32, event_id: u32) -> Result<(), VmmError> {
        let mut st = self.lock()?;
        its::deliver_msi(&mut st, self.mem.as_ref(), device_id, event_id)?;
        self.refresh_flags(&st);
        Ok(())
    }

    pub fn dist_handler(self: &Arc<Self>) -> Arc<dyn MmioHandler> {
        Arc::new(DistHandler(self.clone()))
    }

    pub fn redist_handler(self: &Arc<Self>) -> Arc<dyn MmioHandler> {
        Arc::new(RedistHandler(self.clone()))
    }

    pub fn its_handler(self: &Arc<Self>) -> Arc<dyn MmioHandler> {
        Arc::new(ItsHandler(self.clone()))
    }
}

impl GicV3InterruptSink for GicV3 {
    fn set_irq(
        &self,
        kind: GicV3IrqKind,
        intid: u32,
        target_vcpu: Option<u32>,
        high: bool,
    ) -> Result<(), VmmError> {
        let mut st = self.lock()?;
        match kind {
            GicV3IrqKind::Spi => {
                if !(SPI_FIRST..state::NUM_INTID).contains(&intid) {
                    return Err(VmmError::InvalidConfig(format!(
                        "SPI intid {intid} out of range"
                    )));
                }
                if target_vcpu.is_some_and(|target| target >= u32::from(self.vcpu_count)) {
                    return Err(device_err("SPI target vCPU out of range"));
                }
                if let Some(sink) = self.spi_sink.get() {
                    drop(st);
                    sink(intid - SPI_FIRST, SpiSignal::Level(high));
                    return Ok(());
                }
                let index = (intid - SPI_FIRST) as usize;
                if let Some(target) = target_vcpu {
                    st.dist.router[index] = u64::from(vcpu_affinity(target as usize));
                }
                if high {
                    if st.dist.edge[index] != 0 {
                        state::bits_set(&mut st.dist.pending, index, true);
                    } else {
                        state::bits_set(&mut st.dist.line, index, true);
                    }
                } else {
                    state::bits_set(&mut st.dist.line, index, false);
                }
            }
            GicV3IrqKind::Ppi => {
                if !(16..32).contains(&intid) {
                    return Err(VmmError::InvalidConfig(format!(
                        "PPI intid {intid} out of range"
                    )));
                }
                let vcpu = usize::try_from(target_vcpu.unwrap_or(0))
                    .map_err(|_| device_err("PPI target out of range"))?;
                if vcpu >= usize::from(self.vcpu_count) {
                    return Err(device_err("PPI target vCPU out of range"));
                }
                let bit = 1u32 << intid;
                if high {
                    if st.redist[vcpu].edge(intid) {
                        st.redist[vcpu].pending |= bit;
                    } else {
                        st.redist[vcpu].line |= bit;
                    }
                } else {
                    st.redist[vcpu].line &= !bit;
                }
            }
            GicV3IrqKind::Sgi => {
                if intid >= 16 {
                    return Err(VmmError::InvalidConfig(format!(
                        "SGI intid {intid} out of range"
                    )));
                }
                let vcpu = usize::try_from(target_vcpu.unwrap_or(0))
                    .map_err(|_| device_err("SGI target out of range"))?;
                if vcpu >= usize::from(self.vcpu_count) {
                    return Err(device_err("SGI target vCPU out of range"));
                }
                if high {
                    st.redist[vcpu].pending |= 1u32 << intid;
                }
            }
            GicV3IrqKind::Lpi => {
                if !(state::LPI_FIRST..MAX_LPI_EXCLUSIVE).contains(&intid) {
                    return Err(VmmError::InvalidConfig(format!(
                        "LPI intid {intid} out of range"
                    )));
                }
                let vcpu = usize::try_from(target_vcpu.unwrap_or(0))
                    .map_err(|_| device_err("LPI target out of range"))?;
                if vcpu >= usize::from(self.vcpu_count) {
                    return Err(device_err("LPI target vCPU out of range"));
                }
                let prev = st.lpis.get(&intid).copied();
                {
                    let entry = st.lpis.entry(intid).or_insert(LpiState {
                        pending: false,
                        active: false,
                        target: vcpu as u16,
                        priority: 0xa0,
                    });
                    entry.pending = high;
                    entry.target = vcpu as u16;
                }
                if let Err(err) =
                    its_cmd::sync_lpi_pending_table(&st, self.mem.as_ref(), intid, high)
                {
                    match prev {
                        Some(old) => {
                            st.lpis.insert(intid, old);
                        }
                        None => {
                            st.lpis.remove(&intid);
                        }
                    }
                    return Err(err);
                }
            }
        }
        self.refresh_flags(&st);
        Ok(())
    }
}

impl VmStateCodec for GicV3 {
    fn device_kind(&self) -> &'static str {
        "arm64-gicv3"
    }
    fn instance_id(&self) -> String {
        "gic0".into()
    }
    fn state_version(&self) -> u32 {
        snapshot::SNAPSHOT_VERSION
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        let st = self.lock()?;
        let bytes = snapshot::serialize(&st);
        writer
            .write_all(&bytes)
            .map_err(|e| VmmError::VmState(format!("write gic state: {e}")))
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        if !(2..=self.state_version()).contains(&version) {
            return Err(VmmError::VmState(format!(
                "unsupported GICv3 state version {version}"
            )));
        }
        let mut bytes = Vec::new();
        reader
            .take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| VmmError::VmState(format!("read gic state: {e}")))?;
        if bytes.len() > 16 * 1024 * 1024 {
            return Err(VmmError::VmState("oversized gic snapshot".into()));
        }
        let restored = snapshot::deserialize(&bytes, usize::from(self.vcpu_count), version)?;
        // Acquire the final fallible lock before touching guest RAM.
        let mut st = self.lock()?;
        its_pending::restore_pending_tables(&restored, self.mem.as_ref())
            .map_err(|e| VmmError::VmState(format!("restore LPI pending table: {e}")))?;
        *st = restored;
        self.refresh_flags(&st);
        Ok(())
    }
}

struct DistHandler(Arc<GicV3>);

impl MmioHandler for DistHandler {
    fn mmio_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        self.0.dist_read(offset, data)
    }
    fn mmio_write(&self, offset: u64, data: &[u8]) -> BusAccessResult {
        self.0.dist_write(offset, data)
    }
}

struct RedistHandler(Arc<GicV3>);

impl MmioHandler for RedistHandler {
    fn mmio_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        self.0.redist_read(offset, data)
    }
    fn mmio_write(&self, offset: u64, data: &[u8]) -> BusAccessResult {
        self.0.redist_write(offset, data)
    }
}

struct ItsHandler(Arc<GicV3>);

impl MmioHandler for ItsHandler {
    fn mmio_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        self.0.its_read(offset, data)
    }
    fn mmio_write(&self, offset: u64, data: &[u8]) -> BusAccessResult {
        self.0.its_write(offset, data)
    }
}

#[cfg(test)]
#[test]
fn idle_isr_does_not_wait_for_the_distributor_lock() {
    use fyrun_memory::GuestMemoryManager;
    use std::{sync::mpsc, time::Duration};

    let mem = GuestMemoryManager::empty(fyrun_types::MemoryLayout::linux_default()).unwrap();
    let gic = GicV3::new(1, Arc::new(mem)).unwrap();
    std::thread::scope(|scope| {
        let guard = gic.lock().unwrap();
        let (tx, rx) = mpsc::channel();
        let reader = &gic;
        scope.spawn(move || tx.send(reader.isr_el1(0)).unwrap());
        let result = rx.recv_timeout(Duration::from_secs(2));
        drop(guard);
        assert_eq!(result.unwrap().unwrap(), 0);
    });
}
