//! Deterministic, platform-independent backend. Synthetic offsets are mock-only.
use super::{
    BAR2_REGION_SIZE, BAR5_SIZE, HostSpan, ReimsGpuBackend, ReimsGpuHost, error, lock,
    vmstate::state,
};
use std::io::{Read, Write};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use vmm_contracts::{Gpa, NotifierHandle, VmmError};
use vmm_core::memory::{AlignedBacking, MemoryBacking};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockEvent {
    Read(u64),
    Write(u64, u32),
    Page(u64, u32),
    Control(NotifierHandle),
    Added(Gpa),
    Removed(Gpa),
    Reset,
    Quiesce,
    Resume,
    Save,
    Load,
}

pub struct MockReimsGpuBackend {
    host: Arc<dyn ReimsGpuHost>,
    region: AlignedBacking,
    scanouts: Option<AlignedBacking>,
    open: AtomicBool,
    pool: (Gpa, u64),
    pieces: Mutex<Vec<AlignedBacking>>,
    regs: Mutex<[u32; 512]>,
    events: Mutex<Vec<MockEvent>>,
    refuse: AtomicBool,
    refuse_quiesce: AtomicBool,
    stopped: AtomicBool,
}

impl MockReimsGpuBackend {
    pub const OPEN: u64 = 0x7f8;
    pub const INTERRUPT: u64 = 0x7fc;

    pub fn new(
        host: Arc<dyn ReimsGpuHost>,
        connected_displays: bool,
        pool: (Gpa, u64),
    ) -> Result<Self, VmmError> {
        Ok(Self {
            host,
            region: AlignedBacking::allocate(BAR2_REGION_SIZE as usize)?,
            scanouts: connected_displays
                .then(|| AlignedBacking::allocate(BAR5_SIZE as usize))
                .transpose()?,
            open: AtomicBool::default(),
            pool,
            pieces: Mutex::default(),
            regs: Mutex::new([0; 512]),
            events: Mutex::default(),
            refuse: AtomicBool::default(),
            refuse_quiesce: AtomicBool::default(),
            stopped: AtomicBool::default(),
        })
    }
    pub fn host(&self) -> &Arc<dyn ReimsGpuHost> {
        &self.host
    }
    /// Own each requested allocation until mock destruction, including refused adds.
    ///
    /// # Safety
    /// This mock must be the backend installed for its host. Only that pairing
    /// guarantees the transport pins these allocations through final retirement.
    /// Each request has distinct storage. Duplicate GPAs are for negative tests
    /// only and their unacknowledged storage stays owned until destruction.
    pub unsafe fn request_pool(&self, gpa: Gpa, len: usize) -> Result<(), VmmError> {
        let backing = AlignedBacking::allocate(len)?;
        let ptr = Self::span(&backing).ptr;
        lock(&self.pieces)?.push(backing);
        // SAFETY: The fresh allocation stays owned through removal acknowledgement.
        // Its only users access it via guest memory operations.
        unsafe {
            self.host.pool_add(gpa, ptr, len as u64);
        }
        Ok(())
    }
    pub fn events(&self) -> Vec<MockEvent> {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    /// Refuse the non-mutating readiness check independently of quiescing.
    pub fn refuse_snapshot(&self, refuse: bool) {
        self.refuse.store(refuse, Ordering::Release);
    }
    pub fn refuse_quiesce(&self, refuse: bool) {
        self.refuse_quiesce.store(refuse, Ordering::Release);
    }
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    fn event(&self, event: MockEvent) {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(event);
    }
    fn span(b: &AlignedBacking) -> HostSpan {
        HostSpan {
            // SAFETY: AlignedBacking holds a non-null allocation throughout its life.
            ptr: unsafe { NonNull::new_unchecked(b.as_ptr()) },
            len: b.len() as u64,
        }
    }
}

// SAFETY: AlignedBacking owns fixed, page-aligned allocations for the full lifetime
// of the mock. Mock operations touch only register state, never aliased BAR bytes.
// Mock notifiers are values. Test pool providers obey the unsafe pool_add contract.
unsafe impl ReimsGpuBackend for MockReimsGpuBackend {
    fn region(&self) -> HostSpan {
        Self::span(&self.region)
    }
    fn scanouts(&self) -> Option<HostSpan> {
        self.scanouts.as_ref().map(Self::span)
    }
    fn scanouts_open(&self) -> bool {
        self.scanouts.is_some() && self.open.load(Ordering::Acquire)
    }
    fn mmio_read(&self, offset: u64) -> u32 {
        self.event(MockEvent::Read(offset));
        self.regs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get((offset / 4) as usize)
            .copied()
            .unwrap_or(0)
    }
    fn mmio_write(&self, offset: u64, value: u32) {
        self.event(MockEvent::Write(offset, value));
        {
            let mut regs = self.regs.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(reg) = regs.get_mut((offset / 4) as usize) {
                *reg = value;
            }
            if offset == Self::OPEN {
                self.open.store(value != 0, Ordering::Release);
            }
        }
        if offset == Self::INTERRUPT {
            self.host.raise_interrupt(0);
        }
    }
    fn doorbell_write(&self, offset: u64, value: u32) {
        self.event(MockEvent::Page(offset, value));
    }
    fn set_control_doorbell(&self, h: NotifierHandle) -> Result<(), VmmError> {
        self.event(MockEvent::Control(h));
        Ok(())
    }
    fn pool_range(&self) -> (Gpa, u64) {
        self.pool
    }
    fn pool_added(&self, gpa: Gpa) -> Result<(), VmmError> {
        self.event(MockEvent::Added(gpa));
        Ok(())
    }
    fn pool_removed(&self, gpa: Gpa) -> Result<(), VmmError> {
        // The public mock callback can be invoked directly by a test. Only
        // final destruction proves the transport has released all raw spans.
        self.event(MockEvent::Removed(gpa));
        Ok(())
    }
    fn reset(&self) -> Result<(), VmmError> {
        lock(&self.regs)?.fill(0);
        self.open.store(false, Ordering::Release);
        self.event(MockEvent::Reset);
        Ok(())
    }
    fn snapshot_check(&self) -> Result<(), VmmError> {
        if self.refuse.load(Ordering::Acquire) {
            Err(error("mock snapshot refused"))
        } else {
            Ok(())
        }
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        if self.refuse_quiesce.load(Ordering::Acquire) {
            return Err(error("mock quiesce refused"));
        }
        self.stopped.store(true, Ordering::Release);
        self.event(MockEvent::Quiesce);
        Ok(())
    }
    fn unquiesce(&self) -> Result<(), VmmError> {
        self.stopped.store(false, Ordering::Release);
        self.event(MockEvent::Resume);
        Ok(())
    }
    fn snapshot_save(&self, w: &mut dyn Write) -> Result<(), VmmError> {
        self.event(MockEvent::Save);
        let regs = *lock(&self.regs)?;
        for value in regs {
            w.write_all(&value.to_le_bytes()).map_err(state)?;
        }
        Ok(())
    }
    fn snapshot_load(&self, r: &mut dyn Read) -> Result<(), VmmError> {
        self.event(MockEvent::Load);
        let mut regs = [0; 512];
        for value in &mut regs {
            let mut bytes = [0; 4];
            r.read_exact(&mut bytes).map_err(state)?;
            *value = u32::from_le_bytes(bytes);
        }
        self.open
            .store(regs[Self::OPEN as usize / 4] != 0, Ordering::Release);
        *lock(&self.regs)? = regs;
        Ok(())
    }
}
