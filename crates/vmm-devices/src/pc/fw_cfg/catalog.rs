use crate::pc::{PlatformConfig, invalid};
use std::collections::BTreeMap;
use std::sync::Arc;
use vmm_contracts::VmmError;

const FIRST: u16 = 0x20;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Item {
    pub bytes: Arc<[u8]>,
    pub writable: bool,
}

// File payloads can contain SMBIOS serials, MLBs and UUIDs even inside FirmwareTables.
impl std::fmt::Debug for Item {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Item")
            .field("len", &self.bytes.len())
            .field("writable", &self.writable)
            .finish_non_exhaustive()
    }
}

/// File selectors are frozen in bytewise name order at device construction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Catalog {
    fixed: BTreeMap<u16, Item>,
    files: BTreeMap<String, Item>,
}
impl Catalog {
    pub fn new(c: &PlatformConfig) -> Result<Self, VmmError> {
        let entries = [
            (0, b"QEMU".to_vec()),
            (1, 3u32.to_le_bytes().to_vec()),
            (3, c.ram_bytes.to_le_bytes().to_vec()),
            (4, u16::from(c.nographic).to_le_bytes().to_vec()),
            (5, c.cpu.count()?.to_le_bytes().to_vec()),
            (15, c.cpu.apic_limit.to_le_bytes().to_vec()),
        ];
        Ok(Self {
            fixed: entries
                .into_iter()
                .map(|(k, bytes)| {
                    (
                        k,
                        Item {
                            bytes: bytes.into(),
                            writable: false,
                        },
                    )
                })
                .collect(),
            files: BTreeMap::new(),
        })
    }
    pub fn add_file(&mut self, name: &str, bytes: Vec<u8>, writable: bool) -> Result<(), VmmError> {
        if name.is_empty()
            || name.len() > 55
            || name.contains('\0')
            || self.files.contains_key(name)
            || self.files.len() >= usize::from(0x4000 - FIRST)
            || bytes.len() > u32::MAX as usize
        {
            return Err(invalid(
                "invalid or duplicate fw_cfg file or catalog overflow",
            ));
        }
        self.files.insert(
            name.to_owned(),
            Item {
                bytes: bytes.into(),
                writable,
            },
        );
        Ok(())
    }
    pub fn file(&self, name: &str) -> Option<&[u8]> {
        self.files.get(name).map(|f| f.bytes.as_ref())
    }
    pub fn selector(&self, name: &str) -> Option<u16> {
        self.files
            .keys()
            .position(|k| k == name)
            .map(|i| FIRST + i as u16)
    }
    pub(super) fn freeze(mut self) -> BTreeMap<u16, Item> {
        let mut bytes = (self.files.len() as u32).to_be_bytes().to_vec();
        for (i, (name, item)) in self.files.into_iter().enumerate() {
            let sel = FIRST + i as u16;
            bytes.extend((item.bytes.len() as u32).to_be_bytes());
            bytes.extend(sel.to_be_bytes());
            bytes.extend([0; 2]);
            let mut field = [0; 56];
            field[..name.len()].copy_from_slice(name.as_bytes());
            bytes.extend(field);
            self.fixed.insert(sel, item);
        }
        self.fixed.insert(
            0x19,
            Item {
                bytes: bytes.into(),
                writable: false,
            },
        );
        self.fixed
    }
}
