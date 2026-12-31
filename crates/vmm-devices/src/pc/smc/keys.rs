/// Caller-supplied key material. Intentionally neither printable nor defaultable.
pub struct Osk([u8; 64]);
impl Osk {
    pub fn new(bytes: [u8; 64]) -> Self {
        Self(bytes)
    }
    // IDs 0..5 are values, 6..9 are enumerable names. 10 denotes reset history.
    pub(super) fn response(&self, id: u8) -> Option<&[u8]> {
        match id {
            0 => Some(&[3]),
            1 | 2 | 10 => Some(&[0]),
            3 => Some(&[1, 0x13, 0xf, 0, 0, 3]),
            4 => Some(&self.0[..32]),
            5 => Some(&self.0[32..]),
            6..=9 => Some(&NAMES[usize::from(id - 6)]),
            _ => None,
        }
    }
}
pub(super) const NAMES: [[u8; 4]; 6] = [*b"MSSD", *b"MSSP", *b"NATJ", *b"REV ", *b"OSK0", *b"OSK1"];
