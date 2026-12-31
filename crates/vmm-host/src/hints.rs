//! Process memory-priority and power-throttling opt-out hints (`E001`, `P009`).

/// Structured outcome of applying VMM host process scheduling and memory-priority hints.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessHintReport {
    pub memory_priority_applied: bool,
    pub exec_throttling_disabled: bool,
    pub timer_throttling_disabled: bool,
    pub notes: Vec<String>,
}

/// Applies best-effort host process hints for low-latency guest execution and working-set retention.
///
/// On Windows x86-64:
/// - Sets `ProcessMemoryPriority = 5` (`MEMORY_PRIORITY_NORMAL`) to prevent working-set eviction
///   of guest RAM pages (`reims-vgpu/docs/qemu.md:1632`).
/// - Requests `ProcessPowerThrottling` opt-out for both `EXECUTION_SPEED` and
///   `IGNORE_TIMER_RESOLUTION` in a single call (since each call replaces `ControlMask`, per
///   `vendor/qemu/os-win32.c:76`), gracefully falling back to `EXECUTION_SPEED` alone on
///   Windows 10 `19045` where the combined mask returns Win32 error `87` (`P009`).
///
/// On Linux, returns a clean structured report without mutating host scheduling policy.
pub fn apply_vmm_process_hints() -> ProcessHintReport {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        apply_windows_hints()
    }
    #[cfg(target_os = "linux")]
    {
        ProcessHintReport {
            memory_priority_applied: false,
            exec_throttling_disabled: false,
            timer_throttling_disabled: false,
            notes: vec![
                "Linux host relies on kernel scheduler/VM defaults; Win32 process hints not applicable"
                    .into(),
            ],
        }
    }
    #[cfg(not(any(all(windows, target_arch = "x86_64"), target_os = "linux")))]
    {
        ProcessHintReport {
            notes: vec!["Unsupported host platform; no process hints applied".into()],
            ..ProcessHintReport::default()
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn apply_windows_hints() -> ProcessHintReport {
    use std::mem::size_of;

    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_NORMAL,
        PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
        ProcessMemoryPriority, ProcessPowerThrottling, SetProcessInformation,
    };

    let mut report = ProcessHintReport::default();
    // SAFETY: `GetCurrentProcess` returns the pseudo-handle for the current process with no preconditions.
    let proc = unsafe { GetCurrentProcess() };

    let mem_prio = MEMORY_PRIORITY_INFORMATION {
        MemoryPriority: MEMORY_PRIORITY_NORMAL,
    };
    // SAFETY: `mem_prio` is an initialized `MEMORY_PRIORITY_INFORMATION` matching `ProcessMemoryPriority`.
    let mem_ok = unsafe {
        SetProcessInformation(
            proc,
            ProcessMemoryPriority,
            (&raw const mem_prio).cast(),
            size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        )
    };
    if mem_ok != 0 {
        report.memory_priority_applied = true;
    } else {
        // SAFETY: `GetLastError` reads the calling thread's last Win32 error code.
        let err = unsafe { GetLastError() };
        report.notes.push(format!(
            "SetProcessInformation(ProcessMemoryPriority=5) failed with Win32 error {err}"
        ));
    }

    // Attempt both flags together first because `SetProcessInformation(ProcessPowerThrottling)`
    // replaces the process's entire `ControlMask`. Win10 19045 refuses `IGNORE_TIMER_RESOLUTION`
    // with `ERROR_INVALID_PARAMETER` (87), in which case we retry `EXECUTION_SPEED` alone (P009).
    let combined = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: `combined` is an initialized `PROCESS_POWER_THROTTLING_STATE` matching `ProcessPowerThrottling`.
    let combined_ok = unsafe {
        SetProcessInformation(
            proc,
            ProcessPowerThrottling,
            (&raw const combined).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if combined_ok != 0 {
        report.exec_throttling_disabled = true;
        report.timer_throttling_disabled = true;
        return report;
    }

    // SAFETY: `GetLastError` reads the error from the immediately preceding Win32 call.
    let pair_err = unsafe { GetLastError() };
    let exec_only = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // SAFETY: `exec_only` is an initialized `PROCESS_POWER_THROTTLING_STATE` matching `ProcessPowerThrottling`.
    let exec_ok = unsafe {
        SetProcessInformation(
            proc,
            ProcessPowerThrottling,
            (&raw const exec_only).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if exec_ok != 0 {
        report.exec_throttling_disabled = true;
        report.notes.push(format!(
            "timer-resolution throttling opt-out rejected (Win32 error {pair_err}, expected 87 on Win10 1904x per P009); execution-speed throttling disabled"
        ));
    } else {
        // SAFETY: `GetLastError` reads the error from the immediately preceding Win32 call.
        let exec_err = unsafe { GetLastError() };
        report.notes.push(format!(
            "power throttling opt-out failed (combined error {pair_err}, execution-speed error {exec_err})"
        ));
    }

    report
}
