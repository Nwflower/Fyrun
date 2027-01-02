use crate::{HostNetBackend, Result, device, isa::Isa, vcpu_loop::Control};
use fyrun_devices::{
    pc::VirtualClock,
    usb::XhciController,
    virtio::{VirtioInputInjector, VirtioPci},
};
use fyrun_types::VmStateCodec;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

// A signal remains latched across deadline computation and the transition
// into wait. The worker never takes a device lock while holding this mutex.
#[derive(Default)]
pub(crate) struct Wake {
    pending: Mutex<bool>,
    cv: Condvar,
    drain: std::sync::atomic::AtomicBool,
}
impl Wake {
    pub(crate) fn signal(&self) {
        *self.pending.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.cv.notify_one();
    }
    fn wait(&self, timeout: Option<Duration>) -> Result<()> {
        let pending = crate::lock(&self.pending)?;
        let mut ready = match timeout {
            // Windows timed condvar waits can overshoot a 4 ms PIT tick
            // by a scheduler quantum. Use Rust's precise sleep for active
            // deadlines only, checking the latch between bounded slices.
            #[cfg(windows)]
            Some(delay) => {
                let start = std::time::Instant::now();
                let mut guard = pending;
                while !*guard {
                    let left = delay.saturating_sub(start.elapsed());
                    if left.is_zero() {
                        break;
                    }
                    drop(guard);
                    std::thread::sleep(left.min(Duration::from_millis(1)));
                    guard = crate::lock(&self.pending)?;
                }
                guard
            }
            #[cfg(not(windows))]
            Some(delay) => {
                self.cv
                    .wait_timeout_while(pending, delay, |p| !*p)
                    .map_err(|_| device("endpoint timed wait poisoned"))?
                    .0
            }
            None => self
                .cv
                .wait_while(pending, |p| !*p)
                .map_err(|_| device("endpoint wait poisoned"))?,
        };
        *ready = false;
        Ok(())
    }
}
// Keep periodic backend calls off both the PCI registry lock and vCPU threads.
// This worker is joined on every pause, including save, restore and teardown.
#[derive(Clone, Default)]
pub(crate) struct EndpointWork {
    pub(crate) hda: Option<Arc<fyrun_devices::pc::hda::HdaController>>,
    pub(crate) isa: Option<Arc<Isa>>,
    pub(crate) xhci: Option<Arc<XhciController>>,
    pub gpu: Option<Arc<VirtioPci>>,
    pub keyboard: Option<VirtioInputInjector>,
    pub tablet: Option<VirtioInputInjector>,
    pub net: Option<Arc<HostNetBackend>>,
    pub plugin: Option<Arc<crate::PluginBridge>>,
    pub virtio: Vec<Arc<VirtioPci>>,
    pub nvme: Vec<Arc<fyrun_devices::nvme::NvmeController>>,
}
impl EndpointWork {
    pub fn start(
        &self,
        control: Arc<Control>,
        clock: Arc<dyn VirtualClock>,
    ) -> Result<Option<std::thread::JoinHandle<()>>> {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        if self.isa.is_none() && self.xhci.is_none() && self.hda.is_none() && self.virtio.is_empty()
        {
            return Ok(None);
        }
        if let Some(isa) = &self.isa {
            isa.control.get_or_init(|| Arc::downgrade(&control));
        }
        let event = control.endpoints.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || event.signal());
        if let Some(hc) = &self.xhci {
            hc.set_run_changed(wake.clone())?;
        }
        let event = control.endpoints.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            event
                .drain
                .store(true, std::sync::atomic::Ordering::Release);
            event.signal();
        });
        for ctrl in self.virtio.iter().filter(|d| d.synchronous()) {
            ctrl.set_continuation(wake.clone())?;
        }
        let work = self.clone();
        let worker = std::thread::Builder::new()
            .name("x86-pci".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| work.run(&control, clock.as_ref())));
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => control.fail(e),
                    Err(_) => control.fail(device("PCI worker panicked")),
                }
            })
            .map_err(device)?;
        Ok(Some(worker))
    }
    fn run(&self, control: &Control, clock: &dyn VirtualClock) -> Result<()> {
        const MICROFRAME_NS: u64 = 125_000;
        const SERVICE_NS: u64 = 1_000_000;
        let periodic = self.hda.is_some()
            || self.plugin.is_some()
            || self.virtio.iter().any(|d| !d.synchronous());
        let mut last_frame = None;
        let mut next_service = 0;
        let mut first = true;
        while !control.stopped() {
            let now = clock.now_ns();
            let mut deadline = None;
            if let Some(isa) = &self.isa {
                deadline = isa.next_pit_deadline_ns(now)?;
                if deadline == Some(now) {
                    isa.poll_pit()?;
                    deadline = isa.next_pit_deadline_ns(now)?;
                }
            }
            if let Some(hc) = &self.xhci
                && hc.running()?
            {
                let last = last_frame.get_or_insert(now);
                let frames = now.saturating_sub(*last) / MICROFRAME_NS;
                if frames > 0 {
                    hc.advance_microframes(frames.min(u64::from(u32::MAX)) as u32)?;
                    *last += frames * MICROFRAME_NS;
                }
                let next = last.saturating_add(MICROFRAME_NS);
                deadline = Some(deadline.map_or(next, |t| t.min(next)));
            } else {
                last_frame = None;
            }
            if first
                || control
                    .endpoints
                    .drain
                    .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                for ctrl in self.virtio.iter().filter(|d| d.synchronous()) {
                    // A restored ring may contain submitted descriptors even
                    // though the host-only pending bitmap was cleared.
                    ctrl.poll()?;
                    if let Some(e) = ctrl.take_reset_error()? {
                        return Err(e);
                    }
                }
                first = false;
            }
            if periodic {
                if now >= next_service {
                    if let Some(hda) = &self.hda {
                        hda.poll()?;
                    }
                    if let Some(plugin) = &self.plugin {
                        plugin.poll()?;
                    }
                    for ctrl in self.virtio.iter().filter(|d| !d.synchronous()) {
                        if ctrl.slot() == fyrun_devices::PciSlot::VirtioGpu {
                            if let Some(e) = ctrl.take_gpu_error()? {
                                return Err(e);
                            }
                        } else {
                            ctrl.poll()?;
                        }
                        if let Some(e) = ctrl.take_reset_error()? {
                            return Err(e);
                        }
                    }
                    next_service = clock.now_ns().saturating_add(SERVICE_NS);
                }
                deadline = Some(deadline.map_or(next_service, |t| t.min(next_service)));
            }
            control
                .endpoints
                .wait(deadline.map(|t| Duration::from_nanos(t.saturating_sub(clock.now_ns()))))?;
        }
        Ok(())
    }
    pub fn close(&self) -> Result<()> {
        // Quiescing closes any prepared or running host audio stream.
        let mut result = self.net.as_ref().map_or(Ok(()), |net| net.shutdown());
        if let Some(hda) = &self.hda {
            result = fyrun_host::output::combine(result, hda.quiesce());
        }
        for ctrl in &self.virtio {
            // A running 3D context may refuse migration. Its worker is
            // joined by VirtioPci::drop, not by a snapshot readiness check.
            if ctrl.slot() != fyrun_devices::PciSlot::VirtioGpu
                && let Err(e) = ctrl.quiesce()
            {
                result = Err(match result {
                    Ok(()) => e,
                    Err(prev) => device(format!("{prev}, {e}")),
                });
            }
        }
        if let Some(plugin) = &self.plugin
            && let Err(e) = plugin.close()
        {
            result = Err(match result {
                Ok(()) => e,
                Err(prev) => device(format!("{prev}, {e}")),
            });
        }
        for ctrl in &self.nvme {
            if let Err(e) = ctrl.finish_shutdown() {
                result = Err(match result {
                    Ok(()) => e,
                    Err(prev) => device(format!("{prev}, {e}")),
                });
            }
        }
        result
    }
}
