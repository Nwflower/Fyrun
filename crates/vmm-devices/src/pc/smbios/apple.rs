use super::encode::{Tables, dword, word};
use std::fmt;
use vmm_contracts::VmmError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppleModel {
    MacPro7_1,
    IMacPro1_1,
    IMac19_1,
    MacBookPro16_1,
}

impl AppleModel {
    // System product, board product and chassis type must describe the same machine.
    pub(super) fn descriptors(self) -> (&'static str, &'static str, u8) {
        match self {
            Self::MacPro7_1 => ("MacPro7,1", "Mac-27AD2F918AE68F61", 7),
            Self::IMacPro1_1 => ("iMacPro1,1", "Mac-7BA5B2D9E42DDD94", 13),
            Self::IMac19_1 => ("iMac19,1", "Mac-AA95B1DDAB278B95", 13),
            Self::MacBookPro16_1 => ("MacBookPro16,1", "Mac-E1008331FDC96864", 9),
        }
    }
}

/// Synthetic VM identity. Persist a distinct seed per VM, independent of CPU topology.
#[derive(Clone, PartialEq, Eq)]
pub struct AppleProfile {
    pub model: AppleModel,
    pub(super) serial: String,
    pub(super) mlb: String,
    pub(super) uuid: [u8; 16],
}

impl fmt::Debug for AppleProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppleProfile")
            .field("model", &self.model)
            .field("identity", &"[REDACTED]")
            .finish()
    }
}

impl AppleProfile {
    pub fn new(model: AppleModel, mut seed: u64) -> Self {
        // Fixed SplitMix64 stream for reproducible identifiers, not secret material.
        let mut next = || {
            seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut x = seed;
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^ (x >> 31)
        };
        let serial = format!("{:012X}", next() & 0xffff_ffff_ffff);
        let mlb = format!("V{:016X}", next());
        let mut uuid = [0; 16];
        uuid[..8].copy_from_slice(&next().to_le_bytes());
        uuid[8..].copy_from_slice(&next().to_le_bytes());
        // UUIDv8, with the first three fields little-endian on the SMBIOS wire.
        uuid[7] = (uuid[7] & 0x0f) | 0x80;
        uuid[8] = (uuid[8] & 0x3f) | 0x80;
        Self {
            model,
            serial,
            mlb,
            uuid,
        }
    }
}

pub(super) fn oem_records(t: &mut Tables, vcpus: u16) -> Result<(), VmmError> {
    const APFS: u32 = 1 << 19;
    const EXTENDED_FEATURES: u32 = 1 << 25;
    const LARGE_BASE_SYSTEM_HIGH: u32 = 1 << (35 - 32);

    // Eight unused region types and flash map entries separate the two dword pairs.
    let mut firmware = vec![0; 96];
    dword(&mut firmware, 8, APFS | EXTENDED_FEATURES);
    dword(&mut firmware, 12, APFS | EXTENDED_FEATURES);
    dword(&mut firmware, 88, LARGE_BASE_SYSTEM_HIGH);
    dword(&mut firmware, 92, LARGE_BASE_SYSTEM_HIGH);
    t.add(128, 0x8000, firmware, &[])?;

    let mut processor = vec![0; 8];
    word(&mut processor, 4, if vcpus >= 8 { 0x0f01 } else { 0x0601 });
    t.add(131, 0x8300, processor, &[])
}
