//! Windows Job termination and process-handle completion are separate events.
use super::*;
use std::collections::{BTreeMap, btree_map::Entry};
use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, ERROR_MORE_DATA};
use windows_sys::Win32::System::JobObjects::{
    IsProcessInJob, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectBasicProcessIdList, QueryInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

fn process_ids(job: HANDLE) -> io::Result<impl Iterator<Item = u32>> {
    // On Windows x64 the two DWORD counts occupy one word before the PID array.
    let mut data = vec![0usize; 17];
    loop {
        let bytes = u32::try_from(size_of_val(data.as_slice()))
            .map_err(|_| io::Error::other("job PID list too large"))?;
        // SAFETY: The aligned buffer covers the header and the variable-length PID array.
        let result = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                data.as_mut_ptr().cast(),
                bytes,
                ptr::null_mut(),
            )
        };
        if result != 0 {
            let assigned = data[0] & u32::MAX as usize;
            let returned = data[0] >> 32;
            if returned == assigned {
                return Ok(data
                    .into_iter()
                    .skip(1)
                    .take(returned)
                    .map(|pid| pid as u32));
            }
            if assigned < data.len() {
                return Err(io::Error::other("incomplete job PID list"));
            }
        } else {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_MORE_DATA as i32) {
                return Err(err);
            }
        }
        data.resize(data.len() * 2, 0);
    }
}

fn member(job: HANDLE, pid: u32) -> io::Result<Option<OwnedHandle>> {
    // SAFETY: Request a non-inheritable query/wait handle for this PID.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if raw.is_null() {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(None); // Already exited between enumeration and open.
        }
        return Err(err);
    }
    // SAFETY: This fresh handle has a single owner, including on query failure.
    let owner = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut inside = 0;
    // SAFETY: Check the actual live process handle in case the PID was recycled.
    check(unsafe { IsProcessInJob(raw, job, &mut inside) })?;
    Ok((inside != 0).then_some(owner))
}

fn active(job: HANDLE) -> io::Result<u32> {
    let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    // SAFETY: Correctly sized, writable accounting record for this live job.
    check(unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicAccountingInformation,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
            ptr::null_mut(),
        )
    })?;
    Ok(info.ActiveProcesses)
}

fn wait(process: &OwnedHandle) -> io::Result<()> {
    // SAFETY: The owner keeps this process handle valid through the blocking wait.
    if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[derive(Default)]
struct Descendants {
    // Retain even signaled handles until the last scan so PIDs stay pinned.
    handles: BTreeMap<u32, OwnedHandle>,
    first_error: Option<io::Error>,
}

impl Descendants {
    fn scan(&mut self, job: HANDLE, root: u32) -> io::Result<()> {
        let mut failure = None;
        for pid in process_ids(job)? {
            if pid == root {
                continue;
            }
            if let Entry::Vacant(slot) = self.handles.entry(pid) {
                match member(job, pid) {
                    Ok(Some(handle)) => {
                        slot.insert(handle);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        // Other processes in the same snapshot must still be collected.
                        failure.get_or_insert(err);
                    }
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn collect(&mut self, job: HANDLE, root: u32) -> bool {
        if let Err(err) = self.scan(job, root) {
            self.first_error.get_or_insert(err);
            return false;
        }
        true
    }

    fn wait_all(&mut self) {
        for handle in self.handles.values() {
            if let Err(err) = wait(handle) {
                self.first_error.get_or_insert(err);
            }
        }
    }
}

pub(super) fn terminate(tree: &mut Tree) -> io::Result<()> {
    let job = tree.job.as_raw_handle();
    let mut children = Descendants::default();
    children.collect(job, tree.pid);
    #[cfg(test)]
    if let Some(hook) = tree.after_snapshot.take()
        && let Err(err) = hook()
    {
        children.first_error.get_or_insert(err);
    }

    // An in-job creator itself occupies at least one slot. Prevent further
    // child admissions and pin any arrivals before the kill can hide their PIDs.
    if let Err(err) = set_limits(job, Some(1)) {
        children.first_error.get_or_insert(err);
    }
    children.collect(job, tree.pid);
    // SAFETY: The job is owned by tree and has termination rights. If killing
    // fails, an infinite wait could block forever. Job close remains the fallback.
    if let Err(err) = check(unsafe { TerminateJobObject(job, 1) }) {
        return Err(match children.first_error {
            Some(first) => io::Error::other(format!("{first}, TerminateJobObject: {err}")),
            None => err,
        });
    }

    // Capture late members immediately, before waiting for the root can hide them.
    children.collect(job, tree.pid);
    if let Err(err) = wait(&tree.process) {
        children.first_error.get_or_insert(err);
    }
    children.wait_all();

    let mut failed_pass = false;
    loop {
        let known = children.handles.len();
        let complete = children.collect(job, tree.pid);
        let discovered = children.handles.len() != known;
        if discovered {
            children.wait_all();
        }
        let remaining = match active(job) {
            Ok(n) => Some(n),
            Err(err) => {
                children.first_error.get_or_insert(err);
                None
            }
        };
        if remaining == Some(0) && complete && !discovered {
            tree.terminated = true;
            break;
        }
        // Retry a failed query after draining every available handle. Persistent
        // query failure must return an error, never spin or report success.
        let stalled = !discovered && (remaining.is_none() || (remaining == Some(0) && !complete));
        if stalled && failed_pass {
            break;
        }
        failed_pass = stalled;
        std::thread::sleep(Duration::from_millis(1));
    }
    children.first_error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IpcAddress, IpcListener};
    use std::io::{Read, Write};
    use std::sync::mpsc;

    #[test]
    fn query_denied_still_kills_and_waits_for_root() {
        use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
        // WinNT.h job access flags. Omit JOB_OBJECT_QUERY on purpose.
        const JOB_OBJECT_SET_ATTRIBUTES: u32 = 2;
        const JOB_OBJECT_TERMINATE: u32 = 8;
        let mut child = ContainedProcess::spawn(ProcessSpec::new("python.exe").args([
            "-I",
            "-B",
            "-c",
            "import time; time.sleep(30) # reims_host_query_denied",
        ]))
        .unwrap();
        let mut restricted = ptr::null_mut();
        // SAFETY: Duplicate the owned job locally with a strict subset of its rights.
        check(unsafe {
            let this = GetCurrentProcess();
            DuplicateHandle(
                this,
                child.tree.job.as_raw_handle(),
                this,
                &mut restricted,
                JOB_OBJECT_SET_ATTRIBUTES | JOB_OBJECT_TERMINATE,
                0,
                0,
            )
        })
        .unwrap();
        // SAFETY: DuplicateHandle returned a fresh handle with a single owner.
        let restricted = unsafe { OwnedHandle::from_raw_handle(restricted) };
        let original = std::mem::replace(&mut child.tree.job, restricted);
        let result = child.tree.terminate();
        child.tree.job = original;
        assert_eq!(
            result.unwrap_err().raw_os_error(),
            Some(ERROR_ACCESS_DENIED as i32)
        );
        assert_eq!(child.try_wait().unwrap(), Some(1));
    }

    #[test]
    fn drop_waits_for_descendant_created_after_snapshot() {
        let address = IpcAddress::local(&format!("reims-late-{}", std::process::id())).unwrap();
        let listener = IpcListener::bind(&address).unwrap();
        let IpcAddress::NamedPipe(name) = address else {
            unreachable!()
        };
        let code = r#"import struct, subprocess, sys, time
with open(sys.argv[1], 'r+b', buffering=0) as pipe:
    if pipe.read(1) != b'G':
        sys.exit(1)
    child = subprocess.Popen([sys.executable, '-I', '-B', '-c', 'import time; time.sleep(30) # reims_host_late'])
    pipe.write(struct.pack('<I', child.pid))
    time.sleep(30) # reims_host_parent"#;
        let spec = ProcessSpec::new("python.exe").args(["-I", "-B", "-c", code, &name]);
        let mut process = ContainedProcess::spawn(spec).unwrap();
        let root = process.tree.process.try_clone().unwrap();
        let job = process.tree.job.try_clone().unwrap();
        let (tx, rx) = mpsc::channel();
        process.tree.after_snapshot = Some(Box::new(move || {
            let limit = Duration::from_secs(5);
            let mut stream = listener
                .accept_timeout(limit)
                .map_err(io::Error::other)?
                .ok_or(io::ErrorKind::TimedOut)?;
            stream.set_read_timeout(Some(limit))?;
            stream.set_write_timeout(Some(limit))?;
            stream.write_all(b"G")?;
            let mut response = [0; 4];
            stream.read_exact(&mut response)?;
            let pid = u32::from_le_bytes(response);
            let late = member(job.as_raw_handle(), pid)?
                .ok_or_else(|| io::Error::other("late descendant not in job"))?;
            // SAFETY: This independently owned handle must still be unsignaled before the kill.
            if unsafe { WaitForSingleObject(late.as_raw_handle(), 0) } != WAIT_TIMEOUT {
                return Err(io::Error::other("late descendant exited prematurely"));
            }
            tx.send(late).map_err(io::Error::other)
        }));
        drop(process);
        let late = rx.try_recv().unwrap();
        for handle in [late, root] {
            // SAFETY: Independent handles keep both identities pinned for an immediate poll.
            assert_eq!(
                unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) },
                WAIT_OBJECT_0
            );
        }
    }
}
