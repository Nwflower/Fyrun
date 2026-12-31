//! Host-specific wiring for ARM64. Only the CLI depends on both machine crates.
use std::sync::Arc;
use vmm_arm64_exec::platform::{Arm64ControlHandler, Arm64ControlServer, Arm64Machine};
use vmm_contracts::{BlockBackend, VmmError};
use vmm_core::control::ControlEndpointSpec;
use vmm_host::IpcAddress;

type Control = (Arc<Arm64ControlHandler>, Arm64ControlServer);

pub(super) fn start(
    spec: Option<ControlEndpointSpec>,
    machine: &Arc<Arm64Machine>,
    disks: &[Arc<dyn BlockBackend>],
) -> Result<Option<Control>, VmmError> {
    let Some(spec) = spec else { return Ok(None) };
    let handler =
        Arc::new(Arm64ControlHandler::new(machine.clone()).with_writable_disks(disks.to_vec()));
    let server = match spec {
        ControlEndpointSpec::Stdio => Arm64ControlServer::start_stdio(handler.clone())?,
        ControlEndpointSpec::NamedPipe(pipe) => {
            Arm64ControlServer::start(IpcAddress::NamedPipe(pipe), handler.clone())?
        }
        ControlEndpointSpec::UnixSocket(path) => {
            Arm64ControlServer::start(IpcAddress::UnixSocket(path.into()), handler.clone())?
        }
    };
    Ok(Some((handler, server)))
}
