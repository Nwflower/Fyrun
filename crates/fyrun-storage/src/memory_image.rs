use super::*;
use std::sync::Arc;

/// Immutable raw media. No write cache or discard operations are advertised.
pub struct MemoryImageBackend {
    data: Arc<[u8]>,
    caps: BlockCaps,
}
impl MemoryImageBackend {
    pub fn new(data: impl Into<Arc<[u8]>>) -> Result<Self, VmmError> {
        let data = data.into();
        let mut caps = image_caps(DiskFormat::RawSparse, data.len() as u64, 512, false)?;
        caps.supports_flush = false;
        Ok(Self { data, caps })
    }
}
impl BlockBackend for MemoryImageBackend {
    fn caps(&self) -> BlockCaps {
        self.caps
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), VmmError> {
        check_range(self.caps, offset, buf.len() as u64)?;
        let start = offset as usize;
        buf.copy_from_slice(&self.data[start..start + buf.len()]);
        Ok(())
    }
    fn write_at(&self, _: u64, _: &[u8]) -> Result<(), VmmError> {
        Err(read_only())
    }
    fn flush(&self) -> Result<(), VmmError> {
        Err(read_only())
    }
    fn discard(&self, _: u64, _: u64) -> Result<(), VmmError> {
        Err(read_only())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn immutable_sector_geometry() {
        for size in [0, 511, 513] {
            assert!(MemoryImageBackend::new(vec![0; size]).is_err());
        }
        let b = MemoryImageBackend::new([vec![1; 512], vec![2; 512]].concat()).unwrap();
        let mut dst = [0; 512];
        b.read_at(512, &mut dst).unwrap();
        assert_eq!(dst, [2; 512]);
        for at in [1, 1024, u64::MAX - 511] {
            assert!(b.read_at(at, &mut dst).is_err());
        }
        assert!(b.read_at(0, &mut dst[..511]).is_err());
    }
    #[test]
    fn immutable_rejects_mutations() {
        let b = MemoryImageBackend::new(vec![0; 512]).unwrap();
        assert!(b.caps().read_only && !b.caps().supports_flush && !b.caps().supports_trim);
        assert!(b.write_at(0, &[1; 512]).is_err());
        assert!(b.flush().is_err());
        assert!(b.discard(0, 512).is_err());
    }
}
