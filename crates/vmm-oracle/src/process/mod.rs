//! RAII process-tree runner with Windows Job Object (`KILL_ON_JOB_CLOSE`) and CPU time telemetry.
//!
//! Guarantees zero lingering child processes (QEMU, VMM, probes) on timeout, error, or panic.

#[cfg(any(target_os = "linux", test))]
mod linux;

use std::io;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use vmm_contracts::VmmError;

/// Measured process CPU times and wall duration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessCpuSample {
    pub kernel_ms: f64,
    pub user_ms: f64,
    pub total_cpu_ms: f64,
    pub wall_ms: f64,
}

impl ProcessCpuSample {
    /// Returns CPU milliseconds consumed per wall-clock second.
    pub fn cpu_ms_per_sec(self) -> f64 {
        if self.wall_ms <= 0.0 {
            return 0.0;
        }
        self.total_cpu_ms * 1000.0 / self.wall_ms
    }
}

/// Outcome of a bounded child execution.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunOutcome {
    pub pid: u32,
    pub exited_normally: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cpu: ProcessCpuSample,
    pub confirmed_dead_after_drop: bool,
}

impl RunOutcome {
    pub(crate) fn succeeded(&self) -> bool {
        self.exited_normally
            && !self.timed_out
            && self.exit_code == Some(0)
            && self.confirmed_dead_after_drop
    }
}

/// Child process bound to an OS process-tree guard that kills all descendants on drop.
pub struct ManagedChild {
    child: Child,
    pid: u32,
    started_at: Instant,
    terminated: bool,
    #[cfg(target_os = "linux")]
    final_cpu: Option<(f64, f64)>,
    #[cfg(all(windows, target_arch = "x86_64"))]
    job: WinJobHandle,
}

impl ManagedChild {
    /// Spawns `cmd` and immediately binds it to a kill-on-close process-tree guard.
    pub fn spawn(cmd: &mut Command) -> Result<Self, VmmError> {
        #[cfg(all(windows, target_arch = "x86_64"))]
        let job = WinJobHandle::create_kill_on_close()?;

        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
            // A running child could create descendants before job assignment.
            cmd.creation_flags(CREATE_SUSPENDED);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        #[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(unused_mut))]
        let mut child = cmd
            .spawn()
            .map_err(|e| VmmError::Device(format!("spawn oracle child failed: {e}")))?;
        let pid = child.id();

        #[cfg(all(windows, target_arch = "x86_64"))]
        if let Err(err) = job.assign_child(&child) {
            child.kill().and_then(|()| child.wait()).map_err(|e| {
                VmmError::Device(format!("{err}; cleanup suspended child {pid}: {e}"))
            })?;
            return Err(err);
        }

        Ok(Self {
            child,
            pid,
            started_at: Instant::now(),
            terminated: false,
            #[cfg(target_os = "linux")]
            final_cpu: None,
            #[cfg(all(windows, target_arch = "x86_64"))]
            job,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    /// Reads cumulative kernel + user CPU times for the live or exited child.
    pub fn sample_cpu(&self) -> Result<ProcessCpuSample, VmmError> {
        let wall_ms = self.started_at.elapsed().as_secs_f64() * 1000.0;
        #[cfg(all(windows, target_arch = "x86_64"))]
        let (kernel_ms, user_ms) = win_process_times(&self.child)?;
        #[cfg(target_os = "linux")]
        let (kernel_ms, user_ms) = match self.final_cpu {
            Some(sample) => sample,
            None => linux::process_times(self.pid)?.1,
        };
        #[cfg(not(any(all(windows, target_arch = "x86_64"), target_os = "linux")))]
        let (kernel_ms, user_ms) = (0., 0.);
        Ok(ProcessCpuSample {
            kernel_ms,
            user_ms,
            total_cpu_ms: kernel_ms + user_ms,
            wall_ms,
        })
    }

    /// Checks whether the child has already exited without blocking.
    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, VmmError> {
        #[cfg(target_os = "linux")]
        if self.final_cpu.is_none() {
            // waitpid removes /proc/<pid>. Cache final ticks only after exit.
            let (exited, times) = linux::process_times(self.pid)?;
            if !exited {
                return Ok(None);
            }
            // Signal the group while the unreaped leader still reserves its PID.
            self.kill_group()?;
            self.final_cpu = Some(times);
        }
        self.child
            .try_wait()
            .map_err(|e| VmmError::Device(format!("try_wait pid {} failed: {e}", self.pid)))
    }

    /// Waits up to `timeout` for the child to exit; terminates the entire process tree on timeout.
    pub fn wait_or_terminate(mut self, timeout: Duration) -> Result<RunOutcome, VmmError> {
        let start = Instant::now();
        let mut status: Option<ExitStatus> = None;
        while start.elapsed() < timeout {
            if let Some(st) = self.try_wait()? {
                status = Some(st);
                break;
            }
            std::thread::sleep(
                Duration::from_millis(10).min(timeout.saturating_sub(start.elapsed())),
            );
        }

        let timed_out = status.is_none();
        let cpu = self.sample_cpu()?;
        let pid = self.pid;
        self.kill_group()?;
        if timed_out {
            status = Some(
                self.child
                    .wait()
                    .map_err(|e| VmmError::Device(format!("wait after timeout pid {pid}: {e}")))?,
            );
        }
        let drain = Instant::now();
        while !self.group_empty()? {
            if drain.elapsed() >= Duration::from_secs(2) {
                return Err(VmmError::Device(format!(
                    "process tree {pid} survived termination"
                )));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(self);

        let confirmed_dead_after_drop = !is_pid_alive(pid);
        Ok(RunOutcome {
            pid,
            exited_normally: !timed_out && status.is_some(),
            exit_code: status.and_then(|s| s.code()),
            timed_out,
            cpu,
            confirmed_dead_after_drop,
        })
    }

    /// Forcefully terminates the child and all descendants in its Job Object / process tree.
    pub fn terminate_tree(&mut self) {
        if let Err(err) = self.kill_group() {
            eprintln!("terminate tree {}: {err}", self.pid);
            if let Err(err) = self.child.kill() {
                eprintln!("kill {}: {err}", self.pid);
            }
        }
    }

    fn group_empty(&self) -> Result<bool, VmmError> {
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            self.job.empty()
        }
        #[cfg(unix)]
        {
            // SAFETY: Signal zero checks membership without delivering a signal.
            let rc = unsafe { posix_ffi::kill(-(self.pid as i32), 0) };
            Ok(rc != 0 && io::Error::last_os_error().raw_os_error() == Some(posix_ffi::ESRCH))
        }
        #[cfg(not(any(all(windows, target_arch = "x86_64"), unix)))]
        Err(VmmError::Unsupported("process-tree verification"))
    }

    fn kill_group(&mut self) -> Result<(), VmmError> {
        if self.terminated {
            return Ok(());
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        self.job.terminate(1)?;
        #[cfg(unix)]
        {
            // SAFETY: Negative pid targets our isolated process group.
            if unsafe { posix_ffi::kill(-(self.pid as i32), posix_ffi::SIGKILL) } != 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(posix_ffi::ESRCH) {
                    return Err(VmmError::Device(format!("kill group {}: {e}", self.pid)));
                }
            }
        }
        self.terminated = true;
        Ok(())
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.terminate_tree();
        if let Err(err) = self.child.wait() {
            eprintln!("reap {}: {err}", self.pid);
        }
    }
}

/// Checks whether an OS process with `pid` is still alive.
pub fn is_pid_alive(pid: u32) -> bool {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: OpenProcess returns null if the PID is gone or inaccessible; handle is closed.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return io::Error::last_os_error().raw_os_error()
                != Some(ERROR_INVALID_PARAMETER as i32);
        }
        let mut code: u32 = 0;
        // SAFETY: `handle` is valid and `code` is writable stack storage.
        let ok = unsafe { GetExitCodeProcess(handle, &mut code) };
        // SAFETY: `handle` was returned by OpenProcess and is closed once.
        unsafe { CloseHandle(handle) };
        ok == 0 || code == STILL_ACTIVE as u32
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` probes process existence without delivering a signal.
        let rc = unsafe { posix_ffi::kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() != Some(posix_ffi::ESRCH)
    }
    #[cfg(not(any(all(windows, target_arch = "x86_64"), unix)))]
    {
        let _ = pid;
        false
    }
}

#[cfg(unix)]
mod posix_ffi {
    pub const SIGKILL: i32 = 9;
    pub const ESRCH: i32 = 3;

    unsafe extern "C" {
        pub fn kill(pid: i32, sig: i32) -> i32;
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
struct WinJobHandle {
    raw: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl WinJobHandle {
    fn create_kill_on_close() -> Result<Self, VmmError> {
        use std::mem::size_of;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: Creating an unnamed Win32 Job Object with default security attributes.
        let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if raw.is_null() {
            return Err(VmmError::Device(format!(
                "CreateJobObjectW failed: {}",
                io::Error::last_os_error()
            )));
        }
        let handle = Self { raw };
        // SAFETY: `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` is a C FFI POD struct where all-zero is valid.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `handle.raw` is a valid job handle and `info` matches the requested class size.
        let ok = unsafe {
            SetInformationJobObject(
                handle.raw,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(VmmError::Device(format!(
                "SetInformationJobObject(KILL_ON_JOB_CLOSE) failed: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(handle)
    }

    fn assign_child(&self, child: &Child) -> Result<(), VmmError> {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::ChildExt;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        use windows_sys::Win32::System::Threading::ResumeThread;

        let proc_handle = child.as_raw_handle();
        // SAFETY: Both `self.raw` and `proc_handle` are valid Win32 kernel handles.
        let ok = unsafe { AssignProcessToJobObject(self.raw, proc_handle) };
        if ok == 0 {
            return Err(VmmError::Device(format!(
                "AssignProcessToJobObject failed: {}",
                io::Error::last_os_error()
            )));
        }
        // SAFETY: Child owns the suspended primary thread and now belongs to this job.
        if unsafe { ResumeThread(child.main_thread_handle().as_raw_handle()) } == u32::MAX {
            return Err(VmmError::Device(format!(
                "ResumeThread: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    fn empty(&self) -> Result<bool, VmmError> {
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject,
        };
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: The job is live and info is writable storage for the requested class.
        let ok = unsafe {
            QueryInformationJobObject(
                self.raw,
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                std::mem::size_of_val(&info) as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(VmmError::Device(format!(
                "query job: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(info.ActiveProcesses == 0)
    }

    fn terminate(&self, exit_code: u32) -> Result<(), VmmError> {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: `self.raw` is a live Job Object handle owned by `self`.
        if unsafe { TerminateJobObject(self.raw, exit_code) } == 0 {
            return Err(VmmError::Device(format!(
                "TerminateJobObject: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(())
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
impl Drop for WinJobHandle {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.raw.is_null() {
            // SAFETY: `self.raw` is uniquely owned and closed once on drop.
            unsafe {
                CloseHandle(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn win_process_times(child: &Child) -> Result<(f64, f64), VmmError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;

    let mut created = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exited = created;
    let mut kernel = created;
    let mut user = created;
    // SAFETY: `child.as_raw_handle()` is a valid process handle and all FILETIME pointers are valid.
    let ok = unsafe {
        GetProcessTimes(
            child.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    if ok == 0 {
        return Err(VmmError::Device(format!(
            "GetProcessTimes failed: {}",
            io::Error::last_os_error()
        )));
    }
    let to_ms = |ft: FILETIME| -> f64 {
        let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
        (ticks as f64) / 10_000.0
    };
    Ok((to_ms(kernel), to_ms(user)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_child_kills_on_timeout_with_zero_zombies() {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.args(["/C", "ping -n 10 127.0.0.1 >nul"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = Command::new("sleep");
            c.arg("10");
            c
        };

        let child = ManagedChild::spawn(&mut cmd).expect("spawn child");
        let outcome = child
            .wait_or_terminate(Duration::from_millis(120))
            .expect("wait_or_terminate");
        assert!(outcome.timed_out);
        assert!(
            outcome.confirmed_dead_after_drop,
            "child pid {} must not linger after Job Object drop",
            outcome.pid
        );
    }
}
