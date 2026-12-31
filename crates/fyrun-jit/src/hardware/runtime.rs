//! Short, page-local ARM64 spans for the machine executor. A span may
//! start with one RAM access. Its base is always the entry register value.
//! Stores end the span so the next fetch observes self-modifying code.
use super::{FaultSite, mixed};
use crate::abi::CTX;
use crate::emit_x64::{Encoder, Reg::*};
use fyrun_arm64::{CpuState, Index, Instruction, IntegerOp, Operand, decode};

pub struct RamAccess {
    pub va: u64,
    pub site: FaultSite,
}

pub struct RuntimeBlock {
    pub code: Vec<u8>,
    pub count: usize,
    pub access: Option<RamAccess>,
}

/// The caller supplies words from the current fetch page, checks data
/// permissions and maps the corresponding 4 KiB page at `aperture`.
/// Only the guest page offset enters the emitted machine code.
pub fn lower_runtime(
    cpu: &CpuState,
    words: &[u32],
    context: u32,
    aperture: u32,
) -> Option<RuntimeBlock> {
    if cpu.pc & 3 != 0 || aperture & 4095 != 0 {
        return None;
    }
    let mut out = Encoder::default();
    let mut access = None;
    let mut count = 0;
    for &word in words.iter().take(16) {
        let Ok(insn) = decode(word) else {
            break;
        };
        let pc = cpu.pc.wrapping_add(4 * count as u64);
        if pc >> 12 != cpu.pc >> 12 {
            break;
        }
        if count == 0 {
            out.imm(CTX, u64::from(context));
            out.load_pins();
        }
        match insn {
            Instruction::Integer {
                op:
                    op @ (IntegerOp::Add {
                        rhs: Operand::Immediate(_),
                        ..
                    }
                    | IntegerOp::Move { .. }
                    | IntegerOp::Address { .. }),
                rd,
                rn,
                width,
            } => {
                out.integer(pc, op, rd, rn, width);
                out.materialize();
            }
            Instruction::Memory(t)
                if count == 0
                    && t.rn < 31
                    && t.rt < 31
                    && t.bytes == 8
                    && !t.vector
                    && !t.signed
                    && t.second.is_none()
                    && t.index == Index::Offset =>
            {
                let Operand::Immediate(n) = t.offset else {
                    break;
                };
                let va = cpu.x[t.rn as usize].wrapping_add(n);
                if va & 7 != 0 {
                    break;
                }
                out.imm(Ax, u64::from(aperture) + (va & 4095));
                let src = (!t.load).then(|| out.allocate(t.rt, false));
                access = Some(RamAccess {
                    va,
                    site: FaultSite {
                        offset: out.label(),
                        pc,
                        write: !t.load,
                        displacement: i32::try_from(n as i64).ok()?,
                    },
                });
                if let Some(src) = src {
                    out.store(Ax, 0, src, 8);
                    count += 1;
                    break;
                }
                out.load(Dx, Ax, 0, 8, false);
                let dest = out.allocate(t.rt, true);
                out.mov(dest, Dx, true);
            }
            _ => break,
        }
        count += 1;
    }
    if count == 0 {
        return None;
    }
    mixed::complete(&mut out);
    Some(RuntimeBlock {
        code: out.bytes,
        count,
        access,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn respects_fetch_store_and_base_boundaries() {
        let mut s = CpuState::default();
        s.x[1] = 0xffff_0000_1234_0000;
        let lower = |s: &CpuState, w: &[u32]| lower_runtime(s, w, 0xc000, 0x200000);
        let load = 0xf9400420;
        let store = 0xf9000822;
        let add = 0x91000421;
        let b = lower(&s, &[load, add, store]).unwrap();
        assert_eq!(b.count, 2);
        let site = b.access.unwrap();
        assert_eq!(site.va, s.x[1] + 8);
        assert!(!site.site.write);
        assert_eq!(lower(&s, &[store, add]).unwrap().count, 1);
        assert_eq!(lower(&s, &[add, load]).unwrap().count, 1);
        s.pc = 0xffc;
        assert_eq!(lower(&s, &[load, add]).unwrap().count, 1);
        s.x[1] = 4091;
        assert!(lower(&s, &[load]).is_none());
        for word in [0xd4000002, 0xf8408420, 0xc85f7c20, 0xf94003e0, 0] {
            assert!(lower(&s, &[word]).is_none());
        }
    }
}
