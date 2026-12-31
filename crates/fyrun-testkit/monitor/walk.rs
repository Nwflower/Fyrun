//! TTBR0 stage-1 subset shared by the bare-metal monitor and host tests.
//! 32-bit output addresses, no LPA2, HA/HD, TBI or HPD.
#[derive(Clone, Copy)]
pub struct Regime {
    pub root: u64,
    pub size: usize,
    pub bits: u32,
    pub mair: u64,
    pub el: u8,
    pub pan: bool,
    pub uao: bool,
    pub wxn: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    Read,
    Write,
    #[cfg_attr(not(test), allow(dead_code))]
    // Instruction fetches use the interpreter until integration.
    Fetch,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Mapping {
    pub pa: u64,
    pub slot: usize,
    pub level: u8,
    pub writable: bool,
    pub global: bool,
    pub asid: u16,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    Abort(u8),
    Device,
    OutsideRam,
}

impl Regime {
    pub fn walk(
        self,
        va: u64,
        access: Access,
        unprivileged: bool,
        mut read: impl FnMut(usize) -> Option<u64>,
    ) -> Result<Mapping, Fault> {
        use Fault::Abort;
        if !matches!(self.size, 4096 | 16384) || !(25..=48).contains(&self.bits) || self.el > 1 {
            return Err(Abort(4));
        }
        if va >> self.bits != 0 {
            return Err(Abort(0));
        }
        let shift = self.size.trailing_zeros();
        let stride = shift - 3;
        let levels = (self.bits - shift).div_ceil(stride);
        let mut width = self.bits - shift - stride * (levels - 1);
        let mut table = (self.root & 0xffff_ffff_ffff) & !((8u64 << width) - 1);
        if table >> 32 != 0 {
            return Err(Abort(0));
        }
        let mut restrict = 0;
        for level in (4 - levels) as u8..=3 {
            let offset = shift + u32::from(3 - level) * stride;
            let slot = (table + ((va >> offset) & ((1 << width) - 1)) * 8) as usize;
            let d = read(slot).ok_or(Fault::OutsideRam)?;
            let link = d & 2 != 0;
            if d & 1 == 0 || (!link && !(level == 2 || (level == 1 && shift == 12))) {
                return Err(Abort(4 + level));
            }
            let pa = d & 0xffff_ffff_ffff & !(self.size as u64 - 1);
            if pa >> 32 != 0 {
                return Err(Abort(level));
            }
            if level < 3 && link {
                restrict |= (d >> 59) & 15;
                table = pa;
                width = stride;
                continue;
            }
            let mask = (1u64 << offset) - 1;
            if pa & mask != 0 {
                return Err(Abort(4 + level));
            }
            if d & 1024 == 0 {
                return Err(Abort(8 + level));
            }
            let device = (self.mair >> (((d >> 2) & 7) * 8)) & 0xf0 == 0;
            let user = d & 64 != 0 && restrict & 4 == 0;
            let writable = d & 128 == 0 && restrict & 8 == 0;
            let privileged = self.el == 1 && (!unprivileged || self.uao);
            let readable = if privileged {
                !(self.pan && user)
            } else {
                user
            };
            let xn = if privileged {
                d & (1 << 53) != 0 || restrict & 1 != 0 || (user && writable)
            } else {
                d & (1 << 54) != 0 || restrict & 2 != 0
            };
            let allowed = match access {
                Access::Read => readable,
                Access::Write => readable && writable,
                Access::Fetch => !(device || xn || self.wxn && writable && (privileged || user)),
            };
            if !allowed {
                return Err(Abort(12 + level));
            }
            if device {
                return Err(Fault::Device);
            }
            return Ok(Mapping {
                slot,
                level,
                pa: pa | (va & mask),
                writable: readable && writable,
                global: d & 2048 == 0,
                asid: (self.root >> 48) as u16,
            });
        }
        Err(Abort(7))
    }
}
