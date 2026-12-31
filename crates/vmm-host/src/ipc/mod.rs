//! Local byte streams. Framing, authentication and JSON-RPC belong to the caller.
use std::borrow::Borrow;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use vmm_contracts::VmmError;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as os;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IpcAddress {
    NamedPipe(String),
    UnixSocket(PathBuf),
}

impl IpcAddress {
    /// Converts a single local name to a pipe or a socket in the host temp directory.
    pub fn local(name: &str) -> Result<Self, VmmError> {
        if matches!(name, "" | "." | "..") || name.contains(['\0', '/', '\\']) {
            return Err(VmmError::InvalidConfig("expected a single IPC name".into()));
        }
        #[cfg(windows)]
        let address = Self::NamedPipe(format!(r"\\.\pipe\{name}"));
        #[cfg(target_os = "linux")]
        let address = Self::UnixSocket(std::env::temp_dir().join(name));
        Ok(address)
    }
}

fn failure(err: io::Error) -> VmmError {
    if err.kind() == io::ErrorKind::InvalidInput {
        VmmError::InvalidConfig(err.to_string())
    } else {
        VmmError::Device(format!("local IPC: {err}"))
    }
}

fn invalid(detail: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, detail)
}

fn retry(start: Instant, timeout: Duration) -> io::Result<()> {
    let remaining = timeout.saturating_sub(start.elapsed());
    if remaining.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out"));
    }
    std::thread::sleep(remaining.min(Duration::from_millis(5)));
    Ok(())
}

#[cfg(windows)]
mod stdio_windows;
#[cfg(windows)]
use stdio_windows as stdio;
#[cfg(target_os = "linux")]
mod stdio_linux;
pub use stdio::StdioTransport;
#[cfg(target_os = "linux")]
use stdio_linux as stdio;

pub struct IpcListener(os::Listener);

impl IpcListener {
    pub fn bind(address: impl Borrow<IpcAddress>) -> Result<Self, VmmError> {
        os::Listener::bind(address.borrow())
            .map(Self)
            .map_err(failure)
    }

    /// Waits for a client. A shut down listener returns None.
    pub fn accept(&self) -> Result<Option<IpcStream>, VmmError> {
        self.0
            .accept(None)
            .map(|s| s.map(IpcStream))
            .map_err(failure)
    }

    /// Returns None on timeout or shutdown. Use one accepting thread per listener.
    pub fn accept_timeout(&self, timeout: Duration) -> Result<Option<IpcStream>, VmmError> {
        self.0
            .accept(Some(timeout))
            .map(|s| s.map(IpcStream))
            .map_err(failure)
    }

    /// Permanently wakes the acceptor. Existing connected streams remain usable.
    pub fn shutdown(&self) -> Result<(), VmmError> {
        self.0.shutdown().map_err(failure)
    }
}

pub struct IpcStream(os::Stream);

#[cfg(target_os = "linux")]
mod rights;
#[cfg(target_os = "linux")]
pub(crate) use std::os::fd::OwnedFd as Resource;
#[cfg(windows)]
pub(crate) use std::os::windows::io::OwnedHandle as Resource;

impl IpcStream {
    /// Kernel-provided identity on an accepted connection.
    pub fn peer_pid(&self) -> io::Result<u32> {
        os::peer_pid(&self.0)
    }

    pub fn verify_peer(&self, child: &crate::ContainedProcess) -> io::Result<()> {
        if self.peer_pid()? != child.pid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unexpected IPC peer PID",
            ));
        }
        Ok(())
    }

    pub(crate) fn idle(&self) -> io::Result<bool> {
        os::idle(&self.0)
    }

    #[cfg(windows)]
    pub(crate) fn export(
        &mut self,
        child: &crate::ContainedProcess,
        source: std::os::windows::io::BorrowedHandle<'_>,
        access: u32,
    ) -> io::Result<()> {
        self.verify_peer(child)?;
        self.write_all(&child.duplicate_handle_into(source, access)?.to_le_bytes())
    }

    #[cfg(windows)]
    pub(crate) unsafe fn receive_resource(&mut self) -> io::Result<Resource> {
        use std::os::windows::io::FromRawHandle;
        let mut bytes = [0; 8];
        self.read_exact(&mut bytes)?;
        let raw = u64::from_le_bytes(bytes);
        if raw == 0 || raw == u64::MAX {
            return Err(invalid("invalid RDBP handle"));
        }
        // SAFETY: Caller trusts the sender to transfer a fresh local handle exactly once.
        Ok(unsafe { Resource::from_raw_handle(raw as _) })
    }

    pub fn connect(address: impl Borrow<IpcAddress>, timeout: Duration) -> Result<Self, VmmError> {
        os::connect(address.borrow(), timeout)
            .map(Self)
            .map_err(failure)
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(timeout)
    }
}

impl Read for IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for IpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
