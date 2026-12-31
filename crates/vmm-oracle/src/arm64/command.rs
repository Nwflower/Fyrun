//! File-backed logs avoid undrained pipes and preserve child diagnostics.
use crate::process::{ManagedChild, RunOutcome, is_pid_alive};
use std::{
    fs::{self, File},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use vmm_contracts::VmmError;

pub(super) fn run_logged(
    cmd: &mut Command,
    log: &Path,
    timeout: Duration,
) -> Result<RunOutcome, VmmError> {
    let create = |path: &Path| {
        File::create(path).map_err(|e| VmmError::Storage(format!("create {}: {e}", path.display())))
    };
    cmd.stdin(Stdio::null())
        .stdout(create(log)?)
        .stderr(create(&log.with_extension("stderr"))?);
    let outcome = ManagedChild::spawn(cmd)?.wait_or_terminate(timeout)?;
    if !outcome.succeeded() || is_pid_alive(outcome.pid) {
        return Err(VmmError::Device(format!(
            "{log:?} child failure: {outcome:?}"
        )));
    }
    Ok(outcome)
}

pub(super) fn version(
    cmd: &mut Command,
    log: &Path,
    timeout: Duration,
) -> Result<(String, RunOutcome), VmmError> {
    let outcome = run_logged(cmd.arg("--version"), log, timeout)?;
    let text = fs::read_to_string(log)
        .map_err(|e| VmmError::Storage(format!("read {}: {e}", log.display())))?;
    if text.lines().next().is_none_or(|s| s.trim().is_empty()) {
        return Err(VmmError::Device(format!(
            "empty QEMU version: {}",
            log.display()
        )));
    }
    Ok((text, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_version_probe_rejects_failure_timeout_and_empty_stdout()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.debug/oracle")
            .join(format!("version-test-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let log = dir.join("version.txt");
        let probe = |script: &str, timeout| {
            version(
                Command::new("python").args(["-B", "-c", script]),
                &log,
                timeout,
            )
        };
        let normal = Duration::from_secs(10);
        let (text, child) = probe(
            "import sys; assert sys.argv[1:] == ['--version']; print('QEMU fixture')",
            normal,
        )?;
        assert_eq!(text.trim(), "QEMU fixture");
        assert!(child.succeeded() && !is_pid_alive(child.pid));
        let failure = probe("print('QEMU fixture'); raise SystemExit(7)", normal)
            .unwrap_err()
            .to_string();
        assert!(
            failure.contains("exit_code: Some(7)")
                && failure.contains("confirmed_dead_after_drop: true"),
            "{failure}"
        );
        assert!(
            probe("pass", normal)
                .unwrap_err()
                .to_string()
                .contains("empty QEMU version")
        );
        let timeout = probe("import time; time.sleep(30)", Duration::from_millis(150))
            .unwrap_err()
            .to_string();
        assert!(
            timeout.contains("timed_out: true")
                && timeout.contains("confirmed_dead_after_drop: true"),
            "{timeout}"
        );
        Ok(())
    }
}
