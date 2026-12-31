//! Linux child accounting. The command field may contain spaces and ')' bytes.
use vmm_contracts::VmmError;

fn parse_process(stat: &[u8], hz: std::ffi::c_long) -> Result<(bool, (f64, f64)), VmmError> {
    let invalid = || VmmError::Device("invalid /proc/<pid>/stat or clock rate".into());
    if hz <= 0 {
        return Err(invalid());
    }
    let end = stat.iter().rposition(|&c| c == b')').ok_or_else(invalid)?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .map_err(|_| invalid())?
        .split_ascii_whitespace();
    let state = fields.next().ok_or_else(invalid)?;
    let ms = |value: Option<&str>| {
        value
            .and_then(|s| s.parse::<u64>().ok())
            .map(|t| t as f64 * 1000. / hz as f64)
            .ok_or_else(invalid)
    };
    // State is field 3. utime and stime are fields 14 and 15, in USER_HZ ticks.
    let user = ms(fields.nth(10))?;
    let kernel = ms(fields.next())?;
    Ok((matches!(state, "Z" | "X"), (kernel, user)))
}

#[cfg(target_os = "linux")]
pub(super) fn process_times(pid: u32) -> Result<(bool, (f64, f64)), VmmError> {
    unsafe extern "C" {
        fn sysconf(name: std::ffi::c_int) -> std::ffi::c_long;
    }
    const SC_CLK_TCK: std::ffi::c_int = 2;
    // SAFETY: _SC_CLK_TCK is a scalar sysconf selector on Linux.
    let hz = unsafe { sysconf(SC_CLK_TCK) };
    let path = format!("/proc/{pid}/stat");
    let stat = std::fs::read(&path).map_err(|e| VmmError::Storage(format!("{path}: {e}")))?;
    parse_process(&stat, hz)
}

#[cfg(test)]
#[test]
fn child_ticks_survive_command_delimiters() -> Result<(), VmmError> {
    let stat = b"42 (abc ) def) Z 1 2 3 4 5 6 7 8 9 10 25 4 0";
    assert_eq!(parse_process(stat, 250)?, (true, (16., 100.)));
    assert!(parse_process(stat, 0).is_err());
    assert!(parse_process(b"42 (x) R 0", 100).is_err());
    Ok(())
}
