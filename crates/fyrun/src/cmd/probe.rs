//! Report host hypervisor and peripheral capabilities without constructing a guest.
use crate::shared::cli_args::{AppError, EXIT_OK};
use std::process::ExitCode;

pub(crate) fn run_args(args: &[String]) -> Result<ExitCode, AppError> {
    match args.first().map(String::as_str) {
        None => run(),
        Some("usb") => run_usb(),
        Some("suspend") => run_suspend(&args[1..]),
        Some(other) => Err(AppError::Cli(format!(
            "unknown probe subcommand: {other} (expected none, usb, or suspend)"
        ))),
    }
}

fn run_suspend(args: &[String]) -> Result<ExitCode, AppError> {
    let mut gpu_dylib: Option<&str> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--gpu-dylib" => {
                let value = iter
                    .next()
                    .ok_or_else(|| AppError::Cli("--gpu-dylib requires a path".to_owned()))?;
                gpu_dylib = Some(value.as_str());
            }
            other => {
                return Err(AppError::Cli(format!(
                    "unknown probe suspend option: {other} (expected --gpu-dylib <path>)"
                )));
            }
        }
    }
    let path = gpu_dylib
        .ok_or_else(|| AppError::Cli("probe suspend requires --gpu-dylib <path>".to_owned()))?;
    let lib = std::sync::Arc::new(
        fyrun_host::HostLibrary::open(path).map_err(|e| AppError::Runtime(e.to_string()))?,
    );
    // SAFETY: Caller supplies a trusted reims_vgpu library matching the pinned ABI.
    let caps = unsafe { fyrun_machine_x86::probe_persistent_suspend(lib) }
        .map_err(|e| AppError::Runtime(e.to_string()))?;
    let info = fyrun_control::protocol::PersistentSuspendInfo {
        supported: caps.supported,
        reason: caps.reason,
    };
    let json = serde_json::to_string(&info).map_err(|e| AppError::Runtime(e.to_string()))?;
    println!("{json}");
    Ok(ExitCode::from(EXIT_OK))
}

#[cfg(windows)]
fn run_usb() -> Result<ExitCode, AppError> {
    let devices = fyrun_host::usb::winusb_enum::enumerate_usb_devices()
        .map_err(|e| AppError::Runtime(e.to_string()))?;
    let json = serde_json::to_string(&devices).map_err(|e| AppError::Runtime(e.to_string()))?;
    println!("{json}");
    Ok(ExitCode::from(EXIT_OK))
}

#[cfg(not(windows))]
fn run_usb() -> Result<ExitCode, AppError> {
    println!("[]");
    Ok(ExitCode::from(EXIT_OK))
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) fn run() -> Result<ExitCode, AppError> {
    let report = fyrun_hypervisor_whp::probe().map_err(|e| match e {
        fyrun_types::VmmError::HypervisorUnavailable(msg) => AppError::WhpUnavailable(msg),
        other => AppError::Runtime(other.to_string()),
    })?;
    let synth = match &report.synthetic_features {
        Ok((bytes, banks)) => format!("ok(bytes={bytes},banks={banks})"),
        Err(e) => format!("unavailable({e})"),
    };
    println!(
        "WHP probe ok: features={:#x} xsave={} apic_emulation={} synthetic={} basic={:?} xapic={:?}",
        report.features,
        report.xsave,
        report.caps.local_apic_emulation,
        synth,
        report.basic,
        report.xapic,
    );
    Ok(ExitCode::from(EXIT_OK))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn run() -> Result<ExitCode, AppError> {
    let report = fyrun_hypervisor_kvm::probe().map_err(|e| match e {
        fyrun_types::VmmError::HypervisorUnavailable(msg) => AppError::WhpUnavailable(msg),
        other => AppError::Runtime(other.to_string()),
    })?;
    println!(
        "KVM probe ok: split_irqchip={} x2apic={} dirty_tracking={} max_vcpus={} basic={:?} outputs={:?}",
        report.caps.split_irqchip,
        report.caps.x2apic_emulation,
        report.caps.dirty_page_tracking,
        report.caps.max_vcpus,
        report.basic,
        report.outputs,
    );
    Ok(ExitCode::from(EXIT_OK))
}

#[cfg(not(all(target_arch = "x86_64", any(windows, target_os = "linux"))))]
pub(crate) fn run() -> Result<ExitCode, AppError> {
    Err(AppError::WhpUnavailable(
        "requires Windows x64 or Linux x64".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_suspend_requires_gpu_dylib_flag() {
        assert!(matches!(
            run_suspend(&[]),
            Err(AppError::Cli(msg)) if msg.contains("--gpu-dylib")
        ));
        assert!(matches!(
            run_suspend(&["--gpu-dylib".into()]),
            Err(AppError::Cli(msg)) if msg.contains("--gpu-dylib")
        ));
        assert!(matches!(
            run_suspend(&["--unknown".into()]),
            Err(AppError::Cli(msg)) if msg.contains("unknown")
        ));
    }
}
