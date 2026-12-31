//! Windows SDK 10.0.22621, tlhelp32.h and psapi.h. In-process measurements
//! avoid adding a shell, watchdog, or sampler thread to the process under test.
use std::{
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
};

#[repr(C)]
#[derive(Default)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    id: u32,
    owner: u32,
    priority: i32,
    delta: i32,
    flags: u32,
}

#[repr(C)]
#[derive(Default)]
struct MemoryCountersEx {
    size: u32,
    faults: u32,
    working_set: [usize; 2],
    pool_quotas: [usize; 4],
    page_file: [usize; 2],
    private_usage: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> RawHandle;
    fn GetProcessHandleCount(process: RawHandle, count: *mut u32) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> RawHandle;
    fn Thread32First(snapshot: RawHandle, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snapshot: RawHandle, entry: *mut ThreadEntry) -> i32;
    fn K32GetProcessMemoryInfo(
        process: RawHandle,
        counters: *mut MemoryCountersEx,
        size: u32,
    ) -> i32;
    fn K32QueryWorkingSet(process: RawHandle, buffer: *mut usize, bytes: u32) -> i32;
}

fn threads() -> u32 {
    const TH32CS_SNAPTHREAD: u32 = 4;
    // SAFETY: Taking a read-only system thread snapshot has no pointer arguments.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    assert_ne!(raw as isize, -1, "{}", io::Error::last_os_error());
    // SAFETY: The returned non-invalid snapshot is exclusively owned here.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let size = size_of::<ThreadEntry>() as u32;
    let mut entry = ThreadEntry {
        size,
        ..Default::default()
    };
    let mut n = 0;
    // SAFETY: snapshot stays open and entry is writable for the specified size.
    unsafe {
        assert_ne!(Thread32First(snapshot.as_raw_handle(), &mut entry), 0);
        loop {
            assert!(entry.size >= 16);
            n += u32::from(entry.owner == std::process::id());
            entry.size = size;
            if Thread32Next(snapshot.as_raw_handle(), &mut entry) == 0 {
                let error = io::Error::last_os_error();
                assert_eq!(error.raw_os_error(), Some(18), "{error}"); // ERROR_NO_MORE_FILES
                break;
            }
        }
    }
    assert!(n > 0);
    n
}

#[derive(Debug)]
pub struct Sample {
    pub threads: u32,
    pub handles: u32,
    pub private_bytes: usize,
    pub private_working_set: usize,
}

pub fn sample() -> Sample {
    let threads = threads(); // closes its own snapshot before counting handles
    let mut handles = 0;
    let size = size_of::<MemoryCountersEx>() as u32;
    let mut mem = MemoryCountersEx {
        size,
        ..Default::default()
    };
    let mut pages = vec![0usize; 65537];
    let bytes = size_of_val(pages.as_slice()) as u32;
    // SAFETY: The process pseudo-handle is borrowed. Every output points to
    // exclusive initialized storage of the SDK type and exact byte length.
    unsafe {
        let p = GetCurrentProcess();
        assert_ne!(GetProcessHandleCount(p, &mut handles), 0);
        assert_ne!(K32GetProcessMemoryInfo(p, &mut mem, size), 0);
        assert_ne!(
            K32QueryWorkingSet(p, pages.as_mut_ptr(), bytes),
            0,
            "{}",
            io::Error::last_os_error()
        );
    }
    // PSAPI_WORKING_SET_BLOCK.Shared follows 5 protection and 3 share-count bits.
    let private = pages[1..][..pages[0]]
        .iter()
        .filter(|v| **v & 0x100 == 0)
        .count();
    Sample {
        threads,
        handles,
        private_bytes: mem.private_usage,
        private_working_set: private * 4096,
    }
}
