use super::{Result, XhciController, fault};
use vmm_contracts::Gpa;

pub(super) const SUCCESS: u8 = 1;
pub(super) const BUFFER: u8 = 2;
pub(super) const TRB_ERROR: u8 = 5;
pub(super) const CONTEXT_ERROR: u8 = 19;
pub(super) const BUDGET: usize = 256;
pub(super) type Completion<T> = std::result::Result<T, u8>;

#[derive(Clone, Copy, Default)]
pub(in crate::usb) struct Trb {
    pub ptr: u64,
    pub status: u32,
    pub flags: u32,
}
impl Trb {
    pub fn kind(self) -> u32 {
        (self.flags >> 10) & 63
    }
    pub fn len(self) -> usize {
        (self.status & 0x1ffff) as usize
    }
    pub fn target(self) -> usize {
        (self.status >> 22) as usize
    }
}

impl XhciController {
    pub(super) fn dma_read(&self, addr: u64, data: &mut [u8]) -> Result<()> {
        self.check_reset()?;
        addr.checked_add(data.len() as u64)
            .ok_or_else(|| fault("read overflow"))?;
        self.mem.read_gpa(Gpa(addr), data)?;
        self.check_reset()
    }
    pub(super) fn dma_write(&self, addr: u64, data: &[u8]) -> Result<()> {
        self.check_reset()?;
        addr.checked_add(data.len() as u64)
            .ok_or_else(|| fault("write overflow"))?;
        self.mem.write_gpa(Gpa(addr), data)?;
        self.check_reset()
    }
    pub(super) fn trb(&self, addr: u64) -> Result<Trb> {
        let mut bytes = [0; 16];
        self.dma_read(addr, &mut bytes)?;
        let mut ptr = [0; 8];
        ptr.copy_from_slice(&bytes[..8]);
        let mut status = [0; 4];
        status.copy_from_slice(&bytes[8..12]);
        let mut flags = [0; 4];
        flags.copy_from_slice(&bytes[12..]);
        Ok(Trb {
            ptr: u64::from_le_bytes(ptr),
            status: u32::from_le_bytes(status),
            flags: u32::from_le_bytes(flags),
        })
    }

    /// Cursor bit 0 is the consumer cycle. A bounded Link walk also covers
    /// multi-node loops and self-links whose Toggle Cycle bit is clear.
    pub(super) fn fetch(&self, cursor: &mut u64) -> Completion<Option<(u64, Trb)>> {
        for _ in 0..32 {
            let addr = *cursor & !1;
            if addr == 0 || addr & 15 != 0 {
                return Err(TRB_ERROR);
            }
            let t = self.trb(addr).map_err(|_| BUFFER)?;
            if u64::from(t.flags & 1) != *cursor & 1 {
                return Ok(None);
            }
            if t.kind() != 6 {
                *cursor = cursor.checked_add(16).ok_or(BUFFER)?;
                return Ok(Some((addr, t)));
            }
            if t.ptr & 15 != 0 {
                return Err(TRB_ERROR);
            }
            *cursor = t.ptr | ((*cursor ^ u64::from(t.flags >> 1)) & 1);
        }
        Err(TRB_ERROR)
    }
}
