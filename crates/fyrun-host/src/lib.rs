//! OS-specific host primitives (Layer 2, `contracts-v1.1`): Section/`memfd`, W^X dual-mapped code
//! arenas, doorbells, process hints, dynamic libraries, local IPC and contained child processes.

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod adapters;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod audio;
pub mod console;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod dylib;
#[cfg(any(windows, target_os = "linux"))]
pub mod entropy;
pub mod event;
pub mod fs_ops;

/// Decode legacy labels written by Windows tools using the system ANSI code page.
/// Never substitute a replacement character for illegal input.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn decode_ansi(bytes: &[u8]) -> Option<String> {
    use windows_sys::Win32::Globalization::{CP_ACP, MB_ERR_INVALID_CHARS, MultiByteToWideChar};
    let len = i32::try_from(bytes.len()).ok()?;
    let mut wide = vec![0u16; bytes.len()];
    // SAFETY: Both slices are live for this call, with their exact lengths in bytes and words.
    let n = unsafe {
        MultiByteToWideChar(
            CP_ACP,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            len,
            wide.as_mut_ptr(),
            len,
        )
    };
    if n == 0 {
        return None;
    }
    String::from_utf16(&wide[..n as usize]).ok()
}
pub mod hints;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod ipc;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod net;
pub mod output;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod process;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod rdbp;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod retry;
pub mod shm;
mod shm_os;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod usb;
#[cfg(all(windows, target_arch = "x86_64"))]
mod win32;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod window;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod wireless;

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub use dylib::HostLibrary;
#[cfg(any(windows, target_os = "linux"))]
pub use entropy::fill_random;
pub use event::{HostEvent, WaitOutcome};
pub use hints::{ProcessHintReport, apply_vmm_process_hints};
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub use ipc::{IpcAddress, IpcListener, IpcStream};
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub use process::{ContainedProcess, ProcessSpec};
pub use shm::{DualMappedCodeRegion, HOST_PAGE_SIZE, SharedRegion, SharedView};

/// Identifies the active host OS backend selected at compile time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostPlatform {
    Windows,
    Linux,
    Other,
}

/// Returns the host platform compiled into this binary.
pub const fn current_platform() -> HostPlatform {
    if cfg!(windows) {
        HostPlatform::Windows
    } else if cfg!(target_os = "linux") {
        HostPlatform::Linux
    } else {
        HostPlatform::Other
    }
}

/// Parses and validates a JSON-encoded [`fyrun_types::RdbpHandshake`] line.
pub fn parse_rdbp_handshake(
    line: &str,
) -> Result<fyrun_types::RdbpHandshake, fyrun_types::VmmError> {
    let hs: fyrun_types::RdbpHandshake = serde_json::from_str(line).map_err(|e| {
        fyrun_types::VmmError::InvalidConfig(format!("invalid RDBP handshake JSON: {e}"))
    })?;
    hs.validate()?;
    Ok(hs)
}

/// Parses and validates a declarative JSON [`fyrun_types::TuningProfile`].
pub fn parse_tuning_profile(
    raw: &str,
) -> Result<fyrun_types::TuningProfile, fyrun_types::VmmError> {
    if raw.len() > fyrun_types::MAX_TUNING_PROFILE_BYTES {
        return Err(fyrun_types::VmmError::InvalidConfig(format!(
            "TuningProfile exceeds {} bytes",
            fyrun_types::MAX_TUNING_PROFILE_BYTES
        )));
    }
    let profile: fyrun_types::TuningProfile = serde_json::from_str(raw).map_err(|e| {
        fyrun_types::VmmError::InvalidConfig(format!("invalid TuningProfile JSON: {e}"))
    })?;
    profile.validate()?;
    Ok(profile)
}

/// Returns the current host OS process identifier using native platform APIs.
pub fn current_host_pid() -> u32 {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;
        // SAFETY: `GetCurrentProcessId` is a stateless Win32 query with no preconditions.
        unsafe { GetCurrentProcessId() }
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        std::process::id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_detection_and_pid_work() {
        let platform = current_platform();
        if cfg!(windows) {
            assert_eq!(platform, HostPlatform::Windows);
        } else if cfg!(target_os = "linux") {
            assert_eq!(platform, HostPlatform::Linux);
        }
        assert!(current_host_pid() > 0);
    }
}
