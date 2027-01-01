//! NVMe 1.4 PCIe endpoint with one namespace and independent completion queues.
#![deny(unsafe_code)]

mod admin;
mod engine;
mod io;
mod msix;
pub mod pci;
mod power;
pub mod prp;
mod regs;
mod vmstate;

use fyrun_types::{BlockBackend, BlockCaps, Gpa, GuestMemory, IrqSink, VmmError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

pub use pci::{NVME_BAR0_SIZE, NvmePciConfig};

const VERSION: u32 = 0x0001_0400;
const MDTS: u8 = 5;
const MAX_TRANSFER: usize = prp::PAGE << MDTS;
const MQES: u16 = 63;
pub const MAX_IO_QUEUES: u16 = 16;
const COUNT: usize = MAX_IO_QUEUES as usize + 1;
const MAX_ALLOCATION: u32 = (MAX_IO_QUEUES as u32 - 1) * 0x10001;
const AERL: u8 = 3;

/// Combined SCT/SC before shifting left to make room for the phase tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum Status {
    Success = 0,
    InvalidOpcode = 1,
    InvalidField = 2,
    CommandIdConflict = 3,
    DataTransfer = 4,
    Internal = 6,
    InvalidNamespace = 0xb,
    Sequence = 0xc,
    PrpOffset = 0x13,
    LbaRange = 0x80,
    InvalidCompletionQueue = 0x100,
    InvalidQueueId = 0x101,
    InvalidQueueSize = 0x102,
    AsyncLimit = 0x105,
    InvalidVector = 0x108,
    InvalidLog = 0x109,
    InvalidQueueDeletion = 0x10c,
    FeatureNotSaveable = 0x10d,
    ReadOnly = 0x182,
}

struct Command([u32; 16]);

impl Command {
    fn opcode(&self) -> u8 {
        self.0[0] as u8
    }
    fn cid(&self) -> u16 {
        (self.0[0] >> 16) as u16
    }
    fn nsid(&self) -> u32 {
        self.0[1]
    }
    fn qword(&self, index: usize) -> u64 {
        u64::from(self.0[index]) | (u64::from(self.0[index + 1]) << 32)
    }
    fn prp1(&self) -> u64 {
        self.qword(6)
    }
    fn prp2(&self) -> u64 {
        self.qword(8)
    }
}

#[derive(Clone, Copy)]
struct Ring {
    base: Gpa,
    size: u16,
    head: u16,
    tail: u16,
}

impl Ring {
    fn new(base: u64, zero_based_size: u16, limit: u16) -> Result<Self, Status> {
        if !(1..=limit).contains(&zero_based_size) {
            return Err(Status::InvalidQueueSize);
        }
        if !base.is_multiple_of(prp::PAGE as u64)
            || base
                .checked_add(u64::from(zero_based_size + 1) * 64 - 1)
                .is_none()
        {
            return Err(Status::InvalidField);
        }
        Ok(Self {
            base: Gpa(base),
            size: zero_based_size + 1,
            head: 0,
            tail: 0,
        })
    }

    fn used(&self) -> u16 {
        (self.tail + self.size - self.head) % self.size
    }

    fn set_tail(&mut self, tail: u16) -> Result<(), Status> {
        if tail >= self.size
            || (tail + self.size - self.tail) % self.size >= self.size - self.used()
        {
            return Err(Status::InvalidField);
        }
        self.tail = tail;
        Ok(())
    }

    fn set_head(&mut self, head: u16) -> Result<(), Status> {
        if head >= self.size || (head + self.size - self.head) % self.size > self.used() {
            return Err(Status::InvalidField);
        }
        self.head = head;
        Ok(())
    }

    fn fetch(&self, mem: &dyn GuestMemory) -> Result<Command, VmmError> {
        let mut bytes = [0; 64];
        let addr = self
            .base
            .checked_add(u64::from(self.head) * 64)
            .ok_or_else(|| VmmError::Device("NVMe SQ address overflow".into()))?;
        mem.read_gpa(addr, &mut bytes)?;
        Ok(Command(std::array::from_fn(|i| {
            u32::from_le_bytes(bytes.as_chunks::<4>().0[i])
        })))
    }
}

#[derive(Clone, Copy)]
struct CompletionQueue {
    publishing: bool,
    vector: u16,
    ring: Ring,
    phase: bool,
    ien: bool,
}

impl CompletionQueue {
    fn new(ring: Ring, ien: bool, vector: u16) -> Self {
        Self {
            ring,
            publishing: false,
            vector,
            phase: true,
            ien,
        }
    }

    fn advance(&mut self) {
        self.ring.tail = (self.ring.tail + 1) % self.ring.size;
        if self.ring.tail == 0 {
            self.phase = !self.phase;
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Queues {
    target: u16,
    sq: Option<Ring>,
    cq: Option<CompletionQueue>,
}

impl Queues {
    fn pending_irq(&self) -> bool {
        self.cq
            .as_ref()
            .is_some_and(|q| q.ien && q.ring.used() > u16::from(q.publishing))
    }

    fn doorbell(&mut self, completion: bool, words: &[[u8; 4]]) -> Result<(), Status> {
        let index =
            |word| u16::try_from(u32::from_le_bytes(word)).map_err(|_| Status::InvalidField);
        let value = index(words[0])?;
        if completion {
            return self
                .cq
                .as_mut()
                .ok_or(Status::InvalidQueueId)?
                .ring
                .set_head(value);
        }
        // For a combined 64-bit write, validate both indices before committing either.
        let sq = self.sq.as_mut().ok_or(Status::InvalidQueueId)?;
        let mut next = *sq;
        next.set_tail(value)?;
        if let Some(&head) = words.get(1) {
            self.cq
                .as_mut()
                .ok_or(Status::InvalidQueueId)?
                .ring
                .set_head(index(head)?)?;
        }
        *sq = next;
        Ok(())
    }
}

#[derive(Default)]
enum Lifecycle {
    #[default]
    Running,
    Draining,
    Paused,
}

#[derive(Default)]
struct NvmeState {
    lifecycle: Lifecycle,
    epoch: u64,
    busy: u32,
    signaling: bool,
    shutting_down: u32,
    /// Latched for the current controller epoch when a backend write, flush
    /// (including FUA and disabling VWC), or discard fails. Not cleared by a
    /// later `flush()` because a succeeding flush does not prove an earlier
    /// failed write was retried by the guest; clearing it would risk masking
    /// data loss. Cleared only on controller reset (`CC.EN=0`).
    epoch_io_failed: bool,
    shutdown_request: Option<u64>,
    shutdown_exit: bool,
    last_shutdown_error: Option<String>,
    cursor: usize,
    msix: msix::Msix,
    logs: admin::Logs,
    allocated: bool,
    pci: NvmePciConfig,
    irq_high: bool,
    mask: u32,
    cc: u32,
    csts: u32,
    aqa: u32,
    asq: u64,
    acq: u64,
    queues: [Queues; COUNT],
    async_cids: Vec<u16>,
    features: [u32; 12],
    power: power::Power,
}

struct ShutdownWorker {
    handle: Option<std::thread::JoinHandle<()>>,
    done: Arc<(Mutex<bool>, Condvar)>,
}

pub struct NvmeController {
    identity: u8,
    state: Arc<Mutex<NvmeState>>,
    drained: Arc<Condvar>,
    shutdown_worker: Mutex<Option<ShutdownWorker>>,
    mem: Arc<dyn GuestMemory>,
    block: Arc<dyn BlockBackend>,
    caps: BlockCaps,
    irq: Arc<dyn IrqSink>,
    irq_gsi: u32,
}

impl NvmeController {
    /// Drains any accepted shutdown flush request and returns any recorded
    /// shutdown flush failure. Never abandons an in-flight flush after a timeout;
    /// slow disks log a periodic diagnostic and continue waiting.
    pub fn finish_shutdown(&self) -> Result<(), VmmError> {
        if let Ok(mut s) = self.state.lock() {
            s.shutdown_exit = true;
            self.drained.notify_all();
        }
        let worker = self
            .shutdown_worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut worker) = worker {
            let (lock, cv) = &*worker.done;
            let start = std::time::Instant::now();
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*guard {
                let (next, timeout) = cv
                    .wait_timeout_while(guard, std::time::Duration::from_secs(5), |done| !*done)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
                if timeout.timed_out() && !*guard {
                    eprintln!(
                        "fyrun-devices: NVMe shutdown flush still in progress after {}s; continuing to wait",
                        start.elapsed().as_secs()
                    );
                }
            }
            drop(guard);
            if let Some(handle) = worker.handle.take()
                && handle.join().is_err()
            {
                return Err(VmmError::Device("NVMe shutdown worker panicked".into()));
            }
        }
        if let Some(msg) = self.state()?.last_shutdown_error.take() {
            return Err(VmmError::Storage(msg));
        }
        Ok(())
    }
}

impl Drop for NvmeController {
    fn drop(&mut self) {
        if let Err(e) = self.finish_shutdown() {
            eprintln!("fyrun-devices: NVMe shutdown on drop failed: {e}");
        }
    }
}

impl NvmeController {
    /// Starts in PCI reset state. Enable memory decoding and bus mastering via config space.
    pub fn new(
        mem: Arc<dyn GuestMemory>,
        block: Arc<dyn BlockBackend>,
        irq: Arc<dyn IrqSink>,
        irq_gsi: u32,
    ) -> Result<Self, VmmError> {
        let caps = block.caps();
        caps.validate()?;
        if caps.sector_size as usize > MAX_TRANSFER {
            return Err(VmmError::InvalidConfig("NVMe sector exceeds MDTS".into()));
        }
        Ok(Self {
            identity: 0,
            state: Arc::new(Mutex::new(NvmeState::new())),
            drained: Arc::new(Condvar::new()),
            shutdown_worker: Mutex::new(None),
            mem,
            block,
            caps,
            irq,
            irq_gsi,
        })
    }

    /// Keep the original Identify responses of both legacy boot controllers.
    /// Extra media have stable identities even when a boot disk is absent.
    pub fn for_slot(mut self, slot: crate::PciSlot) -> Result<Self, VmmError> {
        use crate::PciSlot;
        self.identity = match slot {
            PciSlot::NvmeSystem | PciSlot::NvmeOpenCore => 0,
            _ => PciSlot::NVME_EXTRAS
                .iter()
                .position(|&s| s == slot)
                .map(|i| i as u8 + 2)
                .ok_or_else(|| VmmError::InvalidConfig("not an NVMe slot".into()))?,
        };
        Ok(self)
    }

    fn state(&self) -> Result<MutexGuard<'_, NvmeState>, VmmError> {
        self.state
            .lock()
            .map_err(|_| VmmError::Device("NVMe lock poisoned".into()))
    }

    pub fn pci_config(&self) -> Result<NvmePciConfig, VmmError> {
        Ok(self.state()?.pci)
    }

    fn has_vwc(&self) -> bool {
        self.caps.supports_flush && !self.caps.read_only
    }

    pub fn config_read(&self, offset: u16, size: u8) -> Result<u32, VmmError> {
        Ok(self.state()?.pci.config_read(offset, size))
    }

    pub fn config_write(&self, offset: u16, size: u8, value: u32) -> Result<(), VmmError> {
        let mut state = self.state()?;
        state.require_running()?;
        let enabled = state.pci.msix_enabled();
        state.pci.config_write(offset, size, value);
        if enabled != state.pci.msix_enabled() {
            state.msix.pending = 0;
            if !enabled {
                for i in 0..COUNT {
                    if let Some(cq) = state.queues[i].cq
                        && cq.ien
                        && cq.ring.used() > u16::from(cq.publishing)
                    {
                        state.msix.pending |= 1 << cq.vector;
                    }
                }
            }
        }
        drop(state);
        self.service()
    }
}

impl NvmeState {
    fn new() -> Self {
        let mut state = Self::default();
        state.features[7] = MAX_ALLOCATION;
        state
    }

    fn require_running(&self) -> Result<(), VmmError> {
        if matches!(self.lifecycle, Lifecycle::Running) {
            Ok(())
        } else {
            Err(VmmError::VmState("NVMe quiesced".into()))
        }
    }
}
