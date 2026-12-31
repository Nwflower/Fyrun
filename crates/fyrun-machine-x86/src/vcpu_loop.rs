use crate::{Interrupts, ReimsGpuDevice, Result, device, lock};
use fyrun_core::bus::DeviceBus;
use fyrun_hypervisor::{HypervisorVcpu, VcpuCanceller};
use fyrun_types::{
    BusAccessResult, ExitCompletion as C, IoDirection, VcpuExitHandler, VcpuExitReason as Exit,
    VcpuRunControl as Run, VmmError,
};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

pub(crate) struct AppleMsrs {
    pub shadows: [AtomicU64; 3],
    pub permissive: bool,
}
impl AppleMsrs {
    fn access(&self, m: fyrun_types::MsrExit, count: usize) -> Option<C> {
        let value = match m.index {
            0x35 => (count as u64) * 0x10001,
            0xcd => 5,
            0xce => 0x0000_0800_0000_1800,
            0x8b => 0,
            0x3a | 0x175 | 0x176 => {
                let i = match m.index {
                    0x3a => 0,
                    0x175 => 1,
                    _ => 2,
                };
                if m.is_write {
                    self.shadows[i].store(m.value, Ordering::Relaxed);
                }
                self.shadows[i].load(Ordering::Relaxed)
            }
            _ if self.permissive => 0,
            _ => return None,
        };
        Some(if m.is_write {
            C::Continue
        } else {
            C::MsrRead { value }
        })
    }
}

pub(crate) struct Cpu {
    pub apple: Option<AppleMsrs>,
    policy: Option<Arc<Vec<fyrun_types::CpuidEntry>>>,
    halted: AtomicBool,
    pub vcpu: Mutex<Box<dyn HypervisorVcpu>>,
    // The exit handler runs under vcpu's lock. Keep the P003 shadow
    // accessible without re-entry. Only this CPU's worker or a stopped
    // machine's snapshot codec touches it.
    pub misc_enable: AtomicU64,
    pub exits: AtomicU64,
}

impl Cpu {
    pub fn new(
        vcpu: Box<dyn HypervisorVcpu>,
        apple: Option<bool>,
        policy: Option<Arc<Vec<fyrun_types::CpuidEntry>>>,
    ) -> Self {
        Self {
            apple: apple.map(|permissive| AppleMsrs {
                shadows: [1, 0, 0].map(AtomicU64::new),
                permissive,
            }),
            policy,
            halted: AtomicBool::new(false),
            vcpu: Mutex::new(vcpu),
            misc_enable: AtomicU64::new(1),
            exits: AtomicU64::new(0),
        }
    }
}

pub(crate) struct Control {
    cancel: Vec<Arc<dyn VcpuCanceller>>,
    stopped: AtomicBool,
    outcome: Mutex<Result<Run>>,
    stopped_cv: Condvar,
    pub(crate) endpoints: Arc<crate::pci::endpoint_work::Wake>,
    pub(crate) routes: std::sync::OnceLock<std::sync::Weak<Interrupts>>,
}
impl Control {
    pub fn new(cancel: Vec<Arc<dyn VcpuCanceller>>) -> Self {
        Self {
            cancel,
            stopped: AtomicBool::new(true),
            outcome: Mutex::new(Ok(Run::Stop)),
            stopped_cv: Condvar::new(),
            endpoints: Arc::default(),
            routes: Default::default(),
        }
    }
    pub fn begin(&self) -> Result<()> {
        let result = lock(&self.outcome)?;
        if result.clone()? != Run::Stop {
            return Err(device("cannot resume after shutdown or reboot"));
        }
        self.stopped.store(false, Ordering::Release);
        Ok(())
    }
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    pub fn outcome(&self) -> Result<Run> {
        lock(&self.outcome)?.clone()
    }
    fn kick(&self, c: &dyn VcpuCanceller) -> Result<()> {
        catch_unwind(AssertUnwindSafe(|| c.cancel())).map_err(|_| device("vCPU cancel panicked"))?
    }
    pub fn wake_bsp(&self) -> Result<()> {
        let bsp = self.cancel.first().ok_or_else(|| device("missing BSP"))?;
        self.kick(bsp.as_ref())
            .inspect_err(|e| self.fail(e.clone()))
    }
    pub fn fail(&self, e: VmmError) {
        self.finish(Err(e))
    }
    pub fn stop(&self, why: Run) {
        self.finish(Ok(why))
    }
    fn finish(&self, why: Result<Run>) {
        // Publish one outcome before any sibling observes stop. A racing
        // pause cannot erase a terminal exit or the first backend error.
        {
            let mut result = self.outcome.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(*result, Ok(Run::Stop)) || (result.is_ok() && why.is_err()) {
                *result = why;
            }
            if self.stopped.swap(true, Ordering::AcqRel) {
                return;
            }
        }
        self.stopped_cv.notify_all();
        self.endpoints.signal();
        // Never hold outcome or a peer's vCPU mutex across a backend call.
        // Kick every sibling before retrying any transient failure.
        let mut retry = Vec::new();
        for c in &self.cancel {
            if let Err(e) = self.kick(c.as_ref()) {
                let mut result = self.outcome.lock().unwrap_or_else(|p| p.into_inner());
                if result.is_ok() {
                    *result = Err(e);
                }
                retry.push(c);
            }
        }
        for c in retry {
            if let Err(e) = self.kick(c.as_ref()) {
                eprintln!("vCPU {} cancel retry: {e}", c.vcpu_id())
            }
        }
    }
}
pub(crate) struct Runner {
    pub cpu: Arc<Cpu>,
    pub bus: Arc<DeviceBus>,
    pub irq: Arc<Interrupts>,
    pub control: Arc<Control>,
    pub gpu: Option<Arc<ReimsGpuDevice>>,
}
impl Runner {
    pub fn worker(&self) {
        let result = catch_unwind(AssertUnwindSafe(|| self.run()));
        match result {
            Ok(Ok(why)) => self.control.stop(why),
            Ok(Err(e)) => self.control.fail(e),
            Err(_) => self.control.fail(device("vCPU thread panicked")),
        }
    }
    fn check_mmio(&self, status: BusAccessResult) -> Result<BusAccessResult> {
        if status == BusAccessResult::Fault
            && let Some(e) = self.gpu.as_ref().and_then(|g| g.fault())
        {
            return Err(e);
        }
        Ok(status)
    }
    fn run(&self) -> Result<Run> {
        let mut cpu = lock(&self.cpu.vcpu)?;
        let mut parked_at = None;
        while !self.control.stopped() {
            if cpu.vcpu_id() == 0 {
                cpu.request_interrupt_window(self.irq.pending_pic()?)?
            }
            let why = cpu.run(self)?;
            if self.cpu.halted.swap(false, Ordering::Relaxed) && !self.control.stopped() {
                // HLT has retired. APs and interruptible SMP guests wait in the
                // backend so LAPIC interrupts, INIT/SIPI and cancellation can wake them.
                if cpu.vcpu_id() != 0
                    || (self.control.cancel.len() > 1 && cpu.get_x86_regs()?.rflags & 0x200 != 0)
                {
                    use fyrun_types::X86VcpuRunState as State;
                    if cpu.get_run_state()? == State::Runnable {
                        cpu.set_run_state(State::Halted)?;
                    }
                    parked_at = Some(self.cpu.exits.load(Ordering::Relaxed));
                    continue;
                }
            }
            // A finite backend can run out of events while the CPU is asleep.
            // It has no wake source left. Never propagate that idle return to peers.
            if why == Run::Stop && parked_at.take() == Some(self.cpu.exits.load(Ordering::Relaxed))
            {
                let outcome = lock(&self.control.outcome)?;
                let stopped = self
                    .control
                    .stopped_cv
                    .wait_while(outcome, |_| !self.control.stopped())
                    .map_err(|_| device("halt wait poisoned"))?;
                return stopped.clone();
            }
            if why != Run::Continue {
                return Ok(why);
            }
        }
        Ok(Run::Stop)
    }
}
impl VcpuExitHandler for Runner {
    fn on_exit(&self, id: u32, exit: Exit) -> Result<C> {
        self.cpu.exits.fetch_add(1, Ordering::Relaxed);
        let result = match exit {
            Exit::IoPort(a) => {
                if !matches!(a.size, 1 | 2 | 4) {
                    return Err(device("invalid port width"));
                }
                let bus = self.bus.snapshot()?;
                let n = a.size as usize;
                if a.direction == IoDirection::Read {
                    let mut data = [0; 4];
                    if bus.io_read(a.port, &mut data[..n]) != BusAccessResult::Handled {
                        data[..n].fill(0xff)
                    }
                    C::IoRead {
                        value: u32::from_le_bytes(data),
                    }
                } else {
                    bus.io_write(a.port, &a.data.to_le_bytes()[..n]);
                    C::Continue
                }
            }
            Exit::Mmio(a) => {
                // WHP splits page-crossing operands, e.g. a dword at
                // page+0xffd arrives as two accesses of 3 and 1 bytes.
                if !(1..=8).contains(&a.size) {
                    return Err(device("invalid MMIO width"));
                }
                let bus = self.bus.snapshot()?;
                let n = a.size as usize;
                if a.direction == IoDirection::Read {
                    let mut data = [0; 8];
                    if self.check_mmio(bus.mmio_read(a.gpa, &mut data[..n]))?
                        != BusAccessResult::Handled
                    {
                        data[..n].fill(0xff)
                    }
                    C::MmioRead {
                        value: u64::from_le_bytes(data),
                    }
                } else {
                    // Unmapped and malformed writes (including NVMe Fault) are dropped.
                    // Transport and delivery errors travel separately through Control.
                    self.check_mmio(bus.mmio_write(a.gpa, &a.data.to_le_bytes()[..n]))?;
                    C::Continue
                }
            }
            // Backend policy includes per-vCPU APIC ID and dynamic OSXSAVE.
            Exit::Cpuid(q) => self
                .cpu
                .policy
                .as_ref()
                .map_or(C::Continue, |p| crate::boot::cpuid_apple::answer(p, id, q)),
            Exit::Msr(m) if !m.is_write && m.index == 0x17 => C::MsrRead { value: 0 },
            Exit::Msr(m) if m.index == 0x1a0 => {
                if m.is_write {
                    self.cpu.misc_enable.store(m.value, Ordering::Relaxed);
                    C::Continue
                } else {
                    C::MsrRead {
                        value: self.cpu.misc_enable.load(Ordering::Relaxed),
                    }
                }
            }
            Exit::Msr(m)
                if let Some(apple) = &self.cpu.apple
                    && let Some(result) = apple.access(m, self.control.cancel.len()) =>
            {
                result
            }
            Exit::Msr(m) if m.is_write && matches!(m.index, 0x175 | 0x176) => C::Continue,
            Exit::Msr(_) => C::InjectException {
                vector: 13,
                error_code: Some(0),
                payload: 0,
            },
            Exit::IoapicEoi { vector } => {
                self.irq.eoi(vector)?;
                C::Continue
            }
            Exit::InterruptWindow if id == 0 => {
                let vector = self.irq.acknowledge_pic()?;
                if self.irq.pending_pic()? {
                    self.control.wake_bsp()?
                }
                vector.map_or(C::Continue, |vector| C::InjectInterrupt { vector })
            }
            Exit::InterruptWindow => C::Continue,
            Exit::Canceled => C::Control(Run::Continue),
            Exit::Halt => {
                self.cpu.halted.store(true, Ordering::Relaxed);
                C::Control(Run::Stop)
            }
            Exit::Shutdown => C::Control(Run::Shutdown),
            Exit::Exception { vector, error_code } => C::InjectException {
                vector,
                error_code,
                payload: 0,
            },
            Exit::Sipi { .. } => {
                return Err(VmmError::Unsupported(
                    "software SIPI requires backend startup state",
                ));
            }
            Exit::Unknown(code) => return Err(device(format!("unhandled VM exit {code:#x}"))),
        };
        // Async GPU failures publish through Control::stopped (one acquire load).
        // A sticky cancel will stop the next entry. Finish reads and event
        // injection first: discarding a PIC acknowledgement here loses INTR
        // if a pause races an interrupt window.
        if self.control.stopped() && matches!(result, C::Continue | C::Control(Run::Continue)) {
            // The initiating worker already recorded the machine outcome.
            // A sibling must retire its own write without re-raising that error.
            return Ok(C::Control(Run::Stop));
        }
        Ok(result)
    }
}
