//! UCB1 has a connecting gadget and an accepting host. Rendezvous on the hub
//! and dial only the fixed sibling address owned by that VM, never a client path.
use std::{
    io::{self, Read, Write},
    time::{Duration, Instant},
};
use vmm_contracts::VmmError;
use vmm_host::{IpcAddress, IpcListener, IpcStream, usb::VirtualUsbCableHost};

const WAIT: Duration = Duration::from_secs(5);
const IO: Duration = Duration::from_millis(250);
const TICK: Duration = Duration::from_millis(2);
const HOST: &[u8; 4] = b"RHU1";
const GADGET: &[u8; 4] = b"UCB1";

fn error(e: impl std::fmt::Display) -> VmmError {
    VmmError::Device(format!("USB cable: {e}"))
}

pub fn connect(hub: &IpcAddress, host: &IpcAddress) -> Result<VirtualUsbCableHost, VmmError> {
    let listener = IpcListener::bind(host)?;
    let mut registration = IpcStream::connect(hub, Duration::from_secs(2))?;
    registration.set_write_timeout(Some(IO)).map_err(error)?;
    registration.write_all(HOST).map_err(error)?;
    VirtualUsbCableHost::accept(&listener, WAIT).map_err(error)
}

pub struct Cable {
    listener: IpcListener,
    host: IpcAddress,
    registration: Option<(IpcStream, Instant)>,
    gadget: Option<IpcStream>,
    pair: Option<(IpcStream, IpcStream)>,
}

impl Cable {
    pub fn bind(addr: &IpcAddress, host: IpcAddress) -> Result<Self, VmmError> {
        Ok(Self {
            listener: IpcListener::bind(addr)?,
            host,
            registration: None,
            gadget: None,
            pair: None,
        })
    }

    pub fn shutdown(&self) -> Result<(), VmmError> {
        self.listener.shutdown()
    }

    pub fn poll(&mut self) -> Result<(), VmmError> {
        if let Some((host, gadget)) = &mut self.pair {
            match pump(host, gadget)
                .and_then(|open| if open { pump(gadget, host) } else { Ok(false) })
            {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(e) => eprintln!("USB cable disconnected: {e}"),
            }
            self.pair = None;
            return Ok(());
        }
        if self
            .registration
            .as_ref()
            .is_some_and(|(_, start)| start.elapsed() >= WAIT)
        {
            self.registration = None;
        }
        if let Some(mut incoming) = self.listener.accept_timeout(Duration::from_millis(20))? {
            incoming.set_read_timeout(Some(IO)).map_err(error)?;
            let mut magic = [0; 4];
            if let Err(e) = incoming.read_exact(&mut magic) {
                eprintln!("USB cable greeting: {e}");
                return Ok(());
            }
            match &magic {
                HOST => self.registration = Some((incoming, Instant::now())),
                GADGET => self.gadget = Some(incoming),
                _ => eprintln!("USB cable: invalid greeting"),
            }
        }
        if self.registration.is_some()
            && let Some(gadget) = self.gadget.take()
        {
            self.registration = None;
            let mut host = match IpcStream::connect(&self.host, IO) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("USB cable host disconnected: {e}");
                    self.gadget = Some(gadget);
                    return Ok(());
                }
            };
            for stream in [&host, &gadget] {
                stream.set_read_timeout(Some(TICK)).map_err(error)?;
                stream.set_write_timeout(Some(IO)).map_err(error)?;
            }
            host.write_all(GADGET).map_err(error)?;
            self.pair = Some((host, gadget));
        }
        Ok(())
    }
}

fn pump(src: &mut IpcStream, dst: &mut IpcStream) -> io::Result<bool> {
    let mut buf = [0; 16384];
    match src.read(&mut buf) {
        Ok(0) => return Ok(false),
        Ok(n) => dst.write_all(&buf[..n])?,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) => {}
        Err(e) => return Err(e),
    }
    Ok(true)
}
