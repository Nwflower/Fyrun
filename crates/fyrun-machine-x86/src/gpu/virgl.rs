//! Renderer selection and detached 2D migration. The live renderer owns
//! process-global state, so preflight reuses its immutable capability identity.
use crate::{Machine, Result, device};
use fyrun_devices::virtio::*;
use fyrun_types::GuestMemory;
use std::sync::{Arc, OnceLock};

type Gpu = Box<dyn VirtioGpuBackend>;
fn choose<T>(
    kind: GpuBackendKind,
    native: impl FnOnce() -> Result<T>,
    soft: impl FnOnce() -> Result<T>,
) -> Result<T> {
    match kind {
        GpuBackendKind::Soft2d => soft(),
        GpuBackendKind::Virgl => native(),
        GpuBackendKind::Auto => native().or_else(|e| {
            eprintln!("VirGL unavailable ({e}), using 2D");
            soft()
        }),
    }
}
impl Machine {
    pub fn attach_virtio_gpu_kind(
        &mut self,
        kind: GpuBackendKind,
        config: GpuDisplayConfig,
    ) -> Result<Arc<VirtioPci>> {
        let identity = OnceLock::<Vec<GpuCapsetInfo>>::new();
        self.attach_virtio_gpu_with_backend(config, move |frames| {
            let soft = || Soft2dBackend::new(config, frames.clone());
            if let Some(caps) = identity.get() {
                if caps.is_empty() {
                    return Ok(Box::new(soft()?));
                }
                return Ok(Box::new(Decoder {
                    soft: soft()?,
                    caps: caps.clone(),
                }));
            }
            let gpu = choose::<Gpu>(
                kind,
                || {
                    #[cfg(all(windows, target_arch = "x86_64"))]
                    {
                        fyrun_gpu_native::virgl::create(config, frames.clone())
                    }
                    #[cfg(not(all(windows, target_arch = "x86_64")))]
                    {
                        Err(fyrun_types::VmmError::Unsupported(
                            "VirGL requires Windows x86_64",
                        ))
                    }
                },
                || Ok(Box::new(soft()?)),
            )?;
            let caps = (0..gpu.caps().num_capsets)
                .map(|i| {
                    gpu.capset_info(i)
                        .map_err(|_| device("missing VirGL capset"))
                })
                .collect::<Result<Vec<_>>>()?;
            identity
                .set(caps)
                .map_err(|_| device("GPU initialized twice"))?;
            Ok(gpu)
        })
    }
}
struct Decoder {
    soft: Soft2dBackend,
    caps: Vec<GpuCapsetInfo>,
}
impl VirtioGpuBackend for Decoder {
    fn name(&self) -> &'static str {
        "virgl"
    }
    fn caps(&self) -> GpuBackendCaps {
        GpuBackendCaps {
            features: gpu_proto::VIRGL,
            num_capsets: self.caps.len() as u32,
        }
    }
    fn capset_info(&self, index: u32) -> GpuResult<GpuCapsetInfo> {
        self.caps
            .get(index as usize)
            .copied()
            .ok_or(GpuBackendError::Guest(gpu_proto::INVALID_PARAMETER))
    }
    fn execute(
        &mut self,
        _: u32,
        _: GpuCommand<'_>,
        _: &dyn GuestMemory,
    ) -> GpuResult<GpuResponse> {
        Err(device("GPU execution during restore preflight").into())
    }
    fn check_save_ready(&self) -> Result<()> {
        self.soft.check_save_ready()
    }
    fn snapshot_2d(&self) -> Result<Vec<u8>> {
        self.soft.snapshot_2d()
    }
    fn restore_2d(&mut self, bytes: &[u8], mem: &dyn GuestMemory) -> Result<()> {
        self.soft.restore_2d(bytes, mem)
    }
    fn reset(&mut self) -> Result<()> {
        self.soft.reset()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn missing() -> Result<&'static str> {
        Err(device("cannot load libvirglrenderer-1.dll"))
    }
    #[test]
    fn auto_falls_back_on_dll_failure() {
        assert_eq!(
            choose(GpuBackendKind::Auto, missing, || Ok("2d")).unwrap(),
            "2d"
        );
        assert_eq!(
            choose(GpuBackendKind::Auto, || Ok("virgl"), || Ok("2d")).unwrap(),
            "virgl"
        );
    }
    #[test]
    fn explicit_virgl_propagates_dll_failure() {
        assert!(
            choose(GpuBackendKind::Virgl, missing, || Ok("2d"))
                .unwrap_err()
                .to_string()
                .contains("libvirglrenderer-1.dll")
        );
    }
    #[test]
    fn backend_spelling_roundtrip() {
        for kind in [
            GpuBackendKind::Auto,
            GpuBackendKind::Soft2d,
            GpuBackendKind::Virgl,
        ] {
            assert_eq!(GpuBackendKind::parse(&kind.to_string()).unwrap(), kind);
        }
    }
}
