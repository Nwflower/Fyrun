use fyrun_control::protocol::ControlHandler;
use fyrun_control::server::{ControlServer as Server, ControlServerConfig};
use fyrun_host::ipc::{IpcAddress, StdioTransport};
use fyrun_types::VmmError;
use std::sync::Arc;

type Result<T> = std::result::Result<T, VmmError>;

const CONFIG: ControlServerConfig = ControlServerConfig {
    thread_prefix: "arm64-control",
    stop_on_disconnect: true,
};

pub struct Arm64ControlServer(Server);

impl Arm64ControlServer {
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
fn stdio_eof_and_quit_wake_the_machine() -> std::result::Result<(), Box<dyn std::error::Error>> {
    use crate::platform::{Arm64ControlHandler, Arm64Machine, Arm64MachineConfig, RAM_BASE};
    use std::{
        io::{self, Write},
        thread,
        time::{Duration, Instant},
    };

    for quit in [false, true] {
        let machine = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 16 << 20))?;
        let handler = Arc::new(Arm64ControlHandler::new(Arc::new(machine)));
        let (input, mut tx) = io::pipe()?;
        let (rx, output) = io::pipe()?;
        let stream = StdioTransport::from_pipes(input, output)?;
        let mut server = Arm64ControlServer::start_stdio_with(handler.clone(), stream)?;
        if quit {
            // Keep stdin open so EOF cannot mask a missed quit.
            writeln!(tx, r#"{{"id":1,"cmd":"quit"}}"#)?;
        } else {
            drop(tx);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while handler.stop_reason().is_none() {
            assert!(
                Instant::now() < deadline,
                "stdio disconnect did not stop VM"
            );
            thread::sleep(Duration::from_millis(1));
        }
        server.stop()?;
        assert_eq!(handler.status().state, "stopped");
        let replies = io::read_to_string(rx)?;
        assert_eq!(replies.lines().count(), if quit { 2 } else { 1 });
        if quit {
            assert!(replies.ends_with("{\"id\":1,\"result\":{\"ok\":true}}\n"));
        }
    }
    Ok(())
}
