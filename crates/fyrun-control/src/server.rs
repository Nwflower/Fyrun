//! Shared JSON-lines v1 control transport.
use fyrun_types::VmmError;
type Result<T> = std::result::Result<T, VmmError>;
fn device(why: impl ToString) -> VmmError {
    VmmError::Device(why.to_string())
}
use crate::{
    protocol::ControlHandler,
    session::{ControlSession, SessionMode},
};
use fyrun_host::ipc::{IpcAddress, IpcListener, IpcStream, StdioTransport};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, Builder, JoinHandle},
    time::Duration,
};

const POLL: Duration = Duration::from_millis(40);
const LIMIT: usize = 8;

#[derive(Clone, Copy)]
pub struct ControlServerConfig {
    pub thread_prefix: &'static str,
    /// Wake parked vCPUs on server failure or loss of the sole stdio session.
    /// An individual IPC client disconnect never ends the server.
    pub stop_on_disconnect: bool,
}

struct Shared {
    config: ControlServerConfig,
    listener: Option<IpcListener>,
    stopping: AtomicBool,
    handler: Arc<dyn ControlHandler>,
}

pub struct ControlServer {
    worker: Option<(Arc<Shared>, JoinHandle<Result<()>>)>,
}

impl ControlServer {
    pub fn start(
        config: ControlServerConfig,
        addr: IpcAddress,
        handler: Arc<dyn ControlHandler>,
    ) -> Result<Self> {
        let shared = Arc::new(Shared {
            config,
            listener: Some(IpcListener::bind(addr)?),
            stopping: AtomicBool::new(false),
            handler,
        });
        let server = shared.clone();
        let accept = Builder::new()
            .name(config.thread_prefix.into())
            .spawn(move || server.finish(server.run()))
            .map_err(device)?;
        Ok(Self {
            worker: Some((shared, accept)),
        })
    }

    /// Opt in to exclusive, redirected JSON-lines stdin/stdout.
    pub fn start_stdio(
        config: ControlServerConfig,
        handler: Arc<dyn ControlHandler>,
    ) -> Result<Self> {
        Self::start_stdio_with(config, handler, StdioTransport::open().map_err(device)?)
    }

    pub fn start_stdio_with(
        config: ControlServerConfig,
        handler: Arc<dyn ControlHandler>,
        mut stream: StdioTransport,
    ) -> Result<Self> {
        let shared = Arc::new(Shared {
            config,
            listener: None,
            stopping: AtomicBool::new(false),
            handler,
        });
        let mut session = ControlSession::new(SessionMode::Stdio, fyrun_host::current_host_pid());
        session
            .send_ready(&mut stream, shared.handler.as_ref())
            .map_err(device)?;
        let server = shared.clone();
        let worker = Builder::new()
            .name(format!("{}-stdio", config.thread_prefix))
            .spawn(move || {
                let result =
                    session.serve_duplex(&mut stream, server.handler.as_ref(), &server.stopping);
                server.finish(result.map(|_| ()).map_err(device))
            })
            .map_err(device)?;
        Ok(Self {
            worker: Some((shared, worker)),
        })
    }

    pub fn stop(&mut self) -> Result<()> {
        let Some((shared, worker)) = self.worker.take() else {
            return Ok(());
        };
        shared.stopping.store(true, Ordering::Release);
        let wake = shared
            .listener
            .as_ref()
            .map_or(Ok(()), IpcListener::shutdown);
        let joined = worker
            .join()
            .unwrap_or_else(|_| Err(device("control accept thread panicked")));
        wake.and(joined)
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        if let Err(e) = self.stop() {
            eprintln!("control server stop: {e}")
        }
    }
}

impl Shared {
    fn finish(&self, result: Result<()>) -> Result<()> {
        // With unbounded --control budgets a transport failure must wake WFI
        // and parked vCPUs. EOF and quit also close the sole stdio session.
        if self.config.stop_on_disconnect
            && (result.is_err() || (self.listener.is_none() && !self.stopping()))
            && self.handler.stop_reason().is_none()
            && let Err(e) = self.handler.shutdown_force()
        {
            eprintln!("{} disconnect: {}", self.config.thread_prefix, e.message);
        }
        result
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    fn run(&self) -> Result<()> {
        // Publish stop before the scope joins its outstanding clients, including
        // on accept/spawn failure or panic. Each client owns its pipe/socket.
        struct StopClients<'a>(&'a AtomicBool);
        impl Drop for StopClients<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let listener = self
            .listener
            .as_ref()
            .ok_or_else(|| device("missing IPC listener"))?;
        thread::scope(|scope| {
            let _stop = StopClients(&self.stopping);
            let mut clients: Vec<thread::ScopedJoinHandle<'_, ()>> = Vec::with_capacity(LIMIT);
            while !self.stopping() {
                let incoming = listener.accept_timeout(POLL)?;
                let mut i = 0;
                while i < clients.len() {
                    if clients[i].is_finished() {
                        if clients.swap_remove(i).join().is_err() {
                            eprintln!("control client panicked")
                        }
                    } else {
                        i += 1
                    }
                }
                let Some(stream) = incoming else { continue };
                if self.stopping() || clients.len() >= LIMIT {
                    continue;
                }
                let client = Builder::new()
                    .name(format!("{}-client", self.config.thread_prefix))
                    .spawn_scoped(scope, move || self.client(stream))
                    .map_err(device)?;
                clients.push(client);
            }
            Ok(())
        })
    }

    fn client(&self, stream: IpcStream) {
        if let Err(e) = self.serve(stream)
            && !self.stopping()
            && !matches!(
                e.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            )
        {
            eprintln!("control client: {e}")
        }
    }

    fn serve(&self, mut stream: IpcStream) -> io::Result<()> {
        stream.set_read_timeout(Some(POLL))?;
        stream.set_write_timeout(Some(POLL))?;
        ControlSession::new(SessionMode::Ipc, fyrun_host::current_host_pid()).serve_duplex(
            &mut stream,
            self.handler.as_ref(),
            &self.stopping,
        )?;
        Ok(())
    }
}
