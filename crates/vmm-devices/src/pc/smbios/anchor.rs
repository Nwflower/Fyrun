use super::encode::{Tables, dword, qword, word};
use crate::pc::invalid;
use vmm_contracts::VmmError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryPoint {
    Auto,
    Ep21,
    Ep30,
}

fn fits(address: u64, len: u64) -> bool {
    len <= u64::from(u16::MAX) && address.checked_add(len).is_some_and(|end| end <= 1 << 32)
}
pub(super) fn template(mode: EntryPoint, address: u64, t: &Tables) -> Result<Vec<u8>, VmmError> {
    let len = u32::try_from(t.bytes.len()).map_err(|_| invalid("SMBIOS exceeds 4 GiB"))?;
    address
        .checked_add(u64::from(len))
        .ok_or_else(|| invalid("SMBIOS address overflow"))?;
    let legacy = fits(address, u64::from(len));
    if mode == EntryPoint::Ep21 && !legacy {
        return Err(invalid("SMBIOS 2.8 placement overflow"));
    }
    if mode == EntryPoint::Ep30 || !legacy {
        let mut ep = vec![0; 24];
        ep[..5].copy_from_slice(b"_SM3_");
        ep[6..11].copy_from_slice(&[24, 3, 0, 0, 1]);
        dword(&mut ep, 12, len);
        Ok(ep)
    } else {
        let mut ep = vec![0; 31];
        ep[..4].copy_from_slice(b"_SM_");
        ep[5..8].copy_from_slice(&[31, 2, 8]);
        word(&mut ep, 8, t.max_size as u16);
        ep[16..21].copy_from_slice(b"_DMI_");
        word(&mut ep, 22, len as u16);
        word(&mut ep, 28, t.handles.len() as u16);
        ep[30] = 0x28;
        Ok(ep)
    }
}
fn checksum(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |n, b| n.wrapping_sub(*b))
}

/// Simulate the firmware table-address fixup and checksums without altering fw_cfg.
pub fn install(template: &[u8], address: u64) -> Result<Vec<u8>, VmmError> {
    let mut ep = template.to_vec();
    match ep.len() {
        31 if ep.starts_with(b"_SM_") && &ep[16..21] == b"_DMI_" && ep[5] == 31 => {
            if !fits(address, u64::from(u16::from_le_bytes([ep[22], ep[23]]))) {
                return Err(invalid("SMBIOS 2.8 out of range"));
            }
            dword(&mut ep, 24, address as u32);
            ep[21] = 0;
            ep[21] = checksum(&ep[16..]);
            ep[4] = 0;
            ep[4] = checksum(&ep);
        }
        24 if ep.starts_with(b"_SM3_") && ep[6] == 24 => {
            let len = u32::from_le_bytes([ep[12], ep[13], ep[14], ep[15]]);
            address
                .checked_add(u64::from(len))
                .ok_or_else(|| invalid("SMBIOS address overflow"))?;
            qword(&mut ep, 16, address);
            ep[5] = 0;
            ep[5] = checksum(&ep);
        }
        _ => return Err(invalid("invalid SMBIOS entry point")),
    }
    Ok(ep)
}
