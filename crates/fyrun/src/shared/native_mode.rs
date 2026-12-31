//! Shared window options and Windows boot-only memory and snapshot settings.
use vmm_host::window::ExitHotkeySpec;

#[derive(Default)]
pub struct WindowArgs {
    pub enabled: bool,
    pub fullscreen: bool,
    pub hotkey: Option<ExitHotkeySpec>,
}

impl WindowArgs {
    pub fn requested(&self) -> bool {
        self.enabled || self.fullscreen || self.hotkey.is_some()
    }
    pub fn set_hotkey(&mut self, spec: &str) -> Result<(), String> {
        self.hotkey = Some(ExitHotkeySpec::parse(spec).map_err(|e| format!("--exit-hotkey: {e}"))?);
        Ok(())
    }
}

#[cfg(any(windows, test))]
#[derive(Default)]
pub struct BootOptions {
    pub window: WindowArgs,
    pub load: Option<std::path::PathBuf>,
    pub save: Option<std::path::PathBuf>,
    pub prefault_bytes: u64,
}

#[cfg(any(windows, test))]
impl BootOptions {
    pub fn parse<'a>(
        &mut self,
        flag: &str,
        value: impl FnOnce() -> Result<&'a str, super::cli_args::AppError>,
    ) -> Result<(), super::cli_args::AppError> {
        use super::cli_args::AppError::Cli;
        let arg = || {
            let raw = value()?;
            if raw.is_empty() || raw.starts_with("--") {
                return Err(Cli(format!("missing value for {flag}")));
            }
            Ok(raw)
        };
        match flag {
            "--window" => self.window.enabled = true,
            "--native-fullscreen" => self.window.fullscreen = true,
            "--exit-hotkey" if self.window.hotkey.is_none() => {
                self.window.set_hotkey(arg()?).map_err(Cli)?
            }
            "--load-state" if self.load.is_none() => self.load = Some(arg()?.into()),
            "--save-state-on-exit" if self.save.is_none() => self.save = Some(arg()?.into()),
            "--prefault-limit-mib" if self.prefault_bytes == 0 => {
                self.prefault_bytes = arg()?
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (1..=65536).contains(n))
                    .ok_or_else(|| Cli("--prefault-limit-mib must be in 1..=65536".into()))?
                    << 20;
            }
            _ => return Err(Cli(format!("unknown option or duplicate: {flag}"))),
        }
        Ok(())
    }
}

#[cfg(windows)]
pub fn prefault(
    machine: &vmm_machine_x86::Machine,
    mut bytes: u64,
) -> Result<(), vmm_contracts::VmmError> {
    use vmm_contracts::{AddressRangeKind, Gpa};
    // Walk actual RAM windows, skipping the PCI hole, flash and shared pools.
    // A read faults in backing pages without dirtying a restored guest.
    for range in &machine.topology().plan().ranges {
        if range.kind == AddressRangeKind::Ram {
            let len = bytes.min(range.size);
            for offset in (0..len).step_by(vmm_host::HOST_PAGE_SIZE) {
                machine
                    .memory()
                    .read_gpa(Gpa(range.start + offset), &mut [0])?;
            }
            bytes -= len;
            if bytes == 0 {
                break;
            }
        }
    }
    Ok(())
}
