//! Little-endian VMSAv8-64, 64-bit descriptors, EL1&0 regime without LPA2.
use crate::decode::ones;
use crate::interp::Trap;
use crate::softtlb::{Mapping, Tag};
use crate::{AccessKind, Interpreter, Platform, SystemRegisters};
use fyrun_types::{BusAccessResult, Gpa};

struct Walk {
    addr: u64,
    kind: AccessKind,
    tag: Tag,
    root: u64,
    va_bits: u8,
    pa_bits: u8,
    epd: bool,
    hpd: bool,
}

impl SystemRegisters {
    pub fn asid(&self, operand: u64) -> u16 {
        (operand >> 48) as u16
            & if self.tcr_el1 & (1 << 36) != 0 {
                0xffff
            } else {
                255
            }
    }

    fn params(&self, addr: u64, kind: AccessKind, regime: u8) -> Result<Walk, Trap> {
        let tcr = self.tcr_el1;
        let upper = addr & (1 << 55) != 0;
        let (root, shift, sz, epd) = if upper {
            let shift = match tcr >> 30 & 3 {
                1 => 14,
                2 => 12,
                _ => return Err(Trap::abort(kind, addr, 4)),
            };
            (
                self.ttbr1_el1,
                shift,
                (tcr >> 16) as u8 & 63,
                tcr & (1 << 23) != 0,
            )
        } else {
            let shift = match tcr >> 14 & 3 {
                0 => 12,
                2 => 14,
                _ => return Err(Trap::abort(kind, addr, 4)),
            };
            (self.ttbr0_el1, shift, tcr as u8 & 63, tcr & 128 != 0)
        };
        let pa_bits = match (tcr >> 32) & 7 {
            0 => 32,
            1 => 36,
            2 => 40,
            3 => 42,
            4 => 44,
            5 => 48,
            _ => return Err(Trap::abort(kind, addr, 0)),
        };
        if !(16..=39).contains(&sz) || tcr & (1 << 59) != 0 {
            return Err(Trap::abort(kind, addr, 4));
        }
        let va_bits = 64 - sz;
        let mut va = addr;
        if self.tbi(upper, kind == AccessKind::Fetch) {
            va = crate::decode::sign(addr, 56);
        }
        if (if upper { !va } else { va }) >> va_bits != 0 {
            return Err(Trap::abort(kind, addr, 0));
        }
        let asid = self.asid(if tcr & (1 << 22) != 0 {
            self.ttbr1_el1
        } else {
            self.ttbr0_el1
        });
        let tag = Tag {
            page: va & !ones(shift),
            shift,
            asid,
            regime,
        };
        Ok(Walk {
            addr,
            kind,
            tag,
            root: root & ones(48),
            va_bits,
            pa_bits,
            epd,
            hpd: tcr & (1 << (41 + u32::from(upper))) != 0,
        })
    }
}

impl<P: Platform> Interpreter<P> {
    pub(crate) fn translate(
        &mut self,
        addr: u64,
        kind: AccessKind,
        unaligned: bool,
    ) -> Result<(u64, usize), Trap> {
        self.translate_checked(addr, kind, unaligned, false)
    }

    pub(crate) fn translate_checked(
        &mut self,
        addr: u64,
        kind: AccessKind,
        unaligned: bool,
        forbid_device: bool,
    ) -> Result<(u64, usize), Trap> {
        if self.cpu.sys.sctlr_el1 & 1 == 0 {
            if addr >> 48 != 0 {
                return Err(Trap::abort(kind, addr, 0));
            }
            if unaligned {
                return Err(Trap::abort(kind, addr, 0x21));
            }
            return Ok((addr, 4096 - (addr as usize & 4095)));
        }
        // LDTR/STTR use EL0 permissions unless UAO selected privileged access.
        // Fetch and data share entries, so fetch also tags the data permissions.
        let el = if self.unprivileged_access {
            0
        } else {
            self.cpu.pstate.el
        };
        let walk = self
            .cpu
            .sys
            .params(addr, kind, Tag::regime(el, self.cpu.pan))?;
        let tag = walk.tag;
        let cached = self
            .cache
            .as_ref()
            .and_then(|c| c.lookup(tag, kind, &mut self.stats));
        let mapping = if let Some(m) = cached {
            m
        } else {
            if walk.epd {
                return Err(Trap::abort(kind, addr, 4));
            }
            self.stats.walks += 1;
            let (m, _) = self.walk(&walk)?;
            if let Some(c) = &mut self.cache {
                c.insert(tag, m, kind, &mut self.stats);
            }
            m
        };
        if (unaligned || forbid_device) && mapping.device {
            return Err(Trap::abort(kind, addr, 0x21));
        }
        let allowed = match kind {
            AccessKind::Read => mapping.read,
            AccessKind::Write => mapping.write,
            AccessKind::Fetch => mapping.execute,
        };
        if !allowed {
            return Err(Trap::abort(kind, addr, 12 + mapping.level));
        }
        let offset = addr & ones(tag.shift);
        Ok((mapping.base | offset, (1 << tag.shift) - offset as usize))
    }

    pub(crate) fn at_translate(&mut self, op: u8, rt: u8) -> Result<(), Trap> {
        let addr = self.cpu.reg(rt, false);
        let kind = if op & 1 == 0 {
            AccessKind::Read
        } else {
            AccessKind::Write
        };
        self.cpu.system_state.par_el1 = match self.translate_par(addr, kind, op) {
            Ok(result) => result,
            Err(Trap::Sync { ec: 0x24, iss, .. }) => 1 | (u64::from(iss & 63) << 1),
            Err(e) => return Err(e),
        };
        Ok(())
    }

    fn translate_par(&mut self, addr: u64, kind: AccessKind, op: u8) -> Result<u64, Trap> {
        // PAR_EL1[11] RES1 and NS=1. MMU-off data is Device-nGnRnE, Outer Shareable.
        let fixed = 0xa00;
        if self.cpu.sys.sctlr_el1 & 1 == 0 {
            let (pa, _) = self.translate(addr, kind, false)?;
            return Ok((pa & !4095) | fixed | (2 << 7));
        }
        let el = u8::from(op & 2 == 0);
        // AT walks directly for descriptor attributes. Only RP/WP apply PAN.
        let regime = Tag::regime(el, op & 4 != 0 && self.cpu.pan);
        let walk = self.cpu.sys.params(addr, kind, regime)?;
        if walk.epd {
            return Err(Trap::abort(kind, addr, 4));
        }
        self.stats.walks += 1;
        let (m, desc) = self.walk(&walk)?;
        if !m.read || (kind == AccessKind::Write && !m.write) {
            return Err(Trap::abort(kind, addr, 12 + m.level));
        }
        let attr = (self.cpu.sys.mair_el1 >> (((desc >> 2) & 7) * 8)) & 255;
        let sh = if m.device || attr == 0x44 {
            2
        } else {
            (desc >> 8) & 3
        };
        let pa = m.base | (addr & ones(walk.tag.shift));
        Ok((attr << 56) | (pa & !4095) | fixed | (sh << 7))
    }

    fn walk(&mut self, w: &Walk) -> Result<(Mapping, u64), Trap> {
        let shift = w.tag.shift;
        let stride = shift - 3;
        let levels = (w.va_bits - shift).div_ceil(stride);
        let start = 4 - levels;
        let mut index_bits = w.va_bits - shift - (levels - 1) * stride;
        let mut base = w.root & !ones(index_bits + 3);
        let fault = |fsc| Trap::abort(w.kind, w.addr, fsc);
        if base >> w.pa_bits != 0 {
            return Err(fault(0));
        }
        let mut restrictions = 0;
        for level in start..=3 {
            let offset = shift + (3 - level) * stride;
            let index = (w.tag.page >> offset) & ones(index_bits);
            let mut bytes = [0u8; 8];
            if self.platform.read(Gpa(base + index * 8), &mut bytes)? != BusAccessResult::Handled {
                return Err(fault(0x14 + level));
            }
            let desc = u64::from_le_bytes(bytes);
            if desc & 1 == 0 {
                return Err(fault(4 + level));
            }
            let table = desc & 2 != 0;
            if !table && !(level == 2 || (level == 1 && shift == 12)) {
                return Err(fault(4 + level));
            }
            let pa = desc & ones(48) & !ones(shift);
            if pa >> w.pa_bits != 0 {
                return Err(fault(level));
            }
            if level != 3 && table {
                base = pa;
                index_bits = stride;
                if !w.hpd {
                    restrictions |= (desc >> 59) & 15;
                }
                continue;
            }
            if pa & ones(offset) != 0 {
                return Err(fault(4 + level));
            }
            if desc & (1 << 10) == 0 {
                return Err(fault(8 + level));
            }
            let output = pa | (w.tag.page & ones(offset));
            return Ok((self.permissions(w, desc, restrictions, output, level), desc));
        }
        Err(fault(7))
    }

    fn permissions(&self, w: &Walk, d: u64, table: u64, base: u64, level: u8) -> Mapping {
        let sys = &self.cpu.sys;
        let attr = (sys.mair_el1 >> (((d >> 2) & 7) * 8)) as u8;
        let device = attr & 0xf0 == 0;
        let user = d & (1 << 6) != 0 && table & 4 == 0;
        let writable = d & (1 << 7) == 0 && table & 8 == 0;
        let privileged = w.tag.regime != Tag::EL0;
        let accessible = privileged || user;
        let read = accessible && !(w.tag.regime == Tag::EL1_PAN1 && user);
        let write = read && writable;
        let xn = if privileged {
            d & (1 << 53) != 0 || table & 1 != 0 || (user && writable)
        } else {
            d & (1 << 54) != 0 || table & 2 != 0
        };
        let wxn = sys.sctlr_el1 & (1 << 19) != 0 && accessible && writable;
        let execute = !device && !xn && !wxn;
        Mapping {
            base,
            level,
            global: d & (1 << 11) == 0,
            device,
            read,
            write,
            execute,
        }
    }
}
