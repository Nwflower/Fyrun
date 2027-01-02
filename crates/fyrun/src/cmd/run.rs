//! Dispatch run requests without either machine importing the other.
use crate::shared::cli_args::AppError;
use std::process::ExitCode;

fn split_arch(args: &[String]) -> Result<(Option<&str>, Vec<String>), String> {
    let mut arch: Option<&str> = None;
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(val) = arg.strip_prefix("--arch=") {
            if arch.is_some() {
                return Err("duplicate run option: --arch".into());
            }
            if val.is_empty() {
                return Err("missing value for --arch".into());
            }
            arch = Some(val);
            i += 1;
            continue;
        }
        if arg == "--arch" {
            if arch.is_some() {
                return Err("duplicate run option: --arch".into());
            }
            let val = args
                .get(i + 1)
                .map(String::as_str)
                .filter(|v| !v.is_empty() && !v.starts_with("--") && *v != "-h")
                .ok_or("missing value for --arch")?;
            arch = Some(val);
            i += 2;
            continue;
        }
        out.push(args[i].clone());
        let is_flag = matches!(
            arg,
            "--xhci"
                | "--virtio-net"
                | "--virtio-sound"
                | "--microphone"
                | "--quiet-serial"
                | "--help"
                | "-h"
                | "--usb-uac"
                | "--usb-trackpad"
                | "--xnu-boot"
                | "--net-nat"
                | "--window"
                | "--native-fullscreen"
                | "--realtime"
        );
        if arg.starts_with("--") && !is_flag && !arg.contains('=') && i + 1 < args.len() {
            out.push(args[i + 1].clone());
            i += 2;
        } else {
            i += 1;
        }
    }
    Ok((arch, out))
}

pub fn run(args: &[String]) -> Result<ExitCode, AppError> {
    let (arch, rest) = split_arch(args).map_err(AppError::Cli)?;
    match arch {
        Some("arm64") => crate::arm64::args::run(&rest),
        Some("x86_64") | None => crate::x86::q35_args::run(&rest),
        Some(other) => Err(AppError::Cli(format!(
            "invalid --arch {other:?} (expected x86_64 or arm64)"
        ))),
    }
}
