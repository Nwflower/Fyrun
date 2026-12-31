//! Bounded QEMU TCG subprocess execution and exact UART verification for ISA differentials.
use crate::process::RunOutcome;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use vmm_contracts::{PauthPolicy, VmmError};

fn io(err: std::io::Error) -> VmmError {
    VmmError::Storage(err.to_string())
}

fn child(cmd: &mut Command, log: &Path) -> Result<RunOutcome, VmmError> {
    super::command::run_logged(cmd, log, Duration::from_secs(60))
}

pub(super) fn qemu_path() -> Option<PathBuf> {
    for var in ["FYRUN_QEMU_AARCH64", "QEMU_AARCH64"] {
        if let Some(binary) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            // An explicit override must fail loudly if invalid.
            return Some(binary.into());
        }
    }
    let exe = format!("qemu-system-aarch64{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|p| p.join(&exe))
        .find(|p| p.is_file())
}

pub(super) struct Capture {
    dir: PathBuf,
    binary: PathBuf,
}

impl Capture {
    /// Child wait and the immediate PID check establish death of each instance.
    /// Historical PIDs may already belong to unrelated processes at suite end.
    #[cfg(windows)]
    pub fn check_teardown(&self) -> Result<(), VmmError> {
        let name = self
            .binary
            .file_stem()
            .ok_or_else(|| VmmError::InvalidConfig("missing QEMU executable name".into()))?;
        let log = self.dir.join("remaining-qemu-count.txt");
        let mut cmd = Command::new("powershell.exe");
        cmd.env("ORACLE_QEMU_NAME", name).args([
            "-NoProfile", "-NonInteractive", "-Command",
            "$ErrorActionPreference='Stop'; @(Get-Process | Where-Object { $_.ProcessName -eq $env:ORACLE_QEMU_NAME }).Count",
        ]);
        child(&mut cmd, &log)?;
        let count = fs::read_to_string(log).map_err(io)?;
        if count.trim() != "0" {
            return Err(VmmError::Device(format!("remaining QEMU count {count:?}")));
        }
        Ok(())
    }

    pub fn new(suite: &str) -> Result<Self, VmmError> {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| VmmError::Device(e.to_string()))?
            .as_nanos();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.debug/oracle/arm64")
            .join(suite)
            .join(id.to_string());
        fs::create_dir_all(&dir).map_err(io)?;
        let binary =
            qemu_path().ok_or_else(|| VmmError::InvalidConfig("QEMU_AARCH64 required".into()))?;
        let log = dir.join("version.txt");
        let (version, _) =
            super::command::version(&mut Command::new(&binary), &log, Duration::from_secs(60))?;
        println!("{suite} {} {}", dir.display(), version.trim());
        Ok(Self { dir, binary })
    }

    pub fn tcg_bytes(
        &mut self,
        bytes: &[u8],
        policy: PauthPolicy,
        tag: &str,
        expected: &[u8],
    ) -> Result<(), VmmError> {
        let img = self.dir.join(format!("{tag}.img"));
        let uart = self.dir.join(format!("{tag}.uart"));
        fs::write(&img, bytes).map_err(io)?;
        let cpu = match policy {
            PauthPolicy::FullQarma5 => "max,pauth-qarma5=on",
            PauthPolicy::ImpdefFast => "max,pauth-impdef=on",
            PauthPolicy::NullCompat => "max,pauth=off",
            _ => return Err(VmmError::Unsupported("unsupported PAuth policy")),
        };
        let mut cmd = Command::new(&self.binary);
        cmd.args([
            "-M",
            "virt",
            "-cpu",
            cpu,
            "-accel",
            "tcg,thread=multi",
            "-smp",
            "1",
            "-m",
            "128M",
            "-display",
            "none",
            "-monitor",
            "none",
            "-serial",
        ])
        .arg(format!("file:{}", uart.display()))
        .arg("-kernel")
        .arg(img);
        child(&mut cmd, &self.dir.join(format!("{tag}.stdout")))?;
        let actual = fs::read(uart).map_err(io)?;
        if actual != expected {
            return Err(VmmError::Device(format!(
                "{tag} TCG UART {actual:02x?} != {expected:02x?}"
            )));
        }
        Ok(())
    }
}
