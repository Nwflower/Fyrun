use super::*;
pub use fyrun_types::backend::RngBackend;

pub enum RngProfile {
    Standard,
    AppleVmapple,
}

pub struct VirtioRng {
    backend: Mutex<Box<dyn RngBackend>>,
    profile: RngProfile,
}

impl VirtioPci {
    pub fn rng(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: impl RngBackend + 'static,
    ) -> Self {
        Self::rng_with_profile(mem, sink, gsi, backend, RngProfile::Standard)
    }
    pub fn rng_with_profile(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: impl RngBackend + 'static,
        profile: RngProfile,
    ) -> Self {
        Self::new(
            mem,
            sink,
            gsi,
            Backend::Rng(VirtioRng {
                backend: Mutex::new(Box::new(backend)),
                profile,
            }),
            Media::default(),
            1,
        )
    }
}
impl VirtioRng {
    pub(super) fn queue_size(&self) -> u16 {
        match self.profile {
            RngProfile::Standard => 64,
            // With 64 descriptors macOS can place the used ring just 16 bytes
            // after the start of the 134-byte available ring. Give the descriptor
            // table a whole 4 KiB so the driver allocates disjoint rings.
            RngProfile::AppleVmapple => 256,
        }
    }

    pub(super) fn process(&self, chain: Chain) -> Result<Batch> {
        if chain.readable || chain.capacity == 0 {
            return Err(fault("rng requires writable descriptors"));
        }
        let mut bytes = vec![0; chain.capacity];
        self.backend
            .lock()
            .map_err(|_| fault("rng backend poisoned"))?
            .fill(&mut bytes)?;
        Ok(vec![(chain, bytes)])
    }
}
