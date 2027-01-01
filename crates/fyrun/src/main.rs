//! FyRun: WHP/KVM probe, pure-workspace Q35 `boot` and `run` CLI, and native image tools.

mod arm64;
mod cmd;
mod shared;
mod x86;

use std::env;
use std::process::ExitCode;

use shared::cli_args::{AppError, EXIT_OK, print_usage};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result: Result<ExitCode, AppError> = match args.first().map(String::as_str) {
        None => cmd::probe::run(),
        Some("probe") => cmd::probe::run_args(&args[1..]),
        Some("boot") => match shared::cli_args::parse_boot_args(&args[1..]) {
            Ok(None) => Ok(ExitCode::from(EXIT_OK)),
            Err(e) => Err(e),
            #[cfg(all(windows, target_arch = "x86_64"))]
            Ok(Some(b)) => x86::boot_run::run_boot(b),
            #[cfg(not(all(windows, target_arch = "x86_64")))]
            Ok(Some(_)) => Err(AppError::WhpUnavailable("requires Windows x64".to_owned())),
        },
        Some("arm64") => arm64::args::run(&args[1..]),
        Some("run") => cmd::run::run(&args[1..]),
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
        assert_eq!(parse_display("5120x2880").expect("5k"), (5120, 2880));
        assert_eq!(parse_display("7680x4320").expect("8k"), (7680, 4320));
        assert!(parse_display("0x100").is_err());
        assert!(parse_display("65536x720").is_err());
        assert!(parse_display("1280").is_err());
    }
}
