//! Report host hypervisor capabilities without constructing a guest.
use crate::shared::cli_args::{AppError, EXIT_OK};
use std::process::ExitCode;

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
