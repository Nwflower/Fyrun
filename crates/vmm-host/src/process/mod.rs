//! Process trees for test and oracle workers. Drop tears down the whole job/group.
use std::borrow::Borrow;
use std::ffi::{OsStr, OsString};
use std::io::{self, PipeReader, PipeWriter};
use std::path::{Path, PathBuf};
use std::time::Duration;
use vmm_contracts::VmmError;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as os;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

#[derive(Debug, Clone)]
pub struct ProcessSpec {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    capture: bool,
}

impl ProcessSpec {
    /// All standard streams default to the null device, without a shell.
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: program.as_ref().to_owned(),
            args: Vec::new(),
            cwd: None,
            capture: false,
        }
    }

    pub fn arg(mut self, argument: impl AsRef<OsStr>) -> Self {
        self.args.push(argument.as_ref().to_owned());
        self
    }

    pub fn args(mut self, arguments: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Self {
        self.args
            .extend(arguments.into_iter().map(|v| v.as_ref().to_owned()));
        self
    }

    pub fn current_dir(mut self, path: impl AsRef<Path>) -> Self {
        self.cwd = Some(path.as_ref().to_owned());
        self
    }

    /// Opt in to separate stdout and stderr pipes. Take and drain both concurrently
    /// while the process runs if output can exceed pipe capacity.
    pub fn capture_output(mut self, capture: bool) -> Self {
        self.capture = capture;
        self
    }
}

fn failure(error: io::Error) -> VmmError {
    VmmError::Device(format!("contained process: {error}"))
}

/// Owner of one test or oracle tree. On Linux a private subreaper adopts
/// descendants, including processes that change session or process group.
pub struct ContainedProcess {
    tree: os::Tree,
    stdout: Option<PipeReader>,
    stderr: Option<PipeReader>,
}

impl ContainedProcess {
    pub fn spawn(spec: impl Borrow<ProcessSpec>) -> Result<Self, VmmError> {
        let spec = spec.borrow();
        if spec.program.is_empty() {
            return Err(VmmError::InvalidConfig("empty executable name".into()));
        }
        let pipe = || -> io::Result<_> {
            if spec.capture {
                let (reader, writer) = io::pipe()?;
                Ok((Some(reader), Some(writer)))
            } else {
                Ok((None, None))
            }
        };
        let (stdout, out) = pipe().map_err(failure)?;
        let (stderr, err) = pipe().map_err(failure)?;
        let tree = os::Tree::spawn(spec, out, err).map_err(failure)?;
        Ok(Self {
            tree,
            stdout,
            stderr,
        })
    }

    pub fn pid(&self) -> u32 {
        self.tree.id()
    }

    /// Returns a non-inheritable handle value in this child's handle table.
    #[cfg(windows)]
    pub fn duplicate_handle_into(
        &self,
        source: std::os::windows::io::BorrowedHandle<'_>,
        access: u32,
    ) -> io::Result<u64> {
        self.tree.duplicate_handle_into(source, access)
    }

    pub fn id(&self) -> u32 {
        self.tree.id()
    }

    pub fn take_stdout(&mut self) -> Option<PipeReader> {
        self.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<PipeReader> {
        self.stderr.take()
    }

    pub fn try_wait(&mut self) -> Result<Option<i32>, VmmError> {
        self.wait_timeout(Duration::ZERO)
    }

    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<Option<i32>, VmmError> {
        self.tree.wait_timeout(timeout).map_err(failure)
    }

    pub fn terminate(&mut self) -> Result<(), VmmError> {
        self.tree.terminate().map_err(failure)
    }
}

impl Drop for ContainedProcess {
    fn drop(&mut self) {
        if let Err(error) = self.terminate() {
            eprintln!("cleanup of process {} failed: {error}", self.id());
        }
    }
}
