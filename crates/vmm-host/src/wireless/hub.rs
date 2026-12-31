use super::{
    Address, Result, configure, error,
    protocol::{Reply, Request, read, send},
    switch::Switch,
};
use crate::{IpcAddress, IpcListener, IpcStream};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    switch: Mutex<Switch>,
}
impl Shared {
    fn session(&self, stream: &mut IpcStream, id: Address) -> io::Result<()> {
        send(stream, &Reply::default())?;
        while !self.stop.load(Ordering::Acquire) {
            if stream.idle()? {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            match read(stream)? {
                Request::Bye => break,
                Request::Poll(tx) if tx.as_ref().is_none_or(|t| t.valid()) => {
                    let reply = self
                        .switch
                        .lock()
                        .map_err(|_| io::Error::other("RF switch poisoned"))?
                        .poll(id, tx);
                    send(stream, &reply)?;
                }
                _ => return Err(io::Error::other("invalid RF transmission")),
            }
        }
        Ok(())
    }
    fn serve(&self, mut stream: IpcStream) -> Result<()> {
        configure(&stream)?;
        let Request::HelloV1(id) = read(&mut stream).map_err(error)? else {
            return Err(error("expected RF hello"));
        };
        if !super::lock(&self.switch)?.register(id) {
            return Err(error("duplicate RF address"));
        }
        let result = self.session(&mut stream, id);
        super::lock(&self.switch)?.unregister(id);
        match result {
            Ok(()) if !self.stop.load(Ordering::Acquire) => {
                send(&mut stream, &Reply::default()).map_err(error)
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                Ok(())
            }
            other => other.map_err(error),
        }
    }
}

pub struct WirelessBusHub {
    listener: Option<Arc<IpcListener>>,
    state: Arc<Shared>,
    worker: Option<JoinHandle<Result<()>>>,
}
impl WirelessBusHub {
    pub fn bind(address: &IpcAddress) -> Result<Self> {
        let listener = Arc::new(IpcListener::bind(address)?);
        let state = Arc::new(Shared::default());
        let (accept, shared) = (listener.clone(), state.clone());
        let worker = thread::Builder::new()
            .name("rf-switch".into())
            .spawn(move || {
                let mut sessions: Vec<JoinHandle<()>> = vec![];
                let result = (|| {
                    while !shared.stop.load(Ordering::Acquire) {
                        let Some(stream) = accept.accept_timeout(Duration::from_millis(250))?
                        else {
                            continue;
                        };
                        let mut i = 0;
                        while i < sessions.len() {
                            if sessions[i].is_finished() {
                                sessions
                                    .swap_remove(i)
                                    .join()
                                    .map_err(|_| error("RF session panicked"))?;
                            } else {
                                i += 1;
                            }
                        }
                        if sessions.len() >= 32 {
                            continue;
                        }
                        let session = shared.clone();
                        sessions.push(
                            thread::Builder::new()
                                .name("rf-port".into())
                                .spawn(move || {
                                    if let Err(e) = session.serve(stream) {
                                        eprintln!("RF port closed: {e}");
                                    }
                                })
                                .map_err(error)?,
                        );
                    }
                    Ok(())
                })();
                shared.stop.store(true, Ordering::Release);
                let mut outcome = result;
                for h in sessions {
                    if h.join().is_err() {
                        outcome = Err(error("RF session panicked"));
                    }
                }
                outcome
            })
            .map_err(error)?;
        Ok(Self {
            listener: Some(listener),
            state,
            worker: Some(worker),
        })
    }
    pub fn shutdown(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            self.state.stop.store(true, Ordering::Release);
            let stop = self
                .listener
                .take()
                .map_or(Ok(()), |listener| listener.shutdown());
            let joined = worker.join().map_err(|_| error("RF acceptor panicked"))?;
            stop.and(joined)?;
        }
        Ok(())
    }
}
impl Drop for WirelessBusHub {
    fn drop(&mut self) {
        if let Err(e) = self.shutdown() {
            eprintln!("RF hub shutdown: {e}");
        }
    }
}
