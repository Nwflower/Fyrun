use fyrun_hypervisor::{HypervisorVm, MockHypervisorVm, VcpuCanceller, VcpuHandle};
use fyrun_types::*;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

struct CountCancel(Arc<dyn VcpuCanceller>, Arc<AtomicUsize>);
impl VcpuCanceller for CountCancel {
    fn vcpu_id(&self) -> u32 {
        self.0.vcpu_id()
    }
    fn cancel(&self) -> Result<(), VmmError> {
        self.1.fetch_or(1 << self.vcpu_id(), Ordering::SeqCst);
        self.0.cancel()
    }
}

#[derive(Default)]
pub struct Recorder {
    pub inner: MockHypervisorVm,
    pub wrap_vcpu: Option<Box<dyn Fn(VcpuHandle) -> VcpuHandle + Send + Sync>>,
    pub cancelled: Arc<AtomicUsize>,
    pub msgs: Mutex<Vec<MsiMessage>>,
    pub fail: AtomicBool,
    pub unmaps: AtomicUsize,
    pub refusals: AtomicUsize,
    pub panic_unmap: AtomicBool,
    pub maps: Mutex<Vec<(MappingToken, HostMapping)>>,
    pub bells: AtomicUsize,
}

impl HypervisorVm for Recorder {
    fn caps(&self) -> HypervisorCaps {
        HypervisorCaps {
            doorbell_unique_match_only: true,
            ..self.inner.caps()
        }
    }
    fn create_vcpu(&self, id: u32) -> Result<VcpuHandle, VmmError> {
        let mut h = self.inner.create_vcpu(id)?;
        h.canceller = Arc::new(CountCancel(h.canceller, self.cancelled.clone()));
        Ok(match &self.wrap_vcpu {
            Some(wrap) => wrap(h),
            None => h,
        })
    }
    unsafe fn map_region(&self, g: Gpa, m: HostMapping) -> Result<MappingToken, VmmError> {
        // SAFETY: Forward the caller's exact mapping and lifetime to the mock.
        let token = unsafe { self.inner.map_region(g, m) }?;
        self.maps.lock().unwrap().push((token, m));
        Ok(token)
    }
    fn unmap_region(&self, t: MappingToken) -> Result<(), VmmError> {
        let n = self.unmaps.fetch_add(1, Ordering::SeqCst);
        assert!(!self.panic_unmap.load(Ordering::SeqCst), "unmap unwind");
        if n < self.refusals.load(Ordering::SeqCst) {
            return Err(VmmError::Device("refused unmap".into()));
        }
        self.inner.unmap_region(t)?;
        self.maps.lock().unwrap().retain(|(id, _)| *id != t);
        Ok(())
    }
    fn signal_msi(&self, m: MsiMessage) -> Result<(), VmmError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(VmmError::Device("MSI failed".into()));
        }
        self.msgs.lock().unwrap().push(m);
        Ok(())
    }
    fn set_gsi_routes(&self, r: &[GsiRoute]) -> Result<(), VmmError> {
        self.inner.set_gsi_routes(r)
    }
    fn register_irqfd(&self, g: u32, n: NotifierHandle) -> Result<Option<IrqFdToken>, VmmError> {
        self.inner.register_irqfd(g, n)
    }
    fn unregister_irqfd(&self, t: IrqFdToken) -> Result<(), VmmError> {
        self.inner.unregister_irqfd(t)
    }
    fn register_doorbell(
        &self,
        d: DoorbellMatch,
        n: NotifierHandle,
    ) -> Result<Option<DoorbellToken>, VmmError> {
        let result = self.inner.register_doorbell(d, n)?;
        if result.is_some() {
            self.bells.fetch_add(1, Ordering::SeqCst);
        }
        Ok(result)
    }
    fn unregister_doorbell(&self, t: DoorbellToken) -> Result<(), VmmError> {
        self.inner.unregister_doorbell(t)?;
        self.bells.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }
    fn query_dirty_bitmap(
        &self,
        t: MappingToken,
        o: u64,
        l: u64,
        b: &mut [u64],
    ) -> Result<(), VmmError> {
        self.inner.query_dirty_bitmap(t, o, l, b)
    }
    fn prefault_region(&self, t: MappingToken, o: u64, l: u64) -> Result<(), VmmError> {
        self.inner.prefault_region(t, o, l)
    }
    fn reset(&self) -> Result<(), VmmError> {
        self.inner.reset()
    }
}
