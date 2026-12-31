pub(super) fn put32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
pub(super) fn put64(data: &mut [u8], at: usize, value: u64) {
    data[at..at + 8].copy_from_slice(&value.to_le_bytes());
}
pub(super) fn table(id: &[u8; 4], revision: u8, len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    bytes[..4].copy_from_slice(id);
    put32(&mut bytes, 4, len as u32);
    bytes[8] = revision;
    bytes[10..24].copy_from_slice(b"REIMS REIMSVMM");
    put32(&mut bytes, 24, 1);
    bytes[28..32].copy_from_slice(b"RMSV");
    put32(&mut bytes, 32, 1);
    bytes
}
pub(super) fn gas(data: &mut [u8], at: usize, port: u16, bits: u8, access: u8) {
    data[at..at + 4].copy_from_slice(&[1, bits, 0, access]);
    put64(data, at + 4, u64::from(port));
}
