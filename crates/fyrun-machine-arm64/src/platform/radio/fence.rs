//! RWLN schedules DMA on resume, independently of the peer wake worker.
//! Hold the device through PCI commit and the outer sparse RAM transfer.
use super::{Radio, Result};
use fyrun_devices::wireless::ReimsWlan;
use fyrun_types::{VmStateCodec, VmmError};
use std::{
    io::{Read, Write},
    sync::{
        Arc, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

pub(in crate::platform) struct FencedWlan {
    pub(super) wlan: Arc<ReimsWlan>,
    requested: AtomicBool,
}
impl FencedWlan {
    pub(super) fn new(wlan: Arc<ReimsWlan>) -> Self {
        Self {
            wlan,
            requested: AtomicBool::new(false),
        }
    }
    fn release(&self) -> Result<()> {
        if self.requested.swap(false, Ordering::AcqRel) {
            self.wlan.resume()?;
        }
        Ok(())
    }
}
impl VmStateCodec for FencedWlan {
    fn device_kind(&self) -> &'static str {
        self.wlan.device_kind()
    }
    fn instance_id(&self) -> String {
        self.wlan.instance_id()
    }
    fn state_version(&self) -> u32 {
        self.wlan.state_version()
    }
    fn check_save_ready(&self) -> Result<()> {
        self.wlan.check_save_ready()
    }
    fn quiesce(&self) -> Result<()> {
        self.wlan.quiesce()?;
        // A partial load must stay frozen until the rollback manager
        // explicitly requests resume, even if the undo save succeeded.
        self.requested.store(false, Ordering::Release);
        Ok(())
    }
    fn resume(&self) -> Result<()> {
        self.requested.store(true, Ordering::Release);
        Ok(())
    }
    fn save_to(&self, out: &mut dyn Write) -> Result<()> {
        self.wlan.save_to(out)
    }
    fn load_from(&self, version: u32, input: &mut dyn Read) -> Result<()> {
        self.wlan.load_from(version, input)
    }
}
pub(in crate::platform) struct Fence<'a> {
    radio: Option<&'a Radio>,
    _gate: Option<MutexGuard<'a, Option<VmmError>>>,
}
impl<'a> Fence<'a> {
    pub fn acquire(radio: Option<&'a Radio>) -> Result<Self> {
        Ok(Self {
            radio,
            _gate: radio.map(Radio::pause).transpose()?,
        })
    }
    pub fn release(&self) -> Result<()> {
        self.radio.map_or(Ok(()), |r| r.codec.release())
    }
}
impl Drop for Fence<'_> {
    fn drop(&mut self) {
        if let Err(err) = self.release() {
            eprintln!("wireless snapshot unwind: {err}");
        }
    }
}
