use crate::pc::invalid;
use std::collections::BTreeSet;
use vmm_contracts::VmmError;

#[derive(Default)]
pub(super) struct Tables {
    pub bytes: Vec<u8>,
    pub max_size: usize,
    pub handles: BTreeSet<u16>,
}
impl Tables {
    pub fn add(
        &mut self,
        kind: u8,
        handle: u16,
        mut data: Vec<u8>,
        strings: &[&str],
    ) -> Result<(), VmmError> {
        if !self.handles.insert(handle) || !(4..=255).contains(&data.len()) {
            return Err(invalid("invalid SMBIOS structure or duplicate handle"));
        }
        data[0] = kind;
        data[1] = data.len() as u8;
        word(&mut data, 2, handle);
        for s in strings {
            if s.is_empty() || s.contains('\0') || s.len() > 255 {
                return Err(invalid("invalid SMBIOS string"));
            }
            data.extend(s.as_bytes());
            data.push(0);
        }
        if strings.is_empty() {
            data.push(0);
        }
        data.push(0);
        self.max_size = self.max_size.max(data.len());
        self.bytes.extend(data);
        Ok(())
    }
}
pub(super) fn word(data: &mut [u8], offset: usize, n: u16) {
    data[offset..offset + 2].copy_from_slice(&n.to_le_bytes());
}
pub(super) fn dword(data: &mut [u8], offset: usize, n: u32) {
    data[offset..offset + 4].copy_from_slice(&n.to_le_bytes());
}
pub(super) fn qword(data: &mut [u8], offset: usize, n: u64) {
    data[offset..offset + 8].copy_from_slice(&n.to_le_bytes());
}
