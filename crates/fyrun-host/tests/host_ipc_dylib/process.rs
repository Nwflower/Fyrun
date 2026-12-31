#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
use fyrun_host::{ContainedProcess, ProcessSpec};
use std::io::{BufRead, BufReader, Read};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(5);

fn python(code: &str) -> ProcessSpec {
    let binary = if cfg!(windows) {
        "python.exe"
    } else {
        "python3"
    };
    ProcessSpec::new(binary).args(["-I", "-B", "-c", code])
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: Request only wait access, no handle inheritance.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(ERROR_INVALID_PARAMETER as i32)
        );
        return false;
    }
    // SAFETY: A successful OpenProcess transfers one owned handle.
    let _owner = unsafe { OwnedHandle::from_raw_handle(handle) };
    // SAFETY: The process handle remains owned through this zero-time poll.
    let state = unsafe { WaitForSingleObject(handle, 0) };
    assert!(matches!(state, WAIT_TIMEOUT | WAIT_OBJECT_0));
    state == WAIT_TIMEOUT
}

#[cfg(target_os = "linux")]
fn alive(pid: u32) -> bool {
    // A zombie also leaves /proc/<pid>, so this requires actual reaping.
    std::fs::exists(format!("/proc/{pid}")).unwrap()
}

#[test]
fn normal_exit_status_is_stable() {
    for code in [0, 42] {
        let mut child =
            ContainedProcess::spawn(python(&format!("raise SystemExit({code})"))).unwrap();
        assert!(child.take_stdout().is_none());
        assert_eq!(child.wait_timeout(LIMIT).unwrap(), Some(code));
        assert_eq!(child.try_wait().unwrap(), Some(code));
        assert!(!alive(child.id()));
    }
}

#[test]
fn argument_quoting_cwd_and_capture() {
    let spec = python(
        r#"import os,sys
assert os.path.basename(os.getcwd()) == 'crates'
assert sys.stdin.read() == ''
print('|'.join(sys.argv[1:]), end='')
print('separate', end='', file=sys.stderr)"#,
    )
    .current_dir("..")
    .args([
        "",
        "two words",
        "with\ttab",
        "a\"b",
        "trailing \\\\",
        "a\\\\\"b",
        "x\\y",
    ])
    .capture_output(true);
    let mut child = ContainedProcess::spawn(&spec).unwrap();
    assert_eq!(child.wait_timeout(LIMIT).unwrap(), Some(0));
    let mut out = String::new();
    let mut err = String::new();
    child
        .take_stdout()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    child
        .take_stderr()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(out, "|two words|with\ttab|a\"b|trailing \\\\|a\\\\\"b|x\\y");
    assert_eq!(err, "separate");
}

#[test]
fn rejects_invalid_program_and_arguments() {
    assert!(ContainedProcess::spawn(ProcessSpec::new("reims-missing-549127.exe")).is_err());
    assert!(ContainedProcess::spawn(python("pass").arg("bad\0arg")).is_err());
}

#[test]
fn timeout_and_explicit_termination() {
    let mut child =
        ContainedProcess::spawn(python("import time; time.sleep(30) # reims_host_sleep")).unwrap();
    assert_eq!(child.try_wait().unwrap(), None);
    assert_eq!(child.wait_timeout(Duration::from_millis(25)).unwrap(), None);
    assert!(alive(child.id()));
    child.terminate().unwrap();
    assert!(!alive(child.id()));
    assert!(child.try_wait().unwrap().is_some());
    child.terminate().unwrap();
}

fn process_tree(sleep: bool) -> (ContainedProcess, u32) {
    let code = format!(
        r#"import subprocess,sys,time
p = subprocess.Popen([sys.executable,'-I','-B','-c','import time; time.sleep(30) # reims_host_grandchild'])
print(p.pid, flush=True)
time.sleep({}) # reims_host_parent"#,
        if sleep { 30 } else { 0 }
    );
    let mut child = ContainedProcess::spawn(python(&code).capture_output(true)).unwrap();
    let out = child.take_stdout().unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(out).read_line(&mut line).unwrap();
        send.send(line).unwrap();
    });
    let pid = recv.recv_timeout(LIMIT).unwrap().trim().parse().unwrap();
    reader.join().unwrap();
    (child, pid)
}

#[test]
fn drop_kills_live_parent_and_grandchild() {
    let (child, grandchild) = process_tree(true);
    let parent = child.id();
    assert!(alive(parent) && alive(grandchild));
    drop(child);
    assert!(!alive(parent), "parent {parent} survived");
    assert!(!alive(grandchild), "grandchild {grandchild} survived");
}

#[test]
fn cleanup_even_after_root_exits() {
    let (mut child, grandchild) = process_tree(false);
    assert_eq!(child.wait_timeout(LIMIT).unwrap(), Some(0));
    drop(child);
    assert!(!alive(grandchild), "grandchild {grandchild} survived");
}

#[test]
#[cfg(target_os = "linux")]
fn setsid_descendants_are_reaped_even_after_early_parent_exit() {
    let mut other = ContainedProcess::spawn(python("import time; time.sleep(30)")).unwrap();
    for exit in [false, true] {
        let spec=python(&format!(r#"import os,sys,time,subprocess
p=subprocess.Popen([sys.executable,'-I','-B','-c','import time; time.sleep(30)'],start_new_session=True)
assert os.getsid(p.pid)==p.pid
print(os.getpid(),p.pid,flush=True)
time.sleep({})
raise SystemExit(37)"#,if exit {0}else{30})).capture_output(true);
        let mut child = ContainedProcess::spawn(spec).unwrap();
        let pipe = child.take_stdout().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut line = String::new();
            BufReader::new(pipe).read_line(&mut line).unwrap();
            tx.send(line).unwrap();
        });
        let line = rx.recv_timeout(LIMIT).unwrap();
        reader.join().unwrap();
        let ids: Vec<u32> = line
            .split_whitespace()
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(ids[0], child.id());
        assert!(alive(ids[1]));
        if exit {
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(child.wait_timeout(LIMIT).unwrap(), Some(37));
        }
        drop(child);
        assert!(!alive(ids[1]));
        assert_eq!(other.try_wait().unwrap(), None);
    }
    other.terminate().unwrap();
}
