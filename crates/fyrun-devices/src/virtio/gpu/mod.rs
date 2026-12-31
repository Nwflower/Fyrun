pub(super) mod backend;
mod gpu_2d;
pub(super) mod gpu_3d;
pub mod proto;
mod vmstate;
mod worker;

pub use gpu_2d::Soft2dBackend;
pub(super) use vmstate::LIMIT as STATE_LIMIT;
pub(super) use worker::Worker;

use super::*;
use proto::{EDID, RESOURCE_UUID, VIRGL};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GpuBackendKind {
    #[default]
    Auto,
    Soft2d,
    Virgl,
}
impl GpuBackendKind {
    /// Original spelling retained for existing device clients.
    #[allow(non_upper_case_globals)]
    pub const Soft2D: Self = Self::Soft2d;
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "auto" => Ok(Self::Auto),
            "2d" | "soft2d" => Ok(Self::Soft2d),
            "virgl" => Ok(Self::Virgl),
            _ => Err(VmmError::InvalidConfig(format!(
                "unknown GPU backend {raw}"
            ))),
        }
    }
}
impl std::fmt::Display for GpuBackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Soft2d => "2d",
            Self::Virgl => "virgl",
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuDisplayConfig {
    pub width: u32,
    pub height: u32,
    pub scanouts: u32,
}
impl GpuDisplayConfig {
    pub(super) fn validate(self) -> Result<()> {
        if !(1..=16).contains(&self.scanouts)
            || !(1..=4096).contains(&self.width)
            || !(1..=4096).contains(&self.height)
        {
            return Err(VmmError::InvalidConfig(
                "GPU display dimensions/count".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Info {
    pub display: GpuDisplayConfig,
    pub frames: FramePublisher,
    pub name: &'static str,
    pub caps: GpuBackendCaps,
    pub capsets: Vec<GpuCapsetInfo>,
}
impl Info {
    pub fn new(
        display: GpuDisplayConfig,
        frames: FramePublisher,
        b: &dyn VirtioGpuBackend,
    ) -> Result<Self> {
        let caps = b.caps();
        if caps.features & !(VIRGL | EDID | RESOURCE_UUID) != 0
            || (caps.features & VIRGL != 0) != (caps.num_capsets != 0)
            || caps.num_capsets > 64
        {
            return Err(fault("invalid GPU features or capset count"));
        }
        let mut capsets = Vec::new();
        for i in 0..caps.num_capsets {
            let c = b.capset_info(i).map_err(|e| match e {
                GpuBackendError::Fatal(e) => e,
                GpuBackendError::Guest(_) => fault("GPU missing advertised capset"),
            })?;
            if c.id == 0
                || c.max_size == 0
                || c.max_size > 1 << 20
                || capsets.iter().any(|p: &GpuCapsetInfo| p.id == c.id)
            {
                return Err(fault("invalid GPU capset metadata"));
            }
            capsets.push(c);
        }
        Ok(Self {
            display,
            frames,
            name: b.name(),
            caps,
            capsets,
        })
    }
    pub fn config(&self, events: u32) -> Vec<u8> {
        [events, 0, self.display.scanouts, self.caps.num_capsets]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect()
    }
}
impl VirtioPci {
    pub fn gpu(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        config: GpuDisplayConfig,
    ) -> Result<Self> {
        Self::gpu_with_backend(mem, sink, gsi, config, move |frames| {
            Ok(Box::new(Soft2dBackend::new(config, frames)?))
        })
    }
    pub fn gpu_with_backend(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        config: GpuDisplayConfig,
        make: impl FnOnce(FramePublisher) -> Result<Box<dyn VirtioGpuBackend>> + Send + 'static,
    ) -> Result<Self> {
        config.validate()?;
        worker::start(mem, sink, gsi, config, make)
    }
    pub fn gpu_display(&self, index: u32) -> Result<GpuDisplay> {
        self.gpu_info()?.frames.snapshot(index)
    }
    pub fn gpu_backend_name(&self) -> Result<&'static str> {
        Ok(self.gpu_info()?.name)
    }
    pub(super) fn gpu_info(&self) -> Result<&Info> {
        match &self.backend {
            Backend::Gpu(g) => Ok(g),
            _ => Err(fault("GPU required")),
        }
    }
    pub fn gpu_display_changed(&self) -> Result<()> {
        self.gpu_info()?;
        let mut s = self.lock()?;
        if s.paused || s.resetting {
            return Err(fault("GPU suspended"));
        }
        s.media.events |= 1;
        s.regs.changed();
        drop(s);
        self.deliver()
    }
}
