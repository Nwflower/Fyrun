//! Preserve the last active frame through shutdown and publish screenshots atomically.
use super::{device_err, ensure_parent};
use fyrun_devices::virtio::{GpuDisplay, VirtioPci};
use fyrun_machine_x86::Machine;
use fyrun_types::VmmError;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn save_screenshot_atomic(path: &Path, png: &[u8]) -> Result<(), VmmError> {
    static NEXT_SHOT: AtomicU64 = AtomicU64::new(0);
    ensure_parent(path, "create screenshot dir")?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = NEXT_SHOT.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".fyrun-shot-{}-{ts}-{seq}.partial",
        std::process::id()
    ));
    let mut f =
        File::create(&tmp).map_err(|e| device_err(format!("temp {}: {e}", tmp.display())))?;
    let res = f
        .write_all(png)
        .and_then(|()| f.flush())
        .and_then(|()| f.sync_all());
    drop(f);
    let res = res.and_then(|()| fs::rename(&tmp, path));
    if let Err(e) = res {
        if let Err(cleanup) = fs::remove_file(&tmp) {
            eprintln!("[fyrun] screenshot cleanup: {cleanup}");
        }
        return Err(device_err(format!(
            "save screenshot {}: {e}",
            path.display()
        )));
    }
    Ok(())
}

pub(super) fn snapshot_active_frame(gpu: Option<&VirtioPci>, cache: &mut Option<GpuDisplay>) {
    let Some(gpu) = gpu else { return };
    if let Ok(d) = gpu.gpu_display(0)
        && d.active
        && d.frame_count > 0
        && d.width > 0
        && d.height > 0
        && cache
            .as_ref()
            .is_none_or(|c| c.frame_count != d.frame_count)
    {
        *cache = Some(d);
    }
}

pub(super) fn capture_display(
    machine: &Machine,
    cached: Option<GpuDisplay>,
    screenshot_out: Option<&Path>,
) -> u64 {
    let live = machine.gpu_display(0).ok();
    let frame = live
        .as_ref()
        .filter(|d| d.active && d.frame_count > 0)
        .cloned()
        .or(cached)
        .or(live);
    let Some(display) = frame else { return 0 };
    if let Some(out_path) = screenshot_out
        && display.active
    {
        match display.encode_png() {
            Ok(png) => match save_screenshot_atomic(out_path, &png) {
                Ok(()) => eprintln!(
                    "[fyrun] saved display screenshot: {} ({}x{}, frames={}, {} bytes)",
                    out_path.display(),
                    display.width,
                    display.height,
                    display.frame_count,
                    png.len()
                ),
                Err(e) => eprintln!("[fyrun] warning: screenshot {}: {e}", out_path.display()),
            },
            Err(e) => eprintln!("[fyrun] warning: encode screenshot PNG: {e}"),
        }
    }
    display.frame_count
}
