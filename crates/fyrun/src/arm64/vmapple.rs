//! vmapple identity and media options, and raw boot payloads for either board.
use crate::shared::device_options::Disk;
use fyrun_machine_arm64::platform::Arm64MachineProfile;
use fyrun_machine_arm64::platform::session::WindowOptions;
use std::{collections::VecDeque, path::Path, time::Duration};

#[derive(Default)]
pub(crate) struct BootOptions<'a> {
    pub ppm: Option<&'a Path>,
    pub screenshot: Option<&'a Path>,
    pub title: Option<&'a str>,
    pub rx: RxOptions,
    pub watch_pcs: Vec<u64>,
    pub trace_el0_svc: Option<usize>,
    pub window: crate::shared::native_mode::WindowArgs,
    pub display: Option<(u32, u32)>,
    pub aux: Option<Disk<'a>>,
    pub ecid: Option<u64>,
    pub serial: Option<&'a str>,
    pub ramdisk: Option<&'a Path>,
    pub trustcaches: Vec<&'a Path>,
    pub blobs: Vec<(u64, &'a Path)>,
}

impl<'a> BootOptions<'a> {
    pub fn take_window(&mut self) -> Option<WindowOptions> {
        self.window.requested().then(|| WindowOptions {
            title: self.title.map(str::to_owned),
            fullscreen: self.window.fullscreen,
            hotkey: self.window.hotkey.take(),
        })
    }

    pub fn add_watch_pcs(&mut self, raw: &str) -> Result<(), String> {
        use fyrun_machine_arm64::trace::MAX_WATCH_PCS;
        for value in raw.split(',') {
            if self.watch_pcs.len() == MAX_WATCH_PCS {
                return Err(format!(
                    "--trace-pc accepts at most {MAX_WATCH_PCS} addresses"
                ));
            }
            let hex = value
                .strip_prefix("0x")
                .or_else(|| value.strip_prefix("0X"))
                .unwrap_or(value);
            let pc = u64::from_str_radix(hex, 16)
                .ok()
                .filter(|pc| !hex.starts_with('+') && pc & 3 == 0)
                .ok_or("--trace-pc requires four-byte aligned hexadecimal addresses")?;
            self.watch_pcs.push(pc);
        }
        self.trace_el0_svc.get_or_insert(16);
        Ok(())
    }

    pub fn set_trace_capacity(&mut self, raw: &str) -> Result<(), String> {
        use fyrun_machine_arm64::MAX_TRACE_CAPACITY;
        self.trace_el0_svc = Some(
            raw.parse::<usize>()
                .ok()
                .filter(|n| {
                    raw.bytes().all(|b| b.is_ascii_digit()) && (1..=MAX_TRACE_CAPACITY).contains(n)
                })
                .ok_or_else(|| format!("--trace-el0-svc requires 1..={MAX_TRACE_CAPACITY}"))?,
        );
        Ok(())
    }

    pub fn set_ecid(&mut self, raw: &str) -> Result<(), String> {
        let hex = raw
            .strip_prefix("0x")
            .or_else(|| raw.strip_prefix("0X"))
            .unwrap_or(raw);
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid --ecid: expected hexadecimal digits".into());
        }
        self.ecid = Some(u64::from_str_radix(hex, 16).map_err(|e| format!("invalid --ecid: {e}"))?);
        Ok(())
    }

    pub fn add_blob(&mut self, raw: &'a str) -> Result<(), String> {
        let (path, addr) = raw
            .rsplit_once('@')
            .filter(|(p, _)| !p.is_empty())
            .ok_or("--load-blob requires <path>@<gpa>")?;
        let gpa = if let Some(hex) = addr.strip_prefix("0x").or_else(|| addr.strip_prefix("0X")) {
            if !hex
                .split('_')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(format!("invalid --load-blob GPA: {addr}"));
            }
            parse_addr("--load-blob", &addr.replace('_', ""))?
        } else {
            parse_addr("--load-blob", addr)?
        };
        self.blobs.push((gpa, Path::new(path)));
        Ok(())
    }

    pub fn needs_video(&self, native: bool) -> bool {
        self.ppm.is_some() || (!native && self.window.enabled)
    }

    pub fn validate(
        &mut self,
        board: Arm64MachineProfile,
        native: bool,
        xnu: bool,
        initrd: bool,
    ) -> Result<(), String> {
        if !xnu && (self.ramdisk.is_some() || !self.trustcaches.is_empty()) {
            return Err("--xnu-ramdisk and --xnu-trustcache require --xnu-boot".into());
        }
        if initrd && self.ramdisk.is_some() {
            return Err("--xnu-ramdisk conflicts with --initrd".into());
        }
        if self.ppm.is_some() && !xnu {
            return Err("--boot-fb-ppm requires --xnu-boot".into());
        }
        if self.title.is_some() && !self.window.requested() {
            return Err("--window-title requires --window or --native-fullscreen".into());
        }
        if xnu && self.needs_video(native) && board != Arm64MachineProfile::Vmapple {
            return Err("XNU boot video requires --machine-profile vmapple".into());
        }
        if !native
            && ((!xnu && self.window.enabled)
                || self.window.fullscreen
                || self.window.hotkey.is_some()
                || self.display.is_some())
        {
            return Err("--window, --native-fullscreen, --exit-hotkey and --display require --reims-gpu-lib".into());
        }
        if board != Arm64MachineProfile::Vmapple
            && (self.aux.is_some() || self.ecid.is_some() || self.serial.is_some())
        {
            return Err(
                "--vmapple-aux, --ecid and --serial require --machine-profile vmapple".into(),
            );
        }
        if self.serial.is_some_and(|s| {
            !(1..=31).contains(&s.len()) || !s.bytes().all(|b| (32..=126).contains(&b))
        }) {
            return Err("--serial requires 1..=31 printable ASCII bytes".into());
        }
        self.blobs.sort_unstable_by_key(|&(addr, _)| addr);
        Ok(())
    }
}

pub(crate) fn parse_addr(flag: &str, raw: &str) -> Result<u64, String> {
    let parsed = if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        if hex.is_empty() {
            return Err(format!("invalid {flag}: {raw} (empty hex literal)"));
        }
        u64::from_str_radix(hex, 16)
    } else if raw.bytes().all(|b| b.is_ascii_digit()) {
        raw.parse::<u64>()
    } else {
        return Err(format!(
            "invalid {flag}: {raw} (expected unsigned decimal digits)"
        ));
    };
    parsed.map_err(|_| format!("invalid {flag}: {raw} (expected 0x<hex> or decimal address)"))
}

pub(crate) fn check_distinct_outputs(paths: &[(&str, Option<&Path>)]) -> Result<(), String> {
    for (idx, (flag_a, path_a)) in paths.iter().enumerate() {
        let Some(a) = path_a else {
            continue;
        };
        for (flag_b, path_b) in &paths[idx + 1..] {
            if let Some(b) = path_b
                && a == b
            {
                return Err(format!("{flag_a} and {flag_b} require distinct paths"));
            }
        }
    }
    Ok(())
}

pub(crate) const RX_HELP: &str = r"  --send <text>          Queue PL011 RX text (repeatable, supports \r \n \t \e \\ \xNN)
  --send-after <p>=<t>   Queue text after literal PL011 TX pattern, in script order
  --send-delay-ms <ms>   Delay before each injection (0..=60000, default 500)";

#[derive(Clone)]
pub(crate) struct ScriptedRxStep {
    pub pattern: Option<Vec<u8>>,
    pub bytes: Vec<u8>,
    pub delay: Duration,
}

#[derive(Default)]
pub(crate) struct RxOptions {
    steps: VecDeque<ScriptedRxStep>,
    delay: Option<Duration>,
}

impl RxOptions {
    pub fn parse<'a>(
        &mut self,
        flag: &str,
        it: &mut impl Iterator<Item = &'a str>,
    ) -> Result<bool, String> {
        if !matches!(flag, "--send" | "--send-after" | "--send-delay-ms") {
            return Ok(false);
        }
        let raw = it
            .next()
            .ok_or_else(|| format!("missing value for {flag}"))?;
        let (pattern, text) = match flag {
            "--send" => (None, raw),
            "--send-after" => {
                let (pat, text) = raw
                    .split_once('=')
                    .filter(|(p, _)| !p.is_empty())
                    .ok_or("--send-after requires <pattern>=<text> with a nonempty pattern")?;
                (Some(pat.as_bytes().to_vec()), text)
            }
            _ => {
                let ms = raw
                    .parse::<u64>()
                    .ok()
                    .filter(|n| raw.bytes().all(|b| b.is_ascii_digit()) && *n <= 60_000)
                    .ok_or("--send-delay-ms requires decimal milliseconds in 0..=60000")?;
                self.delay = Some(Duration::from_millis(ms));
                return Ok(true);
            }
        };
        self.steps.push_back(ScriptedRxStep {
            pattern,
            bytes: crate::shared::cli_args::unescape_input(text)?,
            delay: Duration::ZERO,
        });
        Ok(true)
    }

    pub fn take_steps(&mut self) -> VecDeque<ScriptedRxStep> {
        for step in &mut self.steps {
            step.delay = self.delay.unwrap_or(Duration::from_millis(500));
        }
        std::mem::take(&mut self.steps)
    }
}
