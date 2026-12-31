use crate::Result;
use fyrun_control::protocol::ControlHandler;
use fyrun_control::server::{ControlServer as Server, ControlServerConfig};
use fyrun_host::ipc::{IpcAddress, StdioTransport};
use std::sync::Arc;

const CONFIG: ControlServerConfig = ControlServerConfig {
    thread_prefix: "x86-control",
    stop_on_disconnect: false,
};

pub struct ControlServer(Server);

impl ControlServer {
    pub fn start(addr: IpcAddress, handler: Arc<dyn ControlHandler>) -> Result<Self> {
        Server::start(CONFIG, addr, handler).map(Self)
    }

    /// Opt in to exclusive, redirected JSON-lines stdin/stdout.
    pub fn start_stdio(handler: Arc<dyn ControlHandler>) -> Result<Self> {
        Server::start_stdio(CONFIG, handler).map(Self)
    }

    pub fn start_stdio_with(
        handler: Arc<dyn ControlHandler>,
        stream: StdioTransport,
    ) -> Result<Self> {
        Server::start_stdio_with(CONFIG, handler, stream).map(Self)
    }

    pub fn stop(&mut self) -> Result<()> {
        self.0.stop()
    }
}

#[test]
fn stdio_eof_leaves_machine_alive() -> std::result::Result<(), Box<dyn std::error::Error>> {
    use crate::{Boot, Machine, MachineControlHandle, Topology, X86GuestProfile};
    use fyrun_hypervisor::MockHypervisorVm;
    use std::io;

    let topology = Topology::new(X86GuestProfile::LinuxGpu.blueprint(1)?, 4 << 20, None)?;
    let machine = Machine::new(
        topology,
        Arc::new(MockHypervisorVm::default()),
        Boot::Manual,
    )?;
    let handler = Arc::new(MachineControlHandle::new(machine));
    let (input, tx) = io::pipe()?;
    let (rx, output) = io::pipe()?;
    let stream = StdioTransport::from_pipes(input, output)?;
    let mut server = ControlServer::start_stdio_with(handler.clone(), stream)?;
    drop(tx);
    // Wait for the worker to close stdout before stop() can mask a disconnect.
    assert_eq!(io::read_to_string(rx)?.lines().count(), 1);
    server.stop()?;
    assert_eq!(handler.stop_reason(), None);
    Ok(())
}
