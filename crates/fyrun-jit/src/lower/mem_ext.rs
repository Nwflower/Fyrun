//! Keep ordered, authenticated and structure accesses out of ordinary run fusion.
use super::mem::{Access, AddrPolicy, StoreGuard};
use crate::emit::x64::{Alu, Cc, Encoder, Reg::*};
use crate::tlb::Layout;
use fyrun_arm64::{CpuState, Index, Instruction, IsaExt, MemExt, Operand, PauthPolicy, Transfer};
use fyrun_types::VmmError;

#[derive(Clone, Copy)]
enum Kind {
    Unprivileged,
    Ordered,
    Auth(u8),
    Structure { elem: u8, count: u8 },
}

#[derive(Clone, Copy)]
pub(crate) struct Extended {
    pub(crate) access: Access,
    kind: Kind,
}

impl Extended {
    pub fn decode(insn: Instruction, word: u32) -> Option<Self> {
        let scalar = |rt, rn, bytes, load| Transfer {
            rt,
            rn,
            bytes,
            load,
            signed: false,
            vector: false,
            second: None,
            index: Index::Offset,
            offset: Operand::Immediate(0),
        };
        let (transfer, narrow, kind) = match insn {
            Instruction::MemExt(MemExt::Signed(mut t, narrow))
                if t.index == Index::Unprivileged =>
            {
                t.index = Index::Offset;
                (t, narrow, Kind::Unprivileged)
            }
            Instruction::Exclusive(t) if word & (1 << 23) != 0 => {
                (scalar(t.rt, t.rn, t.bytes, t.load), false, Kind::Ordered)
            }
            Instruction::MemExt(MemExt::IsaExt(IsaExt::RcpcMem { transfer, narrow })) => {
                (transfer, narrow, Kind::Ordered)
            }
            Instruction::MemExt(MemExt::IsaExt(IsaExt::PauthLoad {
                rt,
                rn,
                offset,
                writeback,
                key_b,
            })) => {
                let mut t = scalar(rt, rn, 8, true);
                t.offset = Operand::Immediate(offset);
                if writeback {
                    t.index = Index::Pre;
                }
                (t, false, Kind::Auth(6 + u8::from(key_b)))
            }
            Instruction::MemExt(MemExt::Structure {
                rt,
                rn,
                bytes,
                load,
                elem,
                post: post @ (None | Some(31)),
                count: count @ 1..=4,
                lane: None,
                replicate: false,
                interleaved: false,
            }) if matches!(bytes, 8 | 16) => {
                let mut t = scalar(rt, rn, bytes, load);
                t.vector = true;
                if post.is_some() {
                    t.index = Index::Post;
                    t.offset = Operand::Immediate(u64::from(count) * u64::from(bytes));
                }
                (t, false, Kind::Structure { elem, count })
            }
            _ => return None,
        };
        Some(Self {
            access: Access {
                transfer,
                narrow,
                literal: None,
            },
            kind,
        })
    }

    // Refill from pre-step registers, including when Rt aliases Rn.
    pub fn refill(self, cpu: &CpuState, policy: PauthPolicy) -> Access {
        let mut a = self.access;
        // Carry the effective translation in the pre-step Transfer through the slow exit.
        if matches!(self.kind, Kind::Unprivileged) && !(cpu.pstate.el == 1 && cpu.uao) {
            a.transfer.index = Index::Unprivileged;
        }
        if let Kind::Auth(op) = self.kind {
            let t = a.transfer;
            let ptr = cpu.reg(t.rn, true);
            a.literal = Some(
                cpu.pauth_value(policy, op, ptr, 0)
                    .wrapping_add(cpu.operand(t.offset, 64)),
            );
        }
        a
    }
}

impl Encoder {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn memory_ext(
        &mut self,
        pc: u64,
        word: u32,
        ext: Extended,
        layout: Layout,
        (smp, sys): (bool, super::sys::SysMode),
        guard: StoreGuard,
        policy: PauthPolicy,
    ) -> Result<(), VmmError> {
        let a = ext.access;
        let t = a.transfer;
        let mut misses = crate::exits::Misses::default();
        let align = match ext.kind {
            Kind::Unprivileged => {
                return self.memory_with(
                    pc,
                    word,
                    a,
                    layout,
                    guard,
                    AddrPolicy::unprivileged(sys.user || !sys.uao),
                );
            }
            Kind::Ordered => {
                self.memory_with(pc, word, a, layout, guard, AddrPolicy::ALIGNED)?;
                if smp && !t.load {
                    self.bytes.extend([0x0f, 0xae, 0xf0]); // MFENCE after releasing the store stripe.
                }
                return Ok(());
            }
            Kind::Auth(_) if policy == PauthPolicy::NullCompat => {
                return self.memory_with(pc, word, a, layout, guard, AddrPolicy::ALIGNED);
            }
            Kind::Auth(op) => {
                self.auth_call(op, t.rn, true, None);
                // Authentication only changes high bits, so SP alignment is unchanged.
                t.bytes
            }
            Kind::Structure { elem, count } => {
                return self.structure_access(pc, word, a, elem, count, layout, guard);
            }
        };
        if t.rn == 31 && layout.check_sp {
            self.test_al(15);
            misses.plain.push(self.jump(Some(Cc::NotEqual)));
        }
        let Operand::Immediate(offset) = t.offset else {
            return Err(VmmError::Unsupported("extended memory register offset"));
        };
        if t.index == Index::Post {
            self.lea(R11, Ax, offset as i32);
        } else {
            self.lea(Ax, Ax, offset as i32);
            if t.index == Index::Pre {
                self.mov(R11, Ax, true);
            }
        }
        self.fast_address_guarded(align, false, a.permission(), layout, guard, &mut misses)?;
        self.record_access(misses, pc, word);
        self.transfer_data(a, 0, guard);
        if t.index != Index::Offset {
            self.put(t.rn, true, R11);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn structure_access(
        &mut self,
        pc: u64,
        word: u32,
        a: Access,
        elem: u8,
        count: u8,
        layout: Layout,
        guard: StoreGuard,
    ) -> Result<(), VmmError> {
        let t = a.transfer;
        let mut misses = crate::exits::Misses::default();
        self.guard_fp(pc, word)?;
        self.get(Ax, t.rn, true);
        if t.rn == 31 && layout.check_sp {
            self.test_al(15);
            misses.plain.push(self.jump(Some(Cc::NotEqual)));
        }
        let total = count * t.bytes;
        if t.index == Index::Post {
            self.lea(R11, Ax, i32::from(total));
        }
        // MMU-off accesses require element alignment. Translated device
        // pages have no fast permissions. Normal RAM follows SCTLR.A.
        let align = if layout.check_alignment { elem } else { 1 };
        let last = (total > align).then_some(total - align);
        self.lookup_span(
            crate::abi::FAST,
            align,
            last,
            a.permission(),
            layout,
            &mut misses.plain,
        );
        if !t.load {
            // An SMP store guard locks one 64-byte physical line; multi-line
            // writes fall back so every covered reservation is invalidated.
            if guard == StoreGuard::Smp && total > 1 {
                self.mov(Cx, Ax, false);
                self.immediate(Alu::And, Cx, 63);
                self.immediate(Alu::Cmp, Cx, 64 - i32::from(total));
                misses.plain.push(self.jump(Some(Cc::Above)));
            }
            self.store_guard(Ax, 0, None, guard, &mut misses)?;
        }
        self.host_address();
        self.record_access(misses, pc, word);
        for i in 0..count {
            let disp = i32::from(i) * i32::from(t.bytes);
            let reg = (t.rt + i) & 31;
            self.vector_transfer(Ax, disp, reg, t.bytes, t.load);
        }
        if !t.load && guard == StoreGuard::Smp {
            self.unlock_line();
        }
        if t.index != Index::Offset {
            self.put(t.rn, true, R11);
        }
        Ok(())
    }
}
