//! Keep ordered, authenticated and structure accesses out of ordinary run fusion.
use super::mem::{Access, AddrPolicy, StoreGuard};
use crate::ExitEdge;
use crate::abi::FAST;
use crate::emit::sse::Xmm::{X0, X1, X2};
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
    Ld2(u8),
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
            Instruction::MemExt(MemExt::Structure {
                rt,
                rn,
                bytes: bytes @ (8 | 16),
                load: true,
                elem: elem @ (1 | 2 | 4 | 8),
                post: post @ (None | Some(31)),
                count: 2,
                lane: None,
                replicate: false,
                interleaved: true,
            }) if matches!((bytes, elem), (8, 1 | 2 | 4) | (16, 1 | 2 | 4 | 8)) => {
                let mut t = scalar(rt, rn, bytes, true);
                t.vector = true;
                // Mark as a 2-register contiguous span so refill checks 2 * bytes.
                t.second = Some((rt + 1) & 31);
                if post.is_some() {
                    t.index = Index::Post;
                    t.offset = Operand::Immediate(u64::from(bytes) * 2);
                }
                (t, false, Kind::Ld2(elem))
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
            Kind::Ld2(elem) => {
                self.guard_fp(pc, word)?;
                self.get(Ax, t.rn, true);
                if t.rn == 31 && layout.check_sp {
                    self.test_al(15);
                    misses
                        .plain
                        .push(self.jump(Some(Cc::NotEqual)), ExitEdge::SpUnaligned);
                }
                let total = t.bytes * 2;
                if t.index == Index::Post {
                    self.lea(R11, Ax, i32::from(total));
                }
                // Prove full 2 * bytes page containment without restricting to a 64B cache line.
                let align = if layout.check_alignment { elem } else { 1 };
                self.lookup_span(
                    FAST,
                    align,
                    (total > align).then_some(total - align),
                    a.permission(),
                    layout,
                    &mut misses.plain,
                );
                self.host_address();
                self.record_access(misses, pc, word);
                self.deinterleave_ld2(t.rt, t.bytes, elem);
                if t.index == Index::Post {
                    self.put(t.rn, true, R11);
                }
                return Ok(());
            }
        };
        if t.rn == 31 && layout.check_sp {
            self.test_al(15);
            misses
                .plain
                .push(self.jump(Some(Cc::NotEqual)), ExitEdge::SpUnaligned);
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
            misses
                .plain
                .push(self.jump(Some(Cc::NotEqual)), ExitEdge::SpUnaligned);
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
                misses
                    .plain
                    .push(self.jump(Some(Cc::Above)), ExitEdge::DirectSlow);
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

    fn deinterleave_ld2(&mut self, rt: u8, bytes: u8, elem: u8) {
        let rt2 = (rt + 1) & 31;
        let ld2_masks = |e: u8| {
            if e == 2 {
                (0x0d0c_0908_0504_0100, 0x0f0e_0b0a_0706_0302)
            } else {
                (0x0e0c_0a08_0604_0200, 0x0f0d_0b09_0705_0301)
            }
        };
        if bytes == 16 {
            match elem {
                8 | 4 => {
                    self.movdqu_load(X0, Ax, 0);
                    self.movdqu_load(X1, Ax, 16);
                    self.movdqa(X2, X0);
                    if elem == 8 {
                        // .2D: [a0,b0],[a1,b1] -> [a0,a1],[b0,b1]
                        self.punpcklqdq(X0, X1);
                        self.write_vector(rt);
                        self.punpckhqdq(X2, X1);
                    } else {
                        // .4S: [a0,b0,a1,b1],[a2,b2,a3,b3] -> [a0..a3],[b0..b3]
                        self.shufps(X0, X1, 0x88);
                        self.write_vector(rt);
                        self.shufps(X2, X1, 0xdd);
                    }
                    self.movdqa(X0, X2);
                }
                elem if self.simd.ssse3 => {
                    let (even, odd) = ld2_masks(elem);
                    self.mov(R9, Ax, true);
                    self.imm(Ax, even);
                    self.movq_to_xmm(X2, Ax);
                    self.imm(Ax, odd);
                    self.movq_to_xmm(X1, Ax);
                    self.punpcklqdq(X2, X1);
                    self.movdqu_load(X0, R9, 0);
                    self.movdqu_load(X1, R9, 16);
                    self.pshufb(X0, X2);
                    self.pshufb(X1, X2);
                    self.movdqa(X2, X0);
                    self.punpcklqdq(X0, X1);
                    self.write_vector(rt);
                    self.punpckhqdq(X2, X1);
                    self.movdqa(X0, X2);
                }
                elem => {
                    // Pure SSE2 radix-2 butterfly transpose: 3 stages for .8H, 4 for .16B.
                    self.movdqu_load(X0, Ax, 0);
                    self.movdqu_load(X1, Ax, 16);
                    let (mut b, mut tmp) = (X1, X2);
                    for _ in 0..(if elem == 2 { 3 } else { 4 }) {
                        self.movdqa(tmp, X0);
                        if elem == 2 {
                            self.punpcklwd(X0, b);
                            self.punpckhwd(tmp, b);
                        } else {
                            self.punpcklbw(X0, b);
                            self.punpckhbw(tmp, b);
                        }
                        std::mem::swap(&mut b, &mut tmp);
                    }
                    self.write_vector(rt);
                    self.movdqa(X0, b);
                }
            }
        } else {
            self.movdqu_load(X0, Ax, 0);
            match elem {
                4 => {
                    // .2S: [a0,b0,a1,b1] -> [a0,a1,0,0],[b0,b1,0,0]
                    self.movdqa(X2, X0);
                    self.pshufd(X0, X0, 0x08);
                    self.zero_upper_xmm(X0);
                    self.write_vector(rt);
                    self.pshufd(X0, X2, 0x0d);
                    self.zero_upper_xmm(X0);
                }
                elem => {
                    if self.simd.ssse3 {
                        let (even, odd) = ld2_masks(elem);
                        self.imm(Ax, even);
                        self.movq_to_xmm(X2, Ax);
                        self.imm(Ax, odd);
                        self.movq_to_xmm(X1, Ax);
                        self.punpcklqdq(X2, X1);
                        self.pshufb(X0, X2);
                    } else {
                        for _ in 0..(if elem == 2 { 2 } else { 3 }) {
                            self.movdqa(X1, X0);
                            self.psrldq(X1, 8);
                            if elem == 2 {
                                self.punpcklwd(X0, X1);
                            } else {
                                self.punpcklbw(X0, X1);
                            }
                        }
                    }
                    self.movdqa(X2, X0);
                    self.zero_upper_xmm(X0);
                    self.write_vector(rt);
                    self.psrldq(X2, 8);
                    self.movdqa(X0, X2);
                }
            }
        }
        self.write_vector(rt2);
    }
}
