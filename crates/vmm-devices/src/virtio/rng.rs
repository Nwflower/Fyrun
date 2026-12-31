use super::*;

/// The host supplies an entropy source. Success must initialize the entire buffer.
pub trait RngBackend: Send {
    fn fill(&mut self, bytes: &mut [u8]) -> Result<()>;
}

pub struct VirtioRng(Mutex<Box<dyn RngBackend>>);

impl VirtioPci {
    pub fn rng(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: impl RngBackend + 'static,
    ) -> Self {
        Self::new(
            mem,
            sink,
            gsi,
            Backend::Rng(VirtioRng(Mutex::new(Box::new(backend)))),
            Media::default(),
            1,
        )
    }
}
impl VirtioRng {
    pub(super) fn process(&self, chain: Chain) -> Result<Batch> {
        if chain.readable || chain.capacity == 0 {
            return Err(fault("rng requires writable descriptors"));
        }
        let mut bytes = vec![0; chain.capacity];
        self.0
            .lock()
            .map_err(|_| fault("rng backend poisoned"))?
            .fill(&mut bytes)?;
        Ok(vec![(chain, bytes)])
    }
}
