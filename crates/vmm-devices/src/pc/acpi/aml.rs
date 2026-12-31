//! AML constructors for the bounded DSDT grammar used by this profile.
pub(super) fn block(op: &[u8], body: Vec<u8>) -> Vec<u8> {
    let mut out = op.to_vec();
    // PkgLength includes itself, excluding the opcode.
    let n = body.len();
    if n + 1 < 64 {
        out.push((n + 1) as u8);
    } else {
        let following = if n + 2 < 4096 {
            1
        } else if n + 3 < 1 << 20 {
            2
        } else {
            3
        };
        let size = n + following + 1;
        out.push(((following as u8) << 6) | (size & 15) as u8);
        for i in 0..following {
            out.push((size >> (4 + i * 8)) as u8);
        }
    }
    out.extend(body);
    out
}
pub(super) fn integer(value: u32) -> Vec<u8> {
    match value {
        0 | 1 => vec![value as u8],
        2..=255 => vec![10, value as u8],
        _ => {
            let mut v = vec![12];
            v.extend(value.to_le_bytes());
            v
        }
    }
}
pub(super) fn string(s: &str) -> Vec<u8> {
    let mut v = vec![13];
    v.extend(s.as_bytes());
    v.push(0);
    v
}
pub(super) fn name(id: &[u8; 4], value: Vec<u8>) -> Vec<u8> {
    let mut v = vec![8];
    v.extend(id);
    v.extend(value);
    v
}
pub(super) fn method(id: &[u8; 4], flags: u8, body: Vec<u8>) -> Vec<u8> {
    let mut v = id.to_vec();
    v.push(flags);
    v.extend(body);
    block(&[0x14], v)
}
pub(super) fn device(id: &[u8; 4], body: Vec<u8>) -> Vec<u8> {
    let mut v = id.to_vec();
    v.extend(body);
    block(&[0x5b, 0x82], v)
}
pub(super) fn resource(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.extend([0x79, 0]);
    let mut body = integer(bytes.len() as u32);
    body.extend(bytes);
    block(&[0x11], body)
}
pub(super) fn io(base: u16, len: u8) -> Vec<u8> {
    let [lo, hi] = base.to_le_bytes();
    vec![0x47, 1, lo, hi, lo, hi, 1, len]
}
