//! SSE2 and VEX encoders. The vector cache uses X3..15 for full-width operands.
use super::x64::{Encoder, Reg};

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Xmm {
    X0 = 0,
    X1 = 1,
    X2 = 2,
    X3 = 3,
    X4 = 4,
    X5 = 5,
    X6,
    X7,
    X8,
    X9,
    X10,
    X11,
    X12,
    X13,
    X14,
    X15,
}

impl Encoder {
    fn xmm_mem(&mut self, prefix: u8, op: u8, xmm: Xmm, base: Reg, disp: i32) {
        self.bytes.push(prefix);
        self.mem(false, &[0x0f, op], xmm as u8, base, disp, false);
    }

    pub(crate) fn simd_rr(&mut self, prefix: u8, wide: bool, op: &[u8], reg: u8, rm: u8) {
        if prefix != 0 {
            self.bytes.push(prefix);
        }
        let rex = 0x40 | (u8::from(wide) << 3) | ((reg >> 3) << 2) | (rm >> 3);
        if rex != 0x40 {
            self.bytes.push(rex);
        }
        self.bytes.extend(op);
        self.bytes.push(0xc0 | ((reg & 7) << 3) | (rm & 7));
    }

    fn xmm_rr(&mut self, prefix: u8, op: u8, dst: Xmm, src: Xmm) {
        self.simd_rr(prefix, false, &[0x0f, op], dst as u8, src as u8);
    }

    fn xmm_imm_op(&mut self, op: u8, ext: u8, dst: Xmm, imm: u8) {
        self.simd_rr(0x66, false, &[0x0f, op], ext, dst as u8);
        self.bytes.push(imm);
    }

    /// `MOVDQU dst, [base + disp]`
    pub fn movdqu_load(&mut self, dst: Xmm, base: Reg, disp: i32) {
        self.xmm_mem(0xf3, 0x6f, dst, base, disp);
    }

    /// `MOVDQU [base + disp], src`
    pub fn movdqu_store(&mut self, base: Reg, disp: i32, src: Xmm) {
        self.xmm_mem(0xf3, 0x7f, src, base, disp);
    }

    /// `MOVDQA dst, src`
    pub fn movdqa(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0x6f, dst, src);
    }

    /// `MOVQ dst, [base + disp]` (loads low 64 bits, zeroes upper 64 bits).
    pub fn movq_load(&mut self, dst: Xmm, base: Reg, disp: i32) {
        self.xmm_mem(0xf3, 0x7e, dst, base, disp);
    }

    pub(crate) fn movq_store(&mut self, base: Reg, disp: i32, src: Xmm) {
        self.xmm_mem(0x66, 0xd6, src, base, disp);
    }

    /// MOVLPD/MOVHPD transfer one qword without touching the other lane.
    pub(crate) fn mov_qword_lane(&mut self, xmm: Xmm, base: Reg, high: bool, load: bool) {
        let op = if high { 0x16 } else { 0x12 };
        self.xmm_mem(0x66, op + u8::from(!load), xmm, base, 0);
    }

    /// `MOVQ dst, src` (64-bit GPR -> XMM, zero-extending upper 64 bits).
    pub fn movq_to_xmm(&mut self, dst: Xmm, src: Reg) {
        self.simd_rr(0x66, true, &[0x0f, 0x6e], dst as u8, src as u8);
    }

    /// `MOVD dst, src` (32-bit GPR -> XMM, zero-extending upper 96 bits).
    pub fn movd_to_xmm(&mut self, dst: Xmm, src: Reg) {
        self.simd_rr(0x66, false, &[0x0f, 0x6e], dst as u8, src as u8);
    }

    /// `MOVQ dst, src` (low 64 bits of XMM -> 64-bit GPR).
    pub fn movq_from_xmm(&mut self, dst: Reg, src: Xmm) {
        self.simd_rr(0x66, true, &[0x0f, 0x7e], src as u8, dst as u8);
    }

    /// `MOVD dst, src` (low 32 bits of XMM -> 32-bit GPR, zero-extending).
    pub fn movd_from_xmm(&mut self, dst: Reg, src: Xmm) {
        self.simd_rr(0x66, false, &[0x0f, 0x7e], src as u8, dst as u8);
    }

    pub fn padd(&mut self, bits: u8, dst: Xmm, src: Xmm) {
        let op = match bits {
            8 => 0xfc,
            16 => 0xfd,
            32 => 0xfe,
            _ => 0xd4,
        };
        self.xmm_rr(0x66, op, dst, src);
    }

    pub fn psub(&mut self, bits: u8, dst: Xmm, src: Xmm) {
        let op = match bits {
            8 => 0xf8,
            16 => 0xf9,
            32 => 0xfa,
            _ => 0xfb,
        };
        self.xmm_rr(0x66, op, dst, src);
    }

    pub fn pand(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xdb, dst, src);
    }

    /// `PANDN dst, src`: `dst = (!dst) & src`.
    pub fn pandn(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xdf, dst, src);
    }

    pub fn por(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xeb, dst, src);
    }

    pub fn pxor(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xef, dst, src);
    }

    pub(crate) fn pack_signed(&mut self, bits: u8, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, if bits == 8 { 0x63 } else { 0x6b }, dst, src);
    }

    pub fn pmullw(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xd5, dst, src);
    }

    pub(crate) fn pmulhw(&mut self, dst: Xmm, src: Xmm, signed: bool) {
        self.xmm_rr(0x66, if signed { 0xe5 } else { 0xe4 }, dst, src);
    }

    pub(crate) fn pmuldq(&mut self, dst: Xmm, src: Xmm) {
        debug_assert!(self.simd.sse41);
        self.simd_rr(0x66, false, &[0x0f, 0x38, 0x28], dst as u8, src as u8);
    }

    pub fn pmuludq(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xf4, dst, src);
    }

    pub fn pshufd(&mut self, dst: Xmm, src: Xmm, imm: u8) {
        self.xmm_rr(0x66, 0x70, dst, src);
        self.bytes.push(imm);
    }

    pub(crate) fn movss(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0xf3, 0x10, dst, src);
    }

    pub(crate) fn movsd(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0xf2, 0x10, dst, src);
    }

    pub(crate) fn shufpd(&mut self, dst: Xmm, src: Xmm, imm: u8) {
        self.xmm_rr(0x66, 0xc6, dst, src);
        self.bytes.push(imm);
    }

    pub(crate) fn pextrw(&mut self, dst: Reg, src: Xmm, imm: u8) {
        self.simd_rr(0x66, false, &[0x0f, 0xc5], dst as u8, src as u8);
        self.bytes.push(imm);
    }

    pub(crate) fn pinsrw(&mut self, dst: Xmm, src: Reg, imm: u8) {
        self.simd_rr(0x66, false, &[0x0f, 0xc4], dst as u8, src as u8);
        self.bytes.push(imm);
    }

    pub(crate) fn pextrb_sse41(&mut self, dst: Reg, src: Xmm, imm: u8) {
        debug_assert!(self.simd.sse41);
        self.simd_rr(0x66, false, &[0x0f, 0x3a, 0x14], src as u8, dst as u8);
        self.bytes.push(imm);
    }

    pub(crate) fn pinsrb_sse41(&mut self, dst: Xmm, src: Reg, imm: u8) {
        debug_assert!(self.simd.sse41);
        self.simd_rr(0x66, false, &[0x0f, 0x3a, 0x20], dst as u8, src as u8);
        self.bytes.push(imm);
    }

    pub(crate) fn insertps_sse41(&mut self, dst: Xmm, src: Xmm, imm: u8) {
        debug_assert!(self.simd.sse41);
        self.simd_rr(0x66, false, &[0x0f, 0x3a, 0x21], dst as u8, src as u8);
        self.bytes.push(imm);
    }

    pub fn punpcklbw(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0x60, dst, src);
    }

    pub(crate) fn punpckhbw(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0x68, dst, src);
    }

    pub fn punpcklwd(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0x61, dst, src);
    }

    pub(crate) fn punpckhwd(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0x69, dst, src);
    }

    pub fn punpckldq(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0x62, dst, src);
    }

    pub(crate) fn punpckhdq(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0x6a, dst, src);
    }

    pub(crate) fn shufps(&mut self, dst: Xmm, src: Xmm, imm: u8) {
        self.simd_rr(0, false, &[0x0f, 0xc6], dst as u8, src as u8);
        self.bytes.push(imm);
    }

    pub(crate) fn punpckhqdq(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0x6d, dst, src);
    }

    pub fn punpcklqdq(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0x6c, dst, src);
    }

    pub fn psll_imm(&mut self, bits: u8, dst: Xmm, shift: u8) {
        let op = match bits {
            16 => 0x71,
            32 => 0x72,
            _ => 0x73,
        };
        self.xmm_imm_op(op, 6, dst, shift);
    }

    pub fn psrl_imm(&mut self, bits: u8, dst: Xmm, shift: u8) {
        let op = match bits {
            16 => 0x71,
            32 => 0x72,
            _ => 0x73,
        };
        self.xmm_imm_op(op, 2, dst, shift);
    }

    pub fn psra_imm(&mut self, bits: u8, dst: Xmm, shift: u8) {
        let op = if bits == 16 { 0x71 } else { 0x72 };
        self.xmm_imm_op(op, 4, dst, shift);
    }

    pub fn pslldq(&mut self, dst: Xmm, bytes: u8) {
        self.xmm_imm_op(0x73, 7, dst, bytes);
    }

    pub fn psrldq(&mut self, dst: Xmm, bytes: u8) {
        self.xmm_imm_op(0x73, 3, dst, bytes);
    }

    /// `ZERO_UPPER`: keeps low 64 bits and clears bits `127:64` using `MOVQ dst, dst`.
    pub fn zero_upper_xmm(&mut self, dst: Xmm) {
        self.xmm_rr(0xf3, 0x7e, dst, dst);
    }

    /// VEX.128.66.0F. Use VEX3 when the r/m operand needs B.
    fn vex_128(&mut self, op: u8, dst: Xmm, src1: Xmm, src2: Xmm) {
        let vvvv = (!(src1 as u8)) & 0x0f;
        let r = (!(dst as u8) & 8) << 4;
        if (src2 as u8) < 8 {
            self.bytes.extend([0xc5, r | (vvvv << 3) | 1]);
        } else {
            self.bytes.extend([0xc4, r | 0x41, (vvvv << 3) | 1]);
        }
        self.bytes
            .extend([op, 0xc0 | ((dst as u8 & 7) << 3) | (src2 as u8 & 7)]);
    }

    pub fn vpadd(&mut self, bits: u8, dst: Xmm, src1: Xmm, src2: Xmm) {
        let op = match bits {
            8 => 0xfc,
            16 => 0xfd,
            32 => 0xfe,
            _ => 0xd4,
        };
        self.vex_128(op, dst, src1, src2);
    }

    pub fn vpsub(&mut self, bits: u8, dst: Xmm, src1: Xmm, src2: Xmm) {
        let op = match bits {
            8 => 0xf8,
            16 => 0xf9,
            32 => 0xfa,
            _ => 0xfb,
        };
        self.vex_128(op, dst, src1, src2);
    }

    pub fn vpand(&mut self, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex_128(0xdb, dst, src1, src2);
    }

    pub fn vpandn(&mut self, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex_128(0xdf, dst, src1, src2);
    }

    pub fn vpor(&mut self, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex_128(0xeb, dst, src1, src2);
    }

    pub fn vpxor(&mut self, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex_128(0xef, dst, src1, src2);
    }

    pub fn pcmpeq(&mut self, bits: u8, dst: Xmm, src: Xmm) {
        let op = match bits {
            8 => 0x74,
            16 => 0x75,
            _ => 0x76,
        };
        self.xmm_rr(0x66, op, dst, src);
    }

    pub fn pcmpgt(&mut self, bits: u8, dst: Xmm, src: Xmm) {
        let op = match bits {
            8 => 0x64,
            16 => 0x65,
            _ => 0x66,
        };
        self.xmm_rr(0x66, op, dst, src);
    }

    pub fn pminub(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xda, dst, src);
    }

    pub fn pmaxub(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xde, dst, src);
    }

    pub fn pminsw(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xea, dst, src);
    }

    pub fn pmaxsw(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xee, dst, src);
    }

    /// SSE4.1 adds PMIN{SB,SD,UW,UD} and PMAX in the same order.
    pub(crate) fn pminmax_sse41(&mut self, bits: u8, signed: bool, min: bool, dst: Xmm, src: Xmm) {
        debug_assert!(self.simd.sse41);
        let op = match (bits, signed) {
            (8, true) => 0x38,
            (32, true) => 0x39,
            (16, false) => 0x3a,
            (32, false) => 0x3b,
            _ => unreachable!("SSE2 handles unsigned bytes and signed words"),
        };
        self.simd_rr(
            0x66,
            false,
            &[0x0f, 0x38, op + 4 * u8::from(!min)],
            dst as u8,
            src as u8,
        );
    }

    /// SSSE3, dispatched only after a host feature check.
    pub(crate) fn pshufb(&mut self, dst: Xmm, src: Xmm) {
        self.simd_rr(0x66, false, &[0x0f, 0x38, 0x00], dst as u8, src as u8);
    }

    /// SSE4.1 `PEXTRD dst, src, lane`.
    pub(crate) fn pextrd(&mut self, dst: Reg, src: Xmm, lane: u8) {
        debug_assert!(self.simd.sse41);
        self.simd_rr(0x66, false, &[0x0f, 0x3a, 0x16], src as u8, dst as u8);
        self.bytes.push(lane);
    }

    /// SSE4.1 `PINSRD dst, src, lane`.
    pub(crate) fn pinsrd(&mut self, dst: Xmm, src: Reg, lane: u8) {
        debug_assert!(self.simd.sse41);
        self.simd_rr(0x66, false, &[0x0f, 0x3a, 0x22], dst as u8, src as u8);
        self.bytes.push(lane);
    }
    pub(crate) fn pmovmskb(&mut self, dst: Reg, src: Xmm) {
        self.simd_rr(0x66, false, &[0x0f, 0xd7], dst as u8, src as u8);
    }

    pub fn paddusb(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xdc, dst, src);
    }

    pub fn paddusw(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xdd, dst, src);
    }

    pub fn psubusb(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xd8, dst, src);
    }

    pub fn psubusw(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xd9, dst, src);
    }

    pub fn paddsb(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xec, dst, src);
    }

    pub fn paddsw(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xed, dst, src);
    }

    pub fn psubsb(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xe8, dst, src);
    }

    pub fn psubsw(&mut self, dst: Xmm, src: Xmm) {
        self.xmm_rr(0x66, 0xe9, dst, src);
    }

    /// Pure SSE2 32-bit lane multiply (`PMULLD` equivalent) using `XMM2` and `XMM3` as scratch.
    pub fn pmulld_sse2(&mut self, dst: Xmm, src: Xmm) {
        self.movdqa(Xmm::X2, dst);
        self.movdqa(Xmm::X3, src);
        self.pmuludq(dst, src);
        self.pshufd(Xmm::X2, Xmm::X2, 0xf5);
        self.pshufd(Xmm::X3, Xmm::X3, 0xf5);
        self.pmuludq(Xmm::X2, Xmm::X3);
        self.pshufd(dst, dst, 0xd8);
        self.pshufd(Xmm::X2, Xmm::X2, 0xd8);
        self.punpckldq(dst, Xmm::X2);
    }

    /// Broadcasts `src` GPR (`bits` = 8, 16, 32, or 64) across `dst` XMM register.
    pub fn splat_gpr(&mut self, dst: Xmm, src: Reg, bits: u8) {
        match bits {
            64 => {
                self.movq_to_xmm(dst, src);
                self.punpcklqdq(dst, dst);
            }
            32 => {
                self.movd_to_xmm(dst, src);
                self.pshufd(dst, dst, 0);
            }
            16 => {
                self.movd_to_xmm(dst, src);
                self.punpcklwd(dst, dst);
                self.pshufd(dst, dst, 0);
            }
            _ => {
                self.movd_to_xmm(dst, src);
                self.punpcklbw(dst, dst);
                self.punpcklwd(dst, dst);
                self.pshufd(dst, dst, 0);
            }
        }
    }
}
