use super::{Result, ensure};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Sample {
    rss_bytes: u64,
    handles: u64,
}

impl Sample {
    pub(super) fn check_growth(&self, after: &Self) -> Result<()> {
        ensure(
            after.rss_bytes.saturating_sub(self.rss_bytes) <= 128 << 20,
            "RSS grew by over 128 MiB",
        )?;
        ensure(
            after.handles.saturating_sub(self.handles) <= 32,
            "handle count grew by over 32",
        )
    }
}

#[cfg(windows)]
pub(super) fn sample() -> Result<Sample> {
    use windows_sys::Win32::{
        Foundation::HANDLE,
        System::Threading::{GetCurrentProcess, GetProcessHandleCount},
    };
    // psapi.h PROCESS_MEMORY_COUNTERS (Win32_System_ProcessStatus is not enabled).
    #[derive(Default)]
    #[repr(C)]
    struct Counters {
        size: u32,
        faults: u32,
        peak: usize,
        working_set: usize,
        quotas: [usize; 4],
        pagefile: [usize; 2],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn K32GetProcessMemoryInfo(process: HANDLE, counters: *mut Counters, size: u32) -> i32;
    }
    let size = std::mem::size_of::<Counters>() as u32;
    let mut mem = Counters {
        size,
        ..Default::default()
    };
    let mut count = 0;
    // SAFETY: Current-process pseudo handle is borrowed. Both output buffers
    // are uniquely writable and the byte count matches the SDK structure.
    unsafe {
        let p = GetCurrentProcess();
        if GetProcessHandleCount(p, &mut count) == 0
            || K32GetProcessMemoryInfo(p, &mut mem, size) == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(Sample {
        rss_bytes: mem.working_set as u64,
        handles: count.into(),
    })
}

#[cfg(target_os = "linux")]
pub(super) fn sample() -> Result<Sample> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let kib = status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|s| s.trim().strip_suffix(" kB"))
        .ok_or("missing VmRSS")?
        .parse::<u64>()?;
    // Exclude the descriptor opened by read_dir itself.
    let mut handles = 0u64;
    for item in std::fs::read_dir("/proc/self/fd")? {
        item?;
        handles += 1;
    }
    Ok(Sample {
        rss_bytes: kib * 1024,
        handles: handles.checked_sub(1).ok_or("missing fd directory")?,
    })
}
