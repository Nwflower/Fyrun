//! FyRun: WHP/KVM probe, pure-workspace Q35 `boot` and `run` CLI, and native image tools.

mod arm64;
mod cmd;
mod shared;
mod x86;

use std::env;
use std::process::ExitCode;

use shared::cli_args::{AppError, EXIT_OK, print_usage};

#[cfg(all(windows, target_arch = "x86_64"))]
fn run_probe() -> Result<ExitCode, AppError> {
    let report = vmm_hv_whp::probe().map_err(|e| match e {
        vmm_contracts::VmmError::HypervisorUnavailable(msg) => AppError::WhpUnavailable(msg),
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
fn run_probe() -> Result<ExitCode, AppError> {
    let report = vmm_hv_kvm::probe().map_err(|e| match e {
        vmm_contracts::VmmError::HypervisorUnavailable(msg) => AppError::WhpUnavailable(msg),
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

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result: Result<ExitCode, AppError> = match args.first().map(String::as_str) {
        None | Some("probe") => {
            #[cfg(any(
                all(windows, target_arch = "x86_64"),
                all(target_os = "linux", target_arch = "x86_64")
            ))]
            {
                run_probe()
            }
            #[cfg(not(any(
                all(windows, target_arch = "x86_64"),
                all(target_os = "linux", target_arch = "x86_64")
            )))]
            {
                Err(AppError::WhpUnavailable(
                    "requires Windows x64 or Linux x64".to_owned(),
                ))
            }
        }
        Some("boot") => {
            #[cfg(all(windows, target_arch = "x86_64"))]
            {
                match shared::cli_args::parse_boot_args(&args[1..]) {
                    Ok(Some(b)) => x86::boot_run::run_boot(b),
                    Ok(None) => Ok(ExitCode::from(EXIT_OK)),
                    Err(e) => Err(e),
                }
            }
            #[cfg(not(all(windows, target_arch = "x86_64")))]
            {
                Err(AppError::WhpUnavailable("requires Windows x64".to_owned()))
            }
        }
        Some("arm64") => arm64::args::run(&args[1..]),
        Some("run") => x86::q35_args::run(&args[1..]),
        Some("img") => cmd::img::run(&args[1..]),
        Some("hub") => cmd::hub::run(&args[1..]),
        Some("--version" | "-V" | "version") => {
            println!("fyrun {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::from(EXIT_OK))
        }
        Some("--help" | "-h" | "help") => {
            print_usage();
            Ok(ExitCode::from(EXIT_OK))
        }
        Some(other) => {
            print_usage();
            Err(AppError::Cli(format!("unknown command: {other}")))
        }
    };

    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("FAIL fyrun: {}", e.message());
            e.exit_code()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::shared::cli_args::{parse_cpus, parse_display, unescape_input};

    #[test]
    fn unescapes_scripted_serial_input() {
        assert_eq!(unescape_input("2\\r\\n").expect("crlf"), b"2\r\n");
        assert_eq!(
            unescape_input("\\x012\\e").expect("hex esc"),
            &[0x01, b'2', 0x1B]
        );
        assert!(unescape_input("\\x1").is_err());
    }

    #[test]
    fn validates_cpus_range() {
        assert_eq!(parse_cpus("1").expect("1"), 1);
        assert_eq!(parse_cpus("8").expect("8"), 8);
        assert!(parse_cpus("0").is_err());
        assert!(parse_cpus("9").is_err());
        assert!(parse_cpus("abc").is_err());
    }

    #[test]
    fn validates_display_resolution() {
        assert_eq!(parse_display("1280x720").expect("720p"), (1280, 720));
        assert_eq!(parse_display("1920X1080").expect("1080p"), (1920, 1080));
        assert!(parse_display("100x100").is_err());
        assert!(parse_display("1280").is_err());
    }
}
