//! Display and input syntax shared by the machine launchers.
pub(crate) fn parse_display(raw: &str) -> Result<(u32, u32), String> {
    let (w_s, h_s) = raw
        .split_once('x')
        .or_else(|| raw.split_once('X'))
        .ok_or_else(|| format!("invalid --display {raw:?}: expected <W>x<H>"))?;
    let w: u32 = w_s
        .parse()
        .map_err(|e| format!("invalid --display width {w_s:?}: {e}"))?;
    let h: u32 = h_s
        .parse()
        .map_err(|e| format!("invalid --display height {h_s:?}: {e}"))?;
    if !(320..=4096).contains(&w) || !(240..=4096).contains(&h) {
        return Err(format!("invalid --display {w}x{h}: out of range"));
    }
    Ok((w, h))
}

pub(crate) fn unescape_input(raw: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            continue;
        }
        match chars.next() {
            Some('r') => out.push(b'\r'),
            Some('n') => out.push(b'\n'),
            Some('t') => out.push(b'\t'),
            Some('\\') | None => out.push(b'\\'),
            Some('e') => out.push(0x1B),
            Some('x') => {
                let h1 = chars.next().ok_or("incomplete \\x escape")?;
                let h2 = chars.next().ok_or("incomplete \\x escape")?;
                let hex = format!("{h1}{h2}");
                if !h1.is_ascii_hexdigit() || !h2.is_ascii_hexdigit() {
                    return Err(format!("invalid hex escape \\x{hex}"));
                }
                out.push(
                    u8::from_str_radix(&hex, 16)
                        .map_err(|_| format!("invalid hex escape \\x{hex}"))?,
                );
            }
            Some(other) => {
                out.push(b'\\');
                out.extend_from_slice(other.encode_utf8(&mut [0; 4]).as_bytes());
            }
        }
    }
    Ok(out)
}
