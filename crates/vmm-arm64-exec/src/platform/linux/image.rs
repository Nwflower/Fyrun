//! Uncompressed AArch64 Image handover, Documentation/arch/arm64/booting.rst.
use vmm_contracts::VmmError;

pub struct LinuxImage {
    pub load: u64,
    pub end: u64,
}

impl LinuxImage {
    pub fn detect(
        image: &[u8],
        ram_base: u64,
        requested: Option<u64>,
    ) -> Result<Option<Self>, VmmError> {
        if image.get(56..60) != Some(b"ARM\x64") {
            return Ok(None);
        }
        let invalid = || VmmError::InvalidConfig("invalid ARM64 Image size or placement".into());
        let header = image.first_chunk::<64>().ok_or_else(invalid)?;
        let field = |at: usize| -> Result<u64, VmmError> {
            Ok(u64::from_le_bytes(
                header[at..at + 8].try_into().map_err(|_| invalid())?,
            ))
        };
        let size = field(16)?;
        let offset = if size == 0 { 0x80000 } else { field(8)? };
        if field(24)? & 1 != 0 {
            return Err(VmmError::Unsupported("big-endian ARM64 Image"));
        }
        let base = ram_base
            .checked_next_multiple_of(1 << 21)
            .ok_or_else(invalid)?;
        let load = requested.unwrap_or(base.checked_add(offset).ok_or_else(invalid)?);
        if !load.is_multiple_of(4)
            || load
                .checked_sub(offset)
                .is_none_or(|addr| addr < ram_base || !addr.is_multiple_of(1 << 21))
        {
            return Err(invalid());
        }
        let end = load
            .checked_add(size.max(image.len() as u64))
            .ok_or_else(invalid)?;
        Ok(Some(Self { load, end }))
    }
}
