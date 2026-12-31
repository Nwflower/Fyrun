//! Each job has a dedicated single-threaded subreaper. Its only direct children
//! are the requested executable and adopted members of that tree.
use super::*;
use std::io::Read;
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Instant;

mod subreaper;

pub(super) struct Tree {
    supervisor: Child,
    control: UnixStream,
    pid: u32,
    status: Option<i32>,
}

fn receive(socket: &mut UnixStream) -> io::Result<i32> {
    let mut bytes = [0; 4];
    socket.read_exact(&mut bytes)?;
    Ok(i32::from_ne_bytes(bytes))
}

impl Tree {
    pub(super) fn spawn(
        spec: &ProcessSpec,
        out: Option<PipeWriter>,
        err: Option<PipeWriter>,
    ) -> io::Result<Self> {
        let (mut control, remote) = UnixStream::pair()?;
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .stdin(Stdio::null())
            .stdout(out.map_or_else(Stdio::null, Stdio::from))
            .stderr(err.map_or_else(Stdio::null, Stdio::from));
        if let Some(path) = &spec.cwd {
            command.current_dir(path);
        }
        let fd = remote.as_raw_fd();
        // SAFETY: The borrowed socket outlives spawn. Only the job returns to
        // exec. The supervisor uses fixed storage and async-safe syscalls only.
        unsafe {
            command.pre_exec(move || subreaper::start(fd));
        }
        let mut supervisor = command.spawn()?;
        drop(remote);
        let pid = match receive(&mut control) {
            Ok(pid) if pid > 0 => pid as u32,
            result => {
                drop(control);
                supervisor.wait()?;
                return Err(result
                    .err()
                    .unwrap_or_else(|| io::Error::other("invalid job pid")));
            }
        };
        Ok(Self {
            supervisor,
            control,
            pid,
            status: None,
        })
    }

    pub(super) fn id(&self) -> u32 {
        self.pid
    }

    fn finish(&mut self, exit: ExitStatus) -> io::Result<i32> {
        if !exit.success() {
            return Err(io::Error::other(format!("Linux job supervisor: {exit}")));
        }
        let root = ExitStatus::from_raw(receive(&mut self.control)?);
        let code = root
            .code()
            .or_else(|| root.signal().map(|s| -s))
            .ok_or_else(|| io::Error::other("invalid job status"))?;
        self.status = Some(code);
        Ok(code)
    }

    pub(super) fn wait_timeout(&mut self, timeout: Duration) -> io::Result<Option<i32>> {
        if self.status.is_some() {
            return Ok(self.status);
        }
        let start = Instant::now();
        loop {
            if let Some(exit) = self.supervisor.try_wait()? {
                return self.finish(exit).map(Some);
            }
            let left = timeout.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Ok(None);
            }
            std::thread::sleep(left.min(Duration::from_millis(3)));
        }
    }

    pub(super) fn terminate(&mut self) -> io::Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        // EOF is also delivered on unexpected owner exit. Never signal a PID
        // from the host, where another tree could have reused it.
        let signal = self.control.shutdown(Shutdown::Write);
        let exit = self.supervisor.wait()?;
        self.finish(exit)?;
        match signal {
            Err(e) if e.kind() != io::ErrorKind::NotConnected => Err(e),
            _ => Ok(()),
        }
    }
}
