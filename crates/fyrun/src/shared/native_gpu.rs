//! Keep the driver pinned through machine teardown, then quiesce its workers.
use super::cli_args::EXIT_RUNTIME_ERR;
use fyrun_host::HostLibrary;
use fyrun_types::VmmError;
use std::{fs, path::Path, sync::Arc};

pub fn launch(
    path: Option<&Path>,
    flag: &str,
    execute: impl FnOnce(Option<Arc<HostLibrary>>, &mut Option<bool>) -> Result<u8, VmmError>,
) -> Result<u8, VmmError> {
    let mut quiesced = None;
    let Some(path) = path else {
        return execute(None, &mut quiesced);
    };
    let error = VmmError::Device;
    let absolute =
        fs::canonicalize(path).map_err(|e| error(format!("{flag} {}: {e}", path.display())))?;
    let lib = Arc::new(HostLibrary::open(absolute)?);
    type Quiesce = unsafe extern "C" fn(u64) -> bool;
    // SAFETY: Trusted reims_vgpu.h signature. lib remains loaded through the last call.
    let quiesce: Quiesce = unsafe { lib.symbol("rvg_quiesce_for_exit") }?;
    let result = execute(Some(lib.clone()), &mut quiesced);
    // Q35 close_for_exit already made the process-final ABI call. Only ARM
    // and failures before a complete device attachment need the fallback.
    // SAFETY: All machine and control owners have been dropped on this process's main thread.
    if !quiesced.unwrap_or_else(|| unsafe { quiesce(5000) }) {
        // SAFETY: The host C runtime exports _exit as a non-returning C function taking an int.
        unsafe extern "C" {
            fn _exit(status: i32) -> !;
        }
        if let Err(e) = result {
            eprintln!("FAIL fyrun: {e}");
        } else {
            eprintln!("FAIL fyrun: native GPU did not quiesce before exit");
        }
        // SAFETY: The ABI requires bypassing CRT exit handlers if the driver is still live.
        unsafe { _exit(i32::from(EXIT_RUNTIME_ERR)) }
    }
    result
}
