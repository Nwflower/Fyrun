//! Shared ARM64 launch lifecycle helpers used by both the SMP/JIT and Monitor runners.
use super::args::{Arm64Args, Placement, install_blobs, install_xnu};
use super::io::SerialSink;
use super::run::err;
use super::snapshot::publish_with;
use fyrun_control::protocol::ControlEndpointSpec;
use fyrun_machine_arm64::platform::{
    Arm64Machine, Arm64MachineProfile, RAM_BASE,
    session::{LaunchOptions, PreparedSession},
};
use fyrun_types::{BlockBackend, Gpa, GuestMemory, VmmError};
use std::fs::File;
use std::io::Write;
use std::path::Path;
#[cfg(any(all(windows, target_arch = "x86_64", feature = "rootstock"), test))]
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

pub(super) fn compute_deadline(a: &Arm64Args<'_>) -> Result<Option<Instant>, VmmError> {
    a.timeout
        .map(|d| {
            Instant::now()
                .checked_add(d)
                .ok_or_else(|| err("--timeout-secs overflows host clock"))
        })
        .transpose()
}

pub(super) fn is_stdio_control(a: &Arm64Args<'_>) -> bool {
    matches!(a.control, Some(ControlEndpointSpec::Stdio))
}

pub(super) struct PreparedArm64 {
    pub(super) session: PreparedSession,
    pub(super) writable_disks: Vec<Arc<dyn BlockBackend>>,
    pub(super) zeros: Vec<(u64, usize)>,
}

pub(super) fn prepare_session(
    a: &mut Arm64Args<'_>,
    plan: Placement,
    library: Option<Arc<fyrun_host::HostLibrary>>,
    for_monitor: bool,
) -> Result<PreparedArm64, VmmError> {
    let initrd_range = plan.chosen.initrd_range;
    let mut writable_disks = Vec::new();
    let (mut backends, forwards) =
        super::devices::prepare_backends(a, plan.chosen, library, &mut writable_disks)?;
    if for_monitor {
        backends.vmapple_cfg_memory = a.config.profile == Arm64MachineProfile::Vmapple;
    }
    let launch = LaunchOptions {
        control: a.control.take(),
        forwards,
        window: a.boot.take_window(),
        native_display: a.boot.display,
        vsock: a.vsock_cid.map(|cid| (cid, a.vsock_socket.take())),
        console_port: a.devices.console.map(str::to_owned),
        disable_snapshots: for_monitor,
    };
    let mut zeros = Vec::new();
    let session = launch.prepare(plan.cfg, backends, |machine| {
        // VMApple has no FDT. Its placeholder address is outside guest RAM.
        if !machine.fdt().is_empty() {
            zeros.push((machine.fdt_pa(), machine.fdt().len()));
        }
        let mut kernel = plan.kernel;
        if a.xnu && !for_monitor {
            kernel = install_xnu(machine, a, &plan.image, plan.load_addr)?;
            // The sparse snapshot omits zero pages, including any cleared Mach-O segments.
            if a.load_state.is_some() {
                zeros = vec![(RAM_BASE, a.config.platform.ram_size as usize)];
            }
        } else if !plan.image.is_empty() {
            if machine.fdt().len() != plan.fdt_len {
                return Err(err("generated FDT length changed unexpectedly"));
            }
            machine
                .memory()
                .write_gpa(Gpa(plan.load_addr), &plan.image)?;
            zeros.push((plan.load_addr, plan.image.len()));
            if let Some((start, ref bytes)) = plan.initrd {
                machine.memory().write_gpa(Gpa(start), bytes)?;
                zeros.push((start, bytes.len()));
            }
        }
        install_blobs(machine, a, kernel, initrd_range, &mut zeros)
    })?;
    Ok(PreparedArm64 {
        session,
        writable_disks,
        zeros,
    })
}

pub(super) fn write_dtb_if_requested(
    a: &Arm64Args<'_>,
    machine: &Arm64Machine,
) -> Result<(), VmmError> {
    if let Some(p) = a.dtb_out {
        publish_with(p, "dtb", |out| out.write_all(machine.fdt()).map_err(err))?;
    }
    Ok(())
}

pub(super) fn create_serial_sink(
    a: &Arm64Args<'_>,
    stdio_control: bool,
    machine: &Arm64Machine,
    on_match: impl Fn() + Send + Sync + 'static,
) -> Result<Arc<SerialSink>, VmmError> {
    let log = a
        .serial_log
        .map(File::create_new)
        .transpose()
        .map_err(err)?;
    Ok(Arc::new(SerialSink::new(
        log,
        a.quiet_serial || stdio_control,
        a.expect,
        Arc::clone(machine.wake()),
        on_match,
    )?))
}

pub(super) fn capture_screenshot(machine: &Arm64Machine, path: &Path) -> Result<(), VmmError> {
    let frame = machine.gpu_display(0)?;
    if !frame.active {
        return Err(err("--screenshot-out: inactive scanout 0"));
    }
    let png = frame.encode_png()?;
    publish_with(path, "png", |out| out.write_all(&png).map_err(err))
}

/// Resolves a file path to a clean absolute path without Windows' verbatim `\\?\` prefix.
#[cfg(any(all(windows, target_arch = "x86_64", feature = "rootstock"), test))]
pub(super) fn display_real_path(path: &Path) -> PathBuf {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    if let Some(s) = canon.to_str()
        && let Some(stripped) = s.strip_prefix(r"\\?\")
    {
        return PathBuf::from(stripped);
    }
    canon
}

/// Returns the authoritative bundle monitor path declared by an enclosing runtime `manifest.json`
/// for `exe_path`, if any. Errors on unreadable, malformed, or path-escaping manifests.
#[cfg(any(all(windows, target_arch = "x86_64", feature = "rootstock"), test))]
pub(super) fn registered_manifest_monitor(exe_path: &Path) -> Result<Option<PathBuf>, String> {
    let real_exe = display_real_path(exe_path);
    let mut manifests = Vec::new();
    let mut push_manifest = |dir: &Path| {
        let candidate = dir.join("manifest.json");
        if candidate.is_file() {
            let real = display_real_path(&candidate);
            if !manifests.contains(&real) {
                manifests.push(real);
            }
        }
    };
    if let Some(dir) = real_exe.parent() {
        if let Some(parent) = dir.parent() {
            push_manifest(parent);
        }
        push_manifest(dir);
    }

    let candidates = super::select::candidate_monitor_paths(&real_exe);
    for manifest_path in manifests {
        let Some(root) = manifest_path.parent() else {
            continue;
        };
        let text = std::fs::read_to_string(&manifest_path)
            .map_err(|e| format!("{}: failed to read manifest: {e}", manifest_path.display()))?;
        let doc: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("{}: invalid manifest JSON: {e}", manifest_path.display()))?;
        if let Some(rel_bin) = doc
            .get("rootstock")
            .and_then(|r| r.get("binary"))
            .and_then(serde_json::Value::as_str)
        {
            let rel_path = Path::new(rel_bin);
            if rel_bin.is_empty()
                || rel_path.is_absolute()
                || rel_path
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                return Err(format!(
                    "{}: invalid rootstock.binary path {rel_bin:?}",
                    manifest_path.display()
                ));
            }
            return Ok(Some(root.join(rel_path)));
        }
        if let Some(sha_map) = doc.get("sha256").and_then(serde_json::Value::as_object) {
            for candidate in &candidates {
                let real_cand = display_real_path(candidate);
                let Ok(rel) = real_cand.strip_prefix(root) else {
                    continue;
                };
                let rel_posix: String = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                if sha_map.contains_key(&rel_posix) {
                    return Ok(Some(real_cand));
                }
            }
        }
    }
    Ok(None)
}

/// Verifies `image_bytes`'s SHA-256 digest against an enclosing runtime bundle `manifest.json`
/// without re-reading the file from disk. Returns `Ok(true)` when verified against a manifest
/// entry, `Ok(false)` when no enclosing manifest registers `monitor_path`.
#[cfg(any(all(windows, target_arch = "x86_64", feature = "rootstock"), test))]
pub(super) fn verify_manifest_digest_bytes(
    exe_path: Option<&Path>,
    monitor_path: &Path,
    image_bytes: &[u8],
) -> Result<bool, String> {
    let real_monitor = display_real_path(monitor_path);
    let mut manifests = Vec::new();
    let mut push_manifest = |dir: &Path| {
        let candidate = dir.join("manifest.json");
        if candidate.is_file() {
            let real = display_real_path(&candidate);
            if !manifests.contains(&real) {
                manifests.push(real);
            }
        }
    };
    if let Some(dir) = real_monitor.parent() {
        push_manifest(dir);
        if let Some(parent) = dir.parent() {
            push_manifest(parent);
        }
    }
    if let Some(exe) = exe_path.map(display_real_path)
        && let Some(dir) = exe.parent()
    {
        if let Some(parent) = dir.parent() {
            push_manifest(parent);
        }
        push_manifest(dir);
    }

    for manifest_path in manifests {
        let Some(root) = manifest_path.parent() else {
            continue;
        };
        let Ok(rel) = real_monitor.strip_prefix(root) else {
            continue;
        };
        let rel_posix: String = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let text = std::fs::read_to_string(&manifest_path)
            .map_err(|e| format!("{}: failed to read manifest: {e}", manifest_path.display()))?;
        let doc: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("{}: invalid manifest JSON: {e}", manifest_path.display()))?;
        let declared_bin = doc
            .get("rootstock")
            .and_then(|r| r.get("binary"))
            .and_then(serde_json::Value::as_str);
        let expected = doc
            .get("sha256")
            .and_then(|m| m.get(&rel_posix))
            .and_then(serde_json::Value::as_str);
        let expected = match expected {
            Some(hex) => hex,
            None if declared_bin == Some(rel_posix.as_str()) => {
                return Err(format!(
                    "{}: missing sha256 entry for {rel_posix}",
                    manifest_path.display()
                ));
            }
            None => continue,
        };
        if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "{}: invalid sha256 digest for {rel_posix}",
                manifest_path.display()
            ));
        }
        let actual = fyrun_host::rdbp::sha256_bytes_hex(image_bytes);
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "monitor image {} sha256 mismatch against {}: expected {expected}, actual {actual}",
                real_monitor.display(),
                manifest_path.display()
            ));
        }
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_bundle(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "fyrun-manifest-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::create_dir_all(dir.join("share")).unwrap();
        dir
    }

    #[test]
    fn verify_manifest_digest_bytes_checks_in_memory_slice_and_registered_path() {
        let dir = temp_bundle("check");
        let exe = dir.join("bin").join("fyrun.exe");
        let img = dir.join("share").join("rootstock.bin");
        let good = b"monitor-bytes-v8";
        fs::write(&exe, b"exe").unwrap();
        fs::write(&img, good).unwrap();

        // Without manifest.json, image is unregistered and passes.
        assert_eq!(registered_manifest_monitor(&exe).unwrap(), None);
        assert!(!verify_manifest_digest_bytes(Some(&exe), &img, good).unwrap());

        // Matching manifest.json digest registers the bundle path and verifies the in-memory bytes.
        let digest = fyrun_host::rdbp::sha256_bytes_hex(good);
        let manifest = dir.join("manifest.json");
        fs::write(
            &manifest,
            format!(
                r#"{{"sha256":{{"share/rootstock.bin":"{digest}"}},"rootstock":{{"binary":"share/rootstock.bin"}}}}"#
            ),
        )
        .unwrap();
        assert_eq!(
            registered_manifest_monitor(&exe).unwrap(),
            Some(display_real_path(&img))
        );
        assert!(verify_manifest_digest_bytes(Some(&exe), &img, good).unwrap());

        // Verifying tampered bytes fails even if disk still holds good bytes (proving in-memory check).
        let err = verify_manifest_digest_bytes(Some(&exe), &img, b"tampered-bytes").unwrap_err();
        assert!(err.contains("sha256 mismatch"), "{err}");

        // Corrupt manifest fails closed for both lookup and digest verification.
        fs::write(&manifest, b"{not json").unwrap();
        let err = registered_manifest_monitor(&exe).unwrap_err();
        assert!(err.contains("invalid manifest JSON"), "{err}");
        let err = verify_manifest_digest_bytes(Some(&exe), &img, good).unwrap_err();
        assert!(err.contains("invalid manifest JSON"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }
}
