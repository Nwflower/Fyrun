//! Keep ordered, authenticated and structure accesses out of ordinary run fusion.
use super::mem::{Access, AddrPolicy, StoreGuard};
use crate::ExitEdge;
use crate::abi::FAST;
use crate::emit::sse::Xmm::{X0, X1, X2};
use crate::emit::x64::{Alu, Cc, Encoder, Reg::*, Shift};
use crate::tlb::Layout;
use fyrun_arm64::{CpuState, Index, Instruction, IsaExt, MemExt, Operand, PauthPolicy, Transfer};
use fyrun_types::VmmError;

#[derive(Clone, Copy)]
enum Kind {
    Unprivileged,
    Ordered,
    Auth(u8),
    Structure(Structure),
}

#[derive(Clone, Copy)]
struct Structure {
    elem: u8,
    count: u8,
    form: Form,
}

#[derive(Clone, Copy)]
enum Form {
    Contiguous,
    Interleaved2,
    Lane(u8),
    Replicate(u8),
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
                elem: elem @ (1 | 2 | 4 | 8),
                post: post @ (None | Some(31)),
                count: count @ 1..=4,
                lane,
                replicate,
                interleaved,
            }) => {
                let form = match (count, lane, replicate, interleaved) {
                    (_, None, false, false) if matches!(bytes, 8 | 16) => Form::Contiguous,
                    (2, None, false, true) if matches!(bytes, 8 | 16) && bytes > elem => {
                        Form::Interleaved2
                    }
                    (1, Some(i), false, false) if bytes == elem && i < 16 / elem => Form::Lane(i),
                    (1, None, true, false) if load && matches!(bytes, 8 | 16) => {
                        Form::Replicate(bytes)
                    }
                    _ => return None,
                };
                // Transfer describes memory for both lookup and slow-step refill.
                // LD1R's destination width is independent of its one-element read.
                let mut t = scalar(rt, rn, if replicate { elem } else { bytes }, load);
                t.vector = true;
                if interleaved {
                    t.second = Some((rt + 1) & 31);
                }
                if post.is_some() {
                    t.index = Index::Post;
                    t.offset = Operand::Immediate(u64::from(count * t.bytes));
                }
                (t, false, Kind::Structure(Structure { elem, count, form }))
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
            Kind::Structure(shape) => {
                return self.structure_access(pc, word, a, shape, layout, guard);
            }
        };
        self.guard_sp(t.rn, layout, &mut misses);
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
        self.writeback(t);
        Ok(())
    }

    fn lookup_structure(
        &mut self,
        a: Access,
        elem: u8,
        total: u8,
        layout: Layout,
        misses: &mut crate::exits::Misses,
    ) {
        let t = a.transfer;
        self.get(Ax, t.rn, true);
        self.guard_sp(t.rn, layout, misses);
        if t.index == Index::Post {
            self.lea(R11, Ax, i32::from(total));
        }
        // Structures always start at the old base. Use the full register
        // count here, since a single Transfer may describe up to 64 bytes.
        let (align, last) = if t.rn == 31 && layout.check_sp && total <= 16 {
            (1, None)
        } else {
            let align = if layout.check_alignment { elem } else { 1 };
            (align, (total > align).then_some(total - align))
        };
        self.lookup_span(FAST, align, last, a.permission(), layout, &mut misses.plain);
    }

    fn structure_access(
        &mut self,
        pc: u64,
        word: u32,
        a: Access,
        Structure { elem, count, form }: Structure,
        layout: Layout,
        guard: StoreGuard,
    ) -> Result<(), VmmError> {
        let t = a.transfer;
        let mut misses = crate::exits::Misses::default();
        self.guard_fp(pc, word)?;
        let total = count * t.bytes;
        self.lookup_structure(a, elem, total, layout, &mut misses);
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
        match form {
            Form::Contiguous => {
                for i in 0..count {
                    let disp = i32::from(i) * i32::from(t.bytes);
                    let reg = (t.rt + i) & 31;
                    self.vector_transfer(Ax, disp, reg, t.bytes, t.load);
                }
            }
            Form::Interleaved2 if t.load => self.deinterleave_ld2(t.rt, t.bytes, elem),
            Form::Interleaved2 => self.interleave_st2(t.rt, t.bytes, elem),
            Form::Lane(i) => self.transfer_lane(t, i),
            Form::Replicate(bytes) => {
                if elem == 8 {
                    self.movq_load(X0, Ax, 0);
                    if bytes == 16 {
                        self.punpcklqdq(X0, X0);
                    }
                    self.write_vector(t.rt);
                } else {
                    self.load(Cx, Ax, 0, elem, false);
                    self.splat_gpr(X0, Cx, elem * 8);
                    self.store_result(t.rt, bytes == 16);
                }
            }
        }
        if !t.load && guard == StoreGuard::Smp {
            self.unlock_line();
        }
        self.writeback(t);
        Ok(())
    }

    fn transfer_lane(&mut self, t: Transfer, lane: u8) {
        self.read_vector(X0, t.rt);
        if t.bytes == 8 {
            self.mov_qword_lane(X0, Ax, lane != 0, t.load);
        } else if t.load {
            self.load(Cx, Ax, 0, t.bytes, false);
            match t.bytes {
                4 if self.simd.sse41 => self.pinsrd(X0, Cx, lane),
                4 => {
                    self.pinsrw(X0, Cx, lane * 2);
                    self.shift(Shift::Shr, Cx, 16, false);
                    self.pinsrw(X0, Cx, lane * 2 + 1);
                }
                2 => self.pinsrw(X0, Cx, lane),
                _ if self.simd.sse41 => self.pinsrb_sse41(X0, Cx, lane),
                _ => {
                    // SSE2 inserts a word. Keep the byte adjacent to the target.
                    self.pextrw(R9, X0, lane / 2);
                    if lane & 1 != 0 {
                        self.immediate(Alu::And, R9, 0xff);
                        self.shift(Shift::Shl, Cx, 8, false);
                    } else {
                        self.immediate(Alu::And, R9, 0xff00);
                    }
                    self.alu(Alu::Or, Cx, R9, false);
                    self.pinsrw(X0, Cx, lane / 2);
                }
            }
        } else {
            match t.bytes {
                4 if self.simd.sse41 => self.pextrd(Cx, X0, lane),
                2 => self.pextrw(Cx, X0, lane),
                1 if self.simd.sse41 => self.pextrb_sse41(Cx, X0, lane),
                _ => {
                    if lane != 0 {
                        self.psrldq(X0, lane * t.bytes);
                    }
                    self.movd_from_xmm(Cx, X0);
                }
            }
            self.store(Ax, 0, Cx, t.bytes);
        }
        if t.load {
            self.write_vector(t.rt);
        }
    }

    fn interleave_st2(&mut self, rt: u8, bytes: u8, elem: u8) {
        self.read_vector(X0, rt);
        self.read_vector(X1, (rt + 1) & 31);
        if bytes == 16 {
            self.movdqa(X2, X0);
        }
        self.zip_low(elem * 8);
        self.movdqu_store(Ax, 0, X0);
        if bytes == 16 {
            match elem {
                1 => self.punpckhbw(X2, X1),
                2 => self.punpckhwd(X2, X1),
                4 => self.punpckhdq(X2, X1),
                _ => self.punpckhqdq(X2, X1),
            }
            self.movdqu_store(Ax, 16, X2);
        }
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
