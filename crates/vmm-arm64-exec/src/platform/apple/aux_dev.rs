//! Apple `vmapple` AUX configuration, PVG, and metadata MMIO device.
use crate::gic::snapshot::{Reader, Writer};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use vmm_contracts::{BusAccessResult, MmioHandler, VmStateCodec, VmapplePlatformConfig, VmmError};

pub const AUX_SIZE: u64 = 0x3_0000;
pub const PVG_OFFSET: u64 = 0x1_0000;
pub const META_OFFSET: u64 = 0x2_0000;
const SCRATCH_LEN: usize = 0x200;
const PVG_SCRATCH_LEN: usize = 0x100;

struct AuxState {
    pvg_doorbell: u32,
    pvg_count: u64,
    scratch: [u8; SCRATCH_LEN],
    pvg_scratch: [u8; PVG_SCRATCH_LEN],
}

impl Default for AuxState {
    fn default() -> Self {
        Self {
            pvg_doorbell: 0,
            pvg_count: 0,
            scratch: [0; SCRATCH_LEN],
            pvg_scratch: [0; PVG_SCRATCH_LEN],
        }
    }
}

pub struct VmappleAux {
    config: VmapplePlatformConfig,
    vcpu_count: u16,
    state: Mutex<AuxState>,
}

impl VmappleAux {
    pub fn new(config: VmapplePlatformConfig, vcpu_count: u16) -> Result<Arc<Self>, VmmError> {
        Ok(Arc::new(Self {
            config,
            vcpu_count,
            state: Mutex::new(AuxState::default()),
        }))
    }

    pub fn config(&self) -> &VmapplePlatformConfig {
        &self.config
    }

    fn lock(&self) -> Result<MutexGuard<'_, AuxState>, VmmError> {
        self.state
            .lock()
            .map_err(|_| VmmError::Device("vmapple aux lock poisoned".into()))
    }

    fn aux_dword(&self, offset: u64) -> u32 {
        match offset {
            0x000 => 2,
            0x004 => u32::from(self.vcpu_count),
            0x018 => 0,
            0x020 => self.config.ram_size as u32,
            0x024 => (self.config.ram_size >> 32) as u32,
            0x060 => self.config.pool_room_base.0 as u32,
            0x064 => (self.config.pool_room_base.0 >> 32) as u32,
            0x068 => self.config.pool_room_size as u32,
            0x06c => (self.config.pool_room_size >> 32) as u32,
            _ => 0,
        }
    }

    fn serial_byte(&self, index: usize) -> u8 {
        self.config
            .serial_number
            .as_bytes()
            .get(index)
            .copied()
            .unwrap_or(0)
    }

    fn aux_read_byte(&self, st: &AuxState, offset: u64) -> u8 {
        let offset = offset as usize;
        if (0x300..0x300 + SCRATCH_LEN).contains(&offset) {
            return st.scratch[offset - 0x300];
        }
        if (0x500..0x520).contains(&offset) {
            return self.serial_byte(offset - 0x500);
        }
        let model = b"VM0001";
        if (0x540..0x560).contains(&offset) {
            return model.get(offset - 0x540).copied().unwrap_or(0);
        }
        let soc = b"Apple M1 (Virtual)";
        if (0x584..0x5A4).contains(&offset) {
            return soc.get(offset - 0x584).copied().unwrap_or(0);
        }
        let dword = self.aux_dword((offset & !3) as u64);
        (dword >> ((offset & 3) * 8)) as u8
    }

    fn aux_write_byte(st: &mut AuxState, offset: u64, value: u8) {
        let offset = offset as usize;
        if (0x300..0x300 + SCRATCH_LEN).contains(&offset) {
            st.scratch[offset - 0x300] = value;
        }
    }

    fn pvg_dword(&self, st: &AuxState, offset: u64) -> u32 {
        match offset {
            0x00 => 1,
            0x04 => 640,
            0x08 => 480,
            0x0c => 1,
            0x40 => st.pvg_doorbell,
            0x44 => st.pvg_doorbell,
            0x48 => st.pvg_count as u32,
            0x4c => (st.pvg_count >> 32) as u32,
            _ if (0x100..0x100 + PVG_SCRATCH_LEN as u64).contains(&offset) => {
                let i = (offset - 0x100) as usize;
                u32::from_le_bytes([
                    st.pvg_scratch[i],
                    st.pvg_scratch[i + 1],
                    st.pvg_scratch[i + 2],
                    st.pvg_scratch[i + 3],
                ])
            }
            _ => 0,
        }
    }

    fn pvg_write_dword(st: &mut AuxState, offset: u64, value: u32) {
        match offset {
            0x40 => {
                st.pvg_doorbell = value;
                st.pvg_count = st.pvg_count.wrapping_add(1);
            }
            _ if (0x100..0x100 + PVG_SCRATCH_LEN as u64).contains(&offset) => {
                let i = (offset - 0x100) as usize;
                st.pvg_scratch[i..i + 4].copy_from_slice(&value.to_le_bytes());
            }
            _ => {}
        }
    }

    fn meta_dword(&self, offset: u64) -> u32 {
        let magic = u64::from_le_bytes(*b"VMMETA01");
        let serial_len = self.config.serial_number.len().min(64) as u64;
        match offset {
            0x00 => magic as u32,
            0x04 => (magic >> 32) as u32,
            0x08 => self.config.ram_base.0 as u32,
            0x0c => (self.config.ram_base.0 >> 32) as u32,
            0x10 => self.config.ram_size as u32,
            0x14 => (self.config.ram_size >> 32) as u32,
            0x18 => self.config.pool_room_base.0 as u32,
            0x1c => (self.config.pool_room_base.0 >> 32) as u32,
            0x20 => self.config.pool_room_size as u32,
            0x24 => (self.config.pool_room_size >> 32) as u32,
            0x28 => serial_len as u32,
            _ if (0x30..0x70).contains(&offset) => {
                let base = (offset - 0x30) as usize;
                let mut bytes = [0u8; 4];
                for (i, byte) in bytes.iter_mut().enumerate() {
                    *byte = self
                        .config
                        .serial_number
                        .as_bytes()
                        .get(base + i)
                        .copied()
                        .unwrap_or(0);
                }
                u32::from_le_bytes(bytes)
            }
            _ => 0,
        }
    }

    fn read_dword(&self, st: &AuxState, offset: u64) -> u32 {
        if offset < PVG_OFFSET {
            let mut bytes = [0u8; 4];
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = self.aux_read_byte(st, offset + i as u64);
            }
            u32::from_le_bytes(bytes)
        } else if offset < META_OFFSET {
            self.pvg_dword(st, offset - PVG_OFFSET)
        } else {
            self.meta_dword(offset - META_OFFSET)
        }
    }

    fn write_dword(&self, st: &mut AuxState, offset: u64, value: u32) {
        if offset < PVG_OFFSET {
            let bytes = value.to_le_bytes();
            for (i, byte) in bytes.iter().enumerate() {
                Self::aux_write_byte(st, offset + i as u64, *byte);
            }
        } else if offset < META_OFFSET {
            Self::pvg_write_dword(st, offset - PVG_OFFSET, value);
        }
    }
}

impl MmioHandler for VmappleAux {
    fn mmio_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        let len = data.len();
        if !matches!(len, 1 | 2 | 4 | 8)
            || offset
                .checked_add(len as u64)
                .is_none_or(|end| end > AUX_SIZE)
            || !offset.is_multiple_of(len as u64)
        {
            return BusAccessResult::Fault;
        }
        let Ok(st) = self.lock() else {
            return BusAccessResult::Fault;
        };
        if len == 8 {
            let low = self.read_dword(&st, offset);
            let high = self.read_dword(&st, offset + 4);
            data[..4].copy_from_slice(&low.to_le_bytes());
            data[4..].copy_from_slice(&high.to_le_bytes());
            return BusAccessResult::Handled;
        }
        let value = self.read_dword(&st, offset & !3);
        let shift = (offset & 3) * 8;
        data.copy_from_slice(&(value >> shift).to_le_bytes()[..len]);
        BusAccessResult::Handled
    }

    fn mmio_write(&self, offset: u64, data: &[u8]) -> BusAccessResult {
        let len = data.len();
        if !matches!(len, 1 | 2 | 4 | 8)
            || offset
                .checked_add(len as u64)
                .is_none_or(|end| end > AUX_SIZE)
            || !offset.is_multiple_of(len as u64)
        {
            return BusAccessResult::Fault;
        }
        let Ok(mut st) = self.lock() else {
            return BusAccessResult::Fault;
        };
        if len == 8 {
            let low = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            let high = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
            self.write_dword(&mut st, offset, low);
            self.write_dword(&mut st, offset + 4, high);
            return BusAccessResult::Handled;
        }
        let aligned = offset & !3;
        let shift = (offset & 3) * 8;
        let mask = u32::MAX >> (32 - len * 8);
        let mut raw = [0u8; 4];
        raw[..len].copy_from_slice(data);
        let old = self.read_dword(&st, aligned);
        let value = (old & !(mask << shift)) | ((u32::from_le_bytes(raw) & mask) << shift);
        self.write_dword(&mut st, aligned, value);
        BusAccessResult::Handled
    }
}

impl VmStateCodec for VmappleAux {
    fn device_kind(&self) -> &'static str {
        "vmapple-aux"
    }
    fn instance_id(&self) -> String {
        "aux0".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        let st = self.lock()?;
        let mut w = Writer::new();
        w.u32(st.pvg_doorbell);
        w.u64(st.pvg_count);
        w.bytes(&st.scratch);
        w.bytes(&st.pvg_scratch);
        writer
            .write_all(&w.buf)
            .map_err(|e| VmmError::VmState(format!("write vmapple aux state: {e}")))
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        if version != 1 {
            return Err(VmmError::VmState(format!(
                "unsupported vmapple aux state version {version}"
            )));
        }
        let mut bytes = Vec::new();
        reader
            .take(4096)
            .read_to_end(&mut bytes)
            .map_err(|e| VmmError::VmState(format!("read vmapple aux state: {e}")))?;
        let mut r = Reader::new(&bytes);
        let mut restored = AuxState {
            pvg_doorbell: r.u32()?,
            pvg_count: r.u64()?,
            scratch: [0; SCRATCH_LEN],
            pvg_scratch: [0; PVG_SCRATCH_LEN],
        };
        r.bytes(&mut restored.scratch)?;
        r.bytes(&mut restored.pvg_scratch)?;
        if !r.finished() {
            return Err(VmmError::VmState(
                "trailing bytes in vmapple aux state".into(),
            ));
        }
        *self.lock()? = restored;
        Ok(())
    }
}
