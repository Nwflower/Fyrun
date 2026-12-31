//! Deterministic machine, worker-failure and image interoperability probes.
mod arm_state;
mod lifecycle_soak;
mod plugin_fault;
mod q35_vsock;
mod qcow2_interop;
mod telemetry;

use std::{fs, path::PathBuf, time::Instant};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const CYCLES: usize = 100;

fn ensure(ok: bool, message: &str) -> Result<()> {
    if !ok {
        return Err(message.to_string().into());
    }
    Ok(())
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap_or(std::path::Path::new("."))
        .join(".debug/oracle/phase7")
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!("remove {}: {e}", self.0.display());
        }
    }
}

/// Integration-test entry point. The worker token is passed as a libtest skip filter.
pub fn run() -> Result<()> {
    if let Some(token) = std::env::args().find(|a| a.starts_with(plugin_fault::PREFIX)) {
        return plugin_fault::worker_entry(token);
    }
    let report = root().join("soak.json");
    let status = |state: &str| {
        serde_json::json!({
            "schema_version": 1, "status": state, "pid": std::process::id(),
        })
    };
    crate::write_json_report(&report, &status("running"))?;
    if let Err(error) = measure(&report) {
        let mut failure = status("failed");
        failure["error"] = error.to_string().into();
        crate::write_json_report(&report, &failure)?;
        return Err(error);
    }
    Ok(())
}

fn measure(path: &std::path::Path) -> Result<()> {
    let start = Instant::now();
    let dir = root().join(format!("run-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let scratch = Scratch(dir);
    let qcow2 = qcow2_interop::run(&scratch.0)?;
    let before = telemetry::sample()?;
    let (plugin, lifecycle) = std::thread::scope(|scope| -> Result<_> {
        let workers = scope.spawn(|| plugin_fault::run(&scratch.0));
        let lifecycle = lifecycle_soak::run(&scratch.0)?;
        Ok((
            workers.join().map_err(|_| "worker harness panicked")??,
            lifecycle,
        ))
    })?;
    let after = telemetry::sample()?;
    drop(scratch);
    before.check_growth(&after)?;
    let report = serde_json::json!({
        "schema_version": 1, "host": std::env::consts::OS, "pid": std::process::id(),
        "status": "completed",
        "qcow2": qcow2, "lifecycle": lifecycle, "plugin": plugin,
        "before": before, "after": after,
        "elapsed_ms": start.elapsed().as_millis(),
    });
    crate::write_json_report(path, &report)?;
    println!("{report}");
    Ok(())
}
