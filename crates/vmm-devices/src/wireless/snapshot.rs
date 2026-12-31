//! Shared bounded envelope and opaque backend section.
use super::{
    Result, WirelessState,
    backend::MAX_BACKEND_STATE,
    wire::{Reader, Writer},
};
use std::io::{Read, Write};
use vmm_contracts::VmmError;
pub fn invalid() -> VmmError {
    VmmError::VmState("invalid wireless v1 snapshot".into())
}
pub fn ensure(ok: bool) -> Result<()> {
    if ok { Ok(()) } else { Err(invalid()) }
}
fn checksum(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &v in bytes {
        a = (a + u32::from(v)) % 65521;
        b = (b + a) % 65521
    }
    (b << 16) | a
}
pub fn backend_bytes(b: &dyn WirelessState) -> Result<Vec<u8>> {
    let mut v = vec![0; MAX_BACKEND_STATE];
    let len = b.save_state(&mut v)?;
    ensure(len <= v.len())?;
    v.truncate(len);
    b.validate_state(&v)?;
    Ok(v)
}
pub fn blob(w: &mut Writer, v: &[u8]) {
    w.u32(v.len() as u32);
    w.put(v)
}
pub fn read_blob<'a>(r: &mut Reader<'a>, limit: usize) -> Result<&'a [u8]> {
    let n = r.u32()? as usize;
    ensure(n <= limit)?;
    r.take(n)
}
pub fn wrap(magic: [u8; 4], payload: Writer) -> Vec<u8> {
    let mut w = Writer::default();
    w.put(magic);
    w.u32(payload.0.len() as u32);
    w.u32(checksum(&payload.0));
    w.put(payload.0);
    w.0
}
pub fn parse<'a>(bytes: &'a [u8], magic: [u8; 4], limit: usize) -> Result<Reader<'a>> {
    let mut r = Reader(bytes);
    ensure(r.bytes::<4>()? == magic && bytes.len() <= limit)?;
    let len = r.u32()? as usize;
    let sum = r.u32()?;
    ensure(len == r.0.len() && checksum(r.0) == sum)?;
    Ok(r)
}
pub fn read(input: &mut dyn Read, limit: usize) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    input
        .take(limit as u64 + 1)
        .read_to_end(&mut v)
        .map_err(io)?;
    ensure(v.len() <= limit)?;
    Ok(v)
}
fn io(e: std::io::Error) -> VmmError {
    VmmError::VmState(e.to_string())
}
pub fn write(out: &mut dyn Write, v: &[u8]) -> Result<()> {
    out.write_all(v).map_err(io)
}
