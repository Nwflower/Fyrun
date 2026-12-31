//! Exact little-endian RWLN v1 records. No host padding or unaligned casts.
use super::{Result, fault};

pub const MAGIC: u32 = 0x4e4c5752;
pub const VERSION: u32 = 1;
pub const STOPPED: u32 = 0;
pub const RUNNING: u32 = 1;
pub const REFUSED: u32 = 2;
pub const WIFI_MIN: [u32; 4] = [1518, 1518, 124, 2156];
pub const AWDL_MIN: [u32; 4] = [1518, 1518, 1848, 2344];

pub(crate) fn invalid() -> vmm_contracts::VmmError {
    fault("malformed RWLN record")
}
pub(crate) fn check(ok: bool) -> Result<()> {
    if ok { Ok(()) } else { Err(invalid()) }
}

pub(crate) struct Reader<'a>(pub &'a [u8]);
impl<'a> Reader<'a> {
    pub fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (v, tail) = self.0.split_at_checked(len).ok_or_else(invalid)?;
        self.0 = tail;
        Ok(v)
    }
    pub fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| invalid())
    }
    pub fn byte(&mut self) -> Result<u8> {
        Ok(self.bytes::<1>()?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.bytes()?))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes()?))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes()?))
    }
    pub fn zero(&mut self, n: usize) -> Result<()> {
        check(self.take(n)?.iter().all(|&x| x == 0))
    }
    pub fn end(self) -> Result<()> {
        check(self.0.is_empty())
    }
    pub fn header(bytes: &'a [u8], max: usize) -> Result<(u32, u32, Self)> {
        let mut r = Self(bytes);
        let kind = r.u32()?;
        check(bytes.len() <= max && r.u32()? as usize == bytes.len())?;
        let id = r.u32()?;
        r.zero(4)?;
        Ok((kind, id, r))
    }
}
#[derive(Default)]
pub(crate) struct Writer(pub Vec<u8>);
impl Writer {
    pub fn put(&mut self, bytes: impl AsRef<[u8]>) {
        self.0.extend_from_slice(bytes.as_ref())
    }
    pub fn u16(&mut self, v: u16) {
        self.put(v.to_le_bytes())
    }
    pub fn u32(&mut self, v: u32) {
        self.put(v.to_le_bytes())
    }
    pub fn u64(&mut self, v: u64) {
        self.put(v.to_le_bytes())
    }
    pub fn record(self, kind: u32, id: u32) -> Vec<u8> {
        let mut w = Self::default();
        w.u32(kind);
        w.u32(16 + self.0.len() as u32);
        w.u32(id);
        w.u32(0);
        w.put(self.0);
        w.0
    }
}
