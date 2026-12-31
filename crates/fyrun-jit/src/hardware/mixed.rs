//! Mixed, straight-line monitor blocks. Only enter these bytes in ring 3
//! with the declared private context and shadow aperture installed.
use super::*;
use crate::abi::{CTX, NZCV, slot};
use fyrun_arm64::IntegerOp;

/// Only scalar context slots are exchanged, never a native JitContext.
pub const FLAGS_OFFSET: usize = NZCV as usize;
pub fn register_offset(r: u8) -> usize {
    slot(r) as usize
}

#[derive(Debug)]
pub struct Recovery {
    pub site: FaultSite,
    /// Entry of the out-of-line spill for this precise instruction boundary.
    pub abort: usize,
    pub retired: usize,
    pub stores: usize,
    /// x86 register number or None for a value already in the context.
    pub live: [Option<u8>; 31],
    pub nzcv_offset: usize,
}

#[derive(Debug)]
pub struct MixedBlock {
    pub code: Vec<u8>,
    pub sites: Vec<Recovery>,
    pub resume: usize,
    pub slow: usize,
}

impl MixedBlock {
    pub fn lookup(&self, offset: usize) -> Option<&Recovery> {
        self.sites
            .binary_search_by_key(&offset, |s| s.site.offset)
            .ok()
            .map(|i| &self.sites[i])
    }
}

pub(super) fn complete(out: &mut Encoder) {
    out.regs.spill(out);
    out.store_pins();
    out.bytes.extend([0xcd, 0x80, 0x0f, 0x0b]);
}

/// Insert a test remap interrupt before instruction `split`. All registers
/// remain allocated across it. Restrict direct access to the supplied window.
pub fn lower_mixed(
    pc: u64,
    words: &[u32],
    split: usize,
    context: u32,
    window: std::ops::Range<i32>,
) -> Result<MixedBlock, VmmError> {
    use crate::emit_x64::{Alu, Cc};
    let bad = || VmmError::Unsupported("unsupported mixed monitor block");
    if pc & 3 != 0
        || !(1..=64).contains(&words.len())
        || split == 0
        || split >= words.len()
        || window.start < 0
        || window.end.saturating_sub(window.start) < 8
        || window.start & 7 != 0
        || window.end & 7 != 0
    {
        return Err(bad());
    }
    let mut out = Encoder::default();
    out.imm(CTX, u64::from(context));
    out.load_pins();
    let mut sites = Vec::new();
    let mut snapshots = Vec::new();
    let mut guards = Vec::new();
    let mut resume = 0;
    let mut stores = 0;
    for (i, word) in words.iter().enumerate() {
        let pc = pc.checked_add(4 * i as u64).ok_or_else(bad)?;
        if i == split {
            out.bytes.extend([0xcd, 0x81]);
            resume = out.label();
        }
        match decode(*word).map_err(|_| bad())? {
            Instruction::Integer {
                op:
                    op @ IntegerOp::Add {
                        rhs: Operand::Immediate(_),
                        ..
                    },
                rd,
                rn,
                width,
            } => {
                out.integer(pc, op, rd, rn, width);
                out.materialize();
            }
            Instruction::Memory(t)
                if t.rn < 31
                    && t.rt < 31
                    && t.bytes == 8
                    && !t.signed
                    && !t.vector
                    && t.second.is_none()
                    && matches!(t.index, Index::Offset | Index::Pre | Index::Post)
                    && (t.index == Index::Offset || t.rt != t.rn) =>
            {
                let Operand::Immediate(n) = t.offset else {
                    return Err(bad());
                };
                let displacement = i32::try_from(n as i64).map_err(|_| bad())?;
                let base = out.allocate(t.rn, false);
                let displacement_for_access = if t.index == Index::Post {
                    0
                } else {
                    displacement
                };
                out.lea(Ax, base, displacement_for_access);
                out.immediate(Alu::Cmp, Ax, window.start);
                guards.push(out.jump(Some(Cc::Below)));
                out.immediate(Alu::Cmp, Ax, window.end - 8);
                guards.push(out.jump(Some(Cc::Above)));
                out.mov(Dx, Ax, true);
                out.immediate(Alu::And, Dx, 7);
                guards.push(out.jump(Some(Cc::NotEqual)));
                let src = (!t.load).then(|| out.allocate(t.rt, false));
                snapshots.push(out.regs);
                sites.push(Recovery {
                    site: FaultSite {
                        offset: out.label(),
                        pc,
                        write: !t.load,
                        displacement: displacement_for_access,
                    },
                    abort: 0,
                    retired: i,
                    stores,
                    live: std::array::from_fn(|r| out.regs.cached(r as u8).map(|reg| reg as u8)),
                    nzcv_offset: FLAGS_OFFSET,
                });
                if let Some(src) = src {
                    out.store(Ax, 0, src, 8);
                    stores += 1;
                } else {
                    // Allocate the destination only after a successful load.
                    out.load(Dx, Ax, 0, 8, false);
                    let dest = out.allocate(t.rt, true);
                    out.mov(dest, Dx, true);
                }
                if t.index != Index::Offset {
                    // AX still holds the checked address, even on a retried MOV.
                    let dest = out.allocate(t.rn, true);
                    out.lea(
                        dest,
                        Ax,
                        if t.index == Index::Post {
                            displacement
                        } else {
                            0
                        },
                    );
                }
            }
            _ => return Err(bad()),
        }
    }
    complete(&mut out);
    for (site, map) in sites.iter_mut().zip(snapshots) {
        site.abort = out.label();
        out.regs = map;
        complete(&mut out);
    }
    let slow = out.label();
    for jump in guards {
        out.patch(jump, slow)?;
    }
    // Unsupported addresses cannot touch the context or cross a page.
    out.bytes.extend([0xcd, 0x82, 0x0f, 0x0b]);
    if out.bytes.len() > 4096 || sites.is_empty() {
        return Err(bad());
    }
    Ok(MixedBlock {
        code: out.bytes,
        sites,
        resume,
        slow,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_sites_cover_only_real_memory_operations() {
        let block = lower_mixed(
            0x4000,
            &[0xb1000508, 0xf940052c, 0xf900092a, 0xf1000694, 0xf9400931],
            3,
            0xc000,
            0x1000000..0x2000000,
        )
        .unwrap();
        assert_eq!(block.sites.len(), 3);
        assert!(block.lookup(block.resume).is_none());
        for (s, (index, stores)) in block.sites.iter().zip([(1, 0), (2, 0), (4, 1)]) {
            assert_eq!(s.site.pc, 0x4000 + 4 * index as u64);
            assert_eq!((s.retired, s.stores), (index, stores));
            assert_eq!(s.nzcv_offset, FLAGS_OFFSET);
            assert!(s.live[8].is_some() && s.live[9].is_some());
            assert!(s.abort > s.site.offset && s.abort < block.slow);
            assert_eq!(block.lookup(s.site.offset).unwrap().abort, s.abort);
            assert!(block.lookup(s.site.offset + 1).is_none());
        }
        assert!(block.sites[0].live[12].is_none());
        assert!(block.sites[1].live[12].is_some());
        assert!(block.sites[2].live[20].is_some());
    }

    #[test]
    fn rejects_invalid_boundaries_and_incomplete_blocks() {
        let lower = |pc, word, split| {
            lower_mixed(pc, &[0xf940052c, word], split, 0xc000, 0x1000000..0x2000000)
        };
        for word in [0, 0xf94003e0, 0xc85f7c20, 0x3dc00020] {
            assert!(lower(0, word, 1).is_err());
        }
        assert!(lower(u64::MAX - 3, 0xf940052c, 1).is_err());
        assert!(lower(0, 0xf940052c, 2).is_err());
    }
}
