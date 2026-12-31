use super::*;
use crate::win32::{millis, wide};
use std::fs::OpenOptions;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::time::Instant;
use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

mod teardown;

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn job() -> io::Result<OwnedHandle> {
    // SAFETY: Null attributes and name create a private, non-inheritable job.
    let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Sole ownership of the successful CreateJobObjectW result.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    set_limits(raw, None)?;
    Ok(job)
}

fn set_limits(raw: HANDLE, active_limit: Option<u32>) -> io::Result<()> {
    use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if let Some(limit) = active_limit {
        limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        limits.BasicLimitInformation.ActiveProcessLimit = limit;
    }
    // SAFETY: The class, initialized input structure, and byte count agree.
    check(unsafe {
        SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )
    })
}

fn command_line(spec: &ProcessSpec) -> io::Result<Vec<u16>> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    if spec
        .program
        .encode_wide()
        .any(|unit| matches!(unit, 0 | QUOTE))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid executable name",
        ));
    }
    // argv[0] has special parsing. For the remaining arguments, escape n
    // backslashes before a literal quote as 2n+1, before a closing quote as 2n.
    let mut line = vec![QUOTE];
    line.extend(spec.program.encode_wide());
    line.push(QUOTE);
    for arg in &spec.args {
        line.extend([b' ' as u16, QUOTE]);
        let mut pending = 0;
        for unit in arg.encode_wide() {
            if unit == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL in argument",
                ));
            }
            if unit == SLASH {
                pending += 1;
                continue;
            }
            let count = if unit == QUOTE {
                2 * pending + 1
            } else {
                pending
            };
            line.extend(std::iter::repeat_n(SLASH, count));
            pending = 0;
            line.push(unit);
        }
        line.extend(std::iter::repeat_n(SLASH, 2 * pending));
        line.push(QUOTE);
    }
    line.push(0);
    Ok(line)
}

fn inheritable(writer: Option<PipeWriter>) -> io::Result<OwnedHandle> {
    let source: OwnedHandle = match writer {
        Some(pipe) => pipe.into(),
        None => OpenOptions::new()
            .read(true)
            .write(true)
            .open("NUL")?
            .into(),
    };
    let mut duplicate = ptr::null_mut();
    // SAFETY: Duplicate a live local handle into the same process, only marking
    // the temporary copy as inheritable. The pseudo process handle is borrowed.
    check(unsafe {
        let this = GetCurrentProcess();
        DuplicateHandle(
            this,
            source.as_raw_handle(),
            this,
            &mut duplicate,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    })?;
    // SAFETY: Success created a distinct owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate) })
}

struct Attributes(Vec<usize>);

impl Attributes {
    fn new() -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: The documented null-buffer query writes the required size.
        if unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size) } == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
                return Err(err);
            }
        }
        let mut data = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: The pointer-aligned buffer covers size bytes and will never be resized.
        check(unsafe {
            InitializeProcThreadAttributeList(data.as_mut_ptr().cast(), 1, 0, &mut size)
        })?;
        Ok(Self(data))
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: The initialized list and referenced handle array are still live.
        unsafe { DeleteProcThreadAttributeList(self.0.as_mut_ptr().cast()) };
    }
}

fn suspended(
    spec: &ProcessSpec,
    out: Option<PipeWriter>,
    err: Option<PipeWriter>,
) -> io::Result<PROCESS_INFORMATION> {
    let mut line = command_line(spec)?;
    let cwd = spec.cwd.as_ref().map(|p| wide(p.as_os_str())).transpose()?;
    let handles = [inheritable(None)?, inheritable(out)?, inheritable(err)?];
    let list: [HANDLE; 3] = handles.each_ref().map(AsRawHandle::as_raw_handle);
    let mut attributes = Attributes::new()?;
    let attributes_ptr = attributes.0.as_mut_ptr().cast();
    // SAFETY: list and its handle owners outlive the list attribute and CreateProcessW.
    check(unsafe {
        UpdateProcThreadAttribute(
            attributes_ptr,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            list.as_ptr().cast(),
            size_of_val(&list),
            ptr::null_mut(),
            ptr::null(),
        )
    })?;
    let startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: size_of::<STARTUPINFOEXW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: list[0],
            hStdOutput: list[1],
            hStdError: list[2],
            ..Default::default()
        },
        lpAttributeList: attributes_ptr,
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: The command line is mutable and terminated, cwd is terminated or null.
    // Extended startup info includes only the three inherited stdio handles.
    check(unsafe {
        CreateProcessW(
            ptr::null(),
            line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            CREATE_SUSPENDED | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
            ptr::null(),
            cwd.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            &startup.StartupInfo,
            &mut info,
        )
    })?;
    Ok(info)
}

pub(super) struct Tree {
    job: OwnedHandle,
    process: OwnedHandle,
    pid: u32,
    terminated: bool,
    #[cfg(test)]
    after_snapshot: Option<Box<dyn FnOnce() -> io::Result<()> + Send + Sync>>,
}

impl Tree {
    pub(super) fn spawn(
        spec: &ProcessSpec,
        out: Option<PipeWriter>,
        err: Option<PipeWriter>,
    ) -> io::Result<Self> {
        let job = job()?;
        let info = suspended(spec, out, err)?;
        // SAFETY: Successful CreateProcessW gives exactly one process and thread handle.
        let (process, thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(info.hProcess),
                OwnedHandle::from_raw_handle(info.hThread),
            )
        };
        // SAFETY: All three handles are live and the child cannot run before assignment.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), info.hProcess) } == 0
            // SAFETY: Short circuit ensures assignment succeeded before resuming the primary thread.
            || unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX
        {
            let cause = io::Error::last_os_error();
            // SAFETY: The child is still suspended. Explicit termination also covers failed assignment.
            if unsafe { TerminateProcess(info.hProcess, 1) } == 0 {
                return Err(io::Error::other(format!(
                    "{cause}, rollback: {}",
                    io::Error::last_os_error()
                )));
            }
            // SAFETY: process owns the root handle until this rollback completes.
            if unsafe { WaitForSingleObject(info.hProcess, INFINITE) } != WAIT_OBJECT_0 {
                return Err(io::Error::other(format!(
                    "{cause}, rollback wait: {}",
                    io::Error::last_os_error()
                )));
            }
            return Err(cause);
        }
        Ok(Self {
            job,
            process,
            pid: info.dwProcessId,
            terminated: false,
            #[cfg(test)]
            after_snapshot: None,
        })
    }

    pub(super) fn duplicate_handle_into(
        &self,
        source: std::os::windows::io::BorrowedHandle<'_>,
        access: u32,
    ) -> io::Result<u64> {
        let mut target = ptr::null_mut();
        // SAFETY: Both borrowed handles stay live. The destination owns the new handle.
        check(unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                source.as_raw_handle(),
                self.process.as_raw_handle(),
                &mut target,
                access,
                0,
                0,
            )
        })?;
        Ok(target as u64)
    }

    pub(super) fn id(&self) -> u32 {
        self.pid
    }

    pub(super) fn wait_timeout(&mut self, timeout: Duration) -> io::Result<Option<i32>> {
        let start = Instant::now();
        let handle = self.process.as_raw_handle();
        loop {
            let ms = millis(timeout.saturating_sub(start.elapsed()));
            // SAFETY: The root handle remains live even after exit, including exit code 259.
            match unsafe { WaitForSingleObject(handle, ms) } {
                WAIT_TIMEOUT if start.elapsed() < timeout => continue,
                WAIT_TIMEOUT => return Ok(None),
                WAIT_OBJECT_0 => {
                    let mut code = 0;
                    // SAFETY: Signaled process, valid output storage.
                    check(unsafe { GetExitCodeProcess(handle, &mut code) })?;
                    return Ok(Some(code as i32));
                }
                _ => return Err(io::Error::last_os_error()),
            }
        }
    }

    pub(super) fn terminate(&mut self) -> io::Result<()> {
        if self.terminated {
            return Ok(());
        }
        teardown::terminate(self)
    }
}
