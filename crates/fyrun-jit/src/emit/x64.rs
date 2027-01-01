//! Small x64 byte encoder. Operands are destination first. A wide operation
//! selects 64 bits, otherwise the destination is a zero-extending dword.
use fyrun_types::VmmError;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Reg {
    Ax,
    Cx,
    Dx,
    Bx,
    Sp,
    Bp,
    Si,
    Di,
    R8,
    R9,
    R10,
    R11,
    R12,
    R13,
    R14,
    R15,
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Alu {
    Add = 0,
    Or = 1,
    Adc = 2,
    Sbb = 3,
    And = 4,
    Sub = 5,
    Xor = 6,
    Cmp = 7,
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Shift {
    Ror = 1,
    Shl = 4,
    Shr = 5,
    Sar = 7,
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Cc {
    Overflow,
    NoOverflow,
    Below,
    AboveEqual,
    Equal,
    NotEqual,
    BelowEqual,
    Above,
    Sign,
    NotSign,
    Parity,
    NotParity,
    Less,
    GreaterEqual,
    LessEqual,
    Greater,
}

#[derive(Clone, Copy, Default)]
pub struct Rel32(pub(crate) usize);

impl Rel32 {
    pub fn displacement(self, target: usize) -> Result<[u8; 4], VmmError> {
        i32::try_from(target as i128 - self.0 as i128 - 4)
            .map(i32::to_le_bytes)
            .map_err(|_| VmmError::InvalidConfig("x64 jump outside rel32 reach".into()))
    }
}

#[derive(Default)]
pub struct Encoder {
    pub bytes: Vec<u8>,
    pub(crate) regs: crate::regalloc::Registers,
    pub(crate) dynamic_gprs: usize,
    pub(crate) collect_stats: bool,
    pub(crate) prefix: i8,
    pub(crate) hits: i8,
    pub(crate) loop_blocks: i8,
    pub(crate) exits: Vec<crate::exits::DeferredExit>,
    pub(crate) cold_sites: Vec<(Rel32, usize)>,
    pub(crate) ibtc_miss_sites: Vec<Rel32>,
    pub(crate) up_probe_sites: Vec<Rel32>,
    pub(crate) pending: Option<bool>,
    pub(crate) staged: bool,
    /// Established by a successful SP guard on this fall-through path only.
    pub(crate) sp_aligned_16: bool,
    pub(crate) checked_fp: bool,
    pub(crate) checked_fpcr: bool,
    pub(crate) vectors: crate::xmm_cache::Vectors,
    pub(crate) simd: crate::probe::Simd,
    pub(crate) shared_leave: bool,
    pub(crate) leave_sites: Vec<Rel32>,
    pub(crate) pc_leave_sites: Vec<(Rel32, bool)>,
}

impl Encoder {
    fn rex(&mut self, wide: bool, reg: u8, rm: Reg, byte: bool) {
        let prefix = 0x40 | ((wide as u8) << 3) | ((reg >> 3) << 2) | (rm as u8 >> 3);
        if byte || prefix != 0x40 {
            self.bytes.push(prefix);
        }
    }
    fn rr(&mut self, wide: bool, op: &[u8], reg: u8, rm: Reg, byte: bool) {
        self.rex(wide, reg, rm, byte);
        self.bytes.extend(op);
        self.bytes.push(0xc0 | ((reg & 7) << 3) | (rm as u8 & 7));
    }
    pub(crate) fn mem(&mut self, wide: bool, op: &[u8], reg: u8, base: Reg, disp: i32, byte: bool) {
        self.rex(wide, reg, base, byte);
        self.bytes.extend(op);
        let short = i8::try_from(disp).is_ok();
        let low = base as u8 & 7;
        self.bytes
            .push((if short { 0x40 } else { 0x80 }) | ((reg & 7) << 3) | low);
        if low == 4 {
            self.bytes.push(0x24);
        }
        if short {
            self.bytes.push(disp as u8);
        } else {
            self.bytes.extend(disp.to_le_bytes());
        }
    }
    pub fn imm(&mut self, d: Reg, value: u64) {
        let wide = value > u32::MAX as u64;
        self.rex(wide, 0, d, false);
        self.bytes.push(0xb8 + (d as u8 & 7));
        self.bytes
            .extend(&value.to_le_bytes()[..if wide { 8 } else { 4 }]);
    }
    pub fn mov(&mut self, d: Reg, s: Reg, wide: bool) {
        self.rr(wide, &[0x89], s as u8, d, false);
    }
    pub fn lea(&mut self, d: Reg, base: Reg, disp: i32) {
        self.mem(true, &[0x8d], d as u8, base, disp, false);
    }
    /// MOVZX for byte/word, MOVSX or MOVSXD for signed narrow loads.
    pub fn load(&mut self, d: Reg, base: Reg, disp: i32, size: u8, signed: bool) {
        let op: &[u8] = match (size, signed) {
            (1, false) => &[0x0f, 0xb6],
            (2, false) => &[0x0f, 0xb7],
            (1, true) => &[0x0f, 0xbe],
            (2, true) => &[0x0f, 0xbf],
            (4, true) => &[0x63],
            _ => &[0x8b],
        };
        self.mem(size == 8 || signed, op, d as u8, base, disp, false);
    }
    pub fn store(&mut self, base: Reg, disp: i32, s: Reg, size: u8) {
        if size == 2 {
            self.bytes.push(0x66);
        }
        self.mem(
            size == 8,
            &[if size == 1 { 0x88 } else { 0x89 }],
            s as u8,
            base,
            disp,
            size == 1,
        );
    }
    pub(crate) fn cmp_width(&mut self, left: Reg, right: Reg, bytes: u8) {
        if bytes == 2 {
            self.bytes.push(0x66);
        }
        self.rr(
            bytes == 8,
            &[if bytes == 1 { 0x38 } else { 0x39 }],
            right as u8,
            left,
            bytes == 1,
        );
    }

    pub(crate) fn locked_cmpxchg(&mut self, base: Reg, src: Reg, bytes: u8) {
        self.bytes.push(0xf0);
        if bytes == 2 {
            self.bytes.push(0x66);
        }
        self.mem(
            bytes == 8,
            &[0x0f, if bytes == 1 { 0xb0 } else { 0xb1 }],
            src as u8,
            base,
            0,
            bytes == 1,
        );
    }

    pub(crate) fn exchange(&mut self, base: Reg, src: Reg, bytes: u8, add: bool) {
        // Memory XCHG is implicitly locked. XADD needs an explicit LOCK.
        if add {
            self.bytes.push(0xf0);
        }
        if bytes == 2 {
            self.bytes.push(0x66);
        }
        let op: &[u8] = match (add, bytes) {
            (true, 1) => &[0x0f, 0xc0],
            (true, _) => &[0x0f, 0xc1],
            (false, 1) => &[0x86],
            (false, _) => &[0x87],
        };
        self.mem(bytes == 8, op, src as u8, base, 0, bytes == 1);
    }

    pub(crate) fn zero_extend(&mut self, r: Reg, bytes: u8) {
        match bytes {
            1 => self.rr(false, &[0x0f, 0xb6], r as u8, r, true),
            2 => self.rr(false, &[0x0f, 0xb7], r as u8, r, false),
            4 => self.mov(r, r, false),
            8 => {}
            _ => unreachable!(),
        }
    }

    pub(crate) fn locked_cmpxchg16b(&mut self, base: Reg) {
        self.bytes.push(0xf0);
        self.mem(true, &[0x0f, 0xc7], 1, base, 0, false);
    }

    pub fn alu(&mut self, op: Alu, d: Reg, s: Reg, wide: bool) {
        self.rr(wide, &[1 + 8 * op as u8], s as u8, d, false);
    }
    pub(crate) fn alu_mem(&mut self, op: Alu, d: Reg, base: Reg, disp: i32, wide: bool) {
        self.mem(wide, &[3 + 8 * op as u8], d as u8, base, disp, false);
    }
    pub(crate) fn test_al(&mut self, mask: u8) {
        self.bytes.extend([0xa8, mask]);
    }
    pub fn immediate(&mut self, op: Alu, d: Reg, n: i32) {
        self.alu_immediate(op, d, n, true);
    }
    pub(crate) fn alu_immediate(&mut self, op: Alu, d: Reg, n: i32, wide: bool) {
        if let Ok(short) = i8::try_from(n) {
            self.rr(wide, &[0x83], op as u8, d, false);
            self.bytes.push(short as u8);
        } else {
            self.rr(wide, &[0x81], op as u8, d, false);
            self.bytes.extend(n.to_le_bytes());
        }
    }
    pub fn memory_imm(&mut self, op: Alu, base: Reg, disp: i32, n: i8) {
        self.mem(true, &[0x83], op as u8, base, disp, false);
        self.bytes.push(n as u8);
    }
    pub fn memory_imm32(&mut self, op: Alu, base: Reg, disp: i32, n: i8) {
        self.mem(false, &[0x83], op as u8, base, disp, false);
        self.bytes.push(n as u8);
    }
    pub(crate) fn test_zero(&mut self, reg: Reg, wide: bool) {
        self.rr(wide, &[0x85], reg as u8, reg, false);
    }
    pub fn test(&mut self, a: Reg, b: Reg) {
        self.rr(true, &[0x85], b as u8, a, false);
    }
    pub fn shift(&mut self, op: Shift, d: Reg, n: u8, wide: bool) {
        self.rr(wide, &[0xc1], op as u8, d, false);
        self.bytes.push(n);
    }
    pub(crate) fn shift_from(&mut self, op: Shift, dst: Reg, src: Reg, n: u8, wide: bool) {
        if self.simd.bmi2 && matches!(op, Shift::Ror) && src != dst && n != 0 {
            // RORX VEX.LZ.F2.0F3A.W F0 /r ib, inverted R and B.
            let (d, s) = (dst as u8, src as u8);
            self.bytes.extend([
                0xc4,
                0xe3 ^ ((d & 8) << 4) ^ ((s & 8) << 2),
                0x7b | (u8::from(wide) << 7),
                0xf0,
                0xc0 | ((d & 7) << 3) | (s & 7),
                n,
            ]);
            return;
        }
        // A zero shift leaves the upper half unchanged. W writes must clear it.
        if src != dst || (!wide && n == 0) {
            self.mov(dst, src, wide);
        }
        if n != 0 {
            self.shift(op, dst, n, wide);
        }
    }
    pub fn shift_cl(&mut self, op: Shift, d: Reg, wide: bool) {
        self.rr(wide, &[0xd3], op as u8, d, false);
    }
    pub(crate) fn shift_ax_by_cx(&mut self, op: Shift, wide: bool) {
        let pp = match op {
            Shift::Shl => 1,
            Shift::Sar => 2,
            Shift::Shr => 3,
            Shift::Ror => 0,
        };
        if self.simd.bmi2 && pp != 0 {
            // VEX.NDS.0F38 F7 /r, inverted vvvv = !CX, dst = src = AX.
            self.bytes
                .extend([0xc4, 0xe2, (u8::from(wide) << 7) | 0x70 | pp, 0xf7, 0xc0]);
        } else {
            self.shift_cl(op, Reg::Ax, wide);
        }
    }
    pub(crate) fn shrd(&mut self, dst: Reg, src: Reg, n: u8, wide: bool) {
        self.rr(wide, &[0x0f, 0xac], src as u8, dst, false);
        self.bytes.push(n);
    }
    pub(crate) fn bswap(&mut self, r: Reg, wide: bool) {
        self.rex(wide, 0, r, false);
        self.bytes.extend([0x0f, 0xc8 + (r as u8 & 7)]);
    }
    /// CRC32 EAX, CL/CX/ECX or CRC32 RAX, RCX. Even the REX.W form
    /// consumes only EAX as the seed and zero-extends the 32-bit result.
    pub(crate) fn crc32c_ax_cx(&mut self, bytes: u8) {
        debug_assert!(self.simd.sse42 && matches!(bytes, 1 | 2 | 4 | 8));
        if bytes == 2 {
            self.bytes.push(0x66);
        }
        self.bytes.push(0xf2);
        let op = if bytes == 1 { 0xf0 } else { 0xf1 };
        self.rr(bytes == 8, &[0x0f, 0x38, op], Reg::Ax as u8, Reg::Cx, false);
    }
    pub(crate) fn scan_reverse(&mut self, r: Reg, wide: bool) {
        if self.simd.lzcnt {
            self.bytes.push(0xf3);
        }
        self.rr(wide, &[0x0f, 0xbd], r as u8, r, false);
    }
    pub(crate) fn movsxd(&mut self, r: Reg) {
        self.rr(true, &[0x63], r as u8, r, false);
    }
    pub(crate) fn mul_high(&mut self, r: Reg, signed: bool) {
        self.rr(true, &[0xf7], if signed { 5 } else { 4 }, r, false);
    }
    pub(crate) fn cmc(&mut self) {
        self.bytes.push(0xf5);
    }
    /// Dividend in AX, divisor in CX. Exclude both #DE cases before DIV/IDIV.
    pub(crate) fn divide(&mut self, signed: bool, wide: bool) -> Result<(), VmmError> {
        use Reg::*;
        self.rr(wide, &[0x85], Cx as u8, Cx, false);
        let nonzero = self.jump(Some(Cc::NotEqual));
        self.imm(Ax, 0);
        let zero_done = self.jump(None);
        self.patch(nonzero, self.label())?;
        if signed {
            self.rr(wide, &[0x83], Alu::Cmp as u8, Cx, false);
            self.bytes.push(0xff); // CMP (E)CX,-1
            let ordinary = self.jump(Some(Cc::NotEqual));
            self.neg(Ax, wide);
            let neg_done = self.jump(None);
            self.patch(ordinary, self.label())?;
            self.rex(wide, 0, Ax, false);
            self.bytes.push(0x99); // CDQ/CQO
            self.rr(wide, &[0xf7], 7, Cx, false);
            self.patch(neg_done, self.label())?;
        } else {
            self.alu(Alu::Xor, Dx, Dx, false);
            self.rr(wide, &[0xf7], 6, Cx, false);
        }
        self.patch(zero_done, self.label())
    }
    pub fn imul(&mut self, d: Reg, s: Reg, wide: bool) {
        self.rr(wide, &[0x0f, 0xaf], d as u8, s, false);
    }
    pub fn imul_imm32(&mut self, dst: Reg, src: Reg, imm: i32) {
        self.rr(false, &[0x69], dst as u8, src, false);
        self.bytes.extend(imm.to_le_bytes());
    }
    pub fn mul(&mut self, s: Reg, wide: bool) {
        self.rr(wide, &[0xf7], 4, s, false);
    }
    pub fn not(&mut self, d: Reg, wide: bool) {
        self.rr(wide, &[0xf7], 2, d, false);
    }
    pub fn neg(&mut self, d: Reg, wide: bool) {
        self.rr(wide, &[0xf7], 3, d, false);
    }
    pub fn cmov(&mut self, cc: Cc, d: Reg, s: Reg, wide: bool) {
        self.rr(wide, &[0x0f, 0x40 + cc as u8], d as u8, s, false);
    }
    pub fn set(&mut self, cc: Cc, d: Reg) {
        self.rr(false, &[0x0f, 0x90 + cc as u8], 0, d, true);
    }
    pub(crate) fn set_mem(&mut self, cc: Cc, base: Reg, disp: i32) {
        self.mem(false, &[0x0f, 0x90 + cc as u8], 0, base, disp, false);
    }
    pub fn push(&mut self, r: Reg) {
        self.rex(false, 0, r, false);
        self.bytes.push(0x50 + (r as u8 & 7));
    }
    pub fn pop(&mut self, r: Reg) {
        self.rex(false, 0, r, false);
        self.bytes.push(0x58 + (r as u8 & 7));
    }
    pub fn call(&mut self, r: Reg) {
        debug_assert!(self.volatile_gprs_empty());
        self.sp_aligned_16 = false;
        self.rr(false, &[0xff], 2, r, false);
    }
    pub fn jmp_reg(&mut self, r: Reg) {
        self.rr(false, &[0xff], 4, r, false);
    }
    pub fn ret(&mut self) {
        self.bytes.push(0xc3);
    }
    pub fn label(&self) -> usize {
        self.bytes.len()
    }
    pub fn jump(&mut self, cc: Option<Cc>) -> Rel32 {
        match cc {
            Some(c) => self.bytes.extend([0x0f, 0x80 + c as u8]),
            None => self.bytes.push(0xe9),
        }
        let at = Rel32(self.label());
        self.bytes.extend([0; 4]);
        at
    }
    pub(crate) fn ibtc_miss(&mut self, cc: Cc) {
        let site = self.jump(Some(cc));
        self.ibtc_miss_sites.push(site);
    }

    // After writeback only the permanent pins, context and budget are live.
    // Pass PC in AX as on an IBTC miss, and the optional retry token in DX.
    pub(crate) fn jump_shared_leave(&mut self, pc: u64, retry: Option<u32>) {
        self.imm(Reg::Ax, pc);
        if let Some(word) = retry {
            self.imm(Reg::Dx, u64::from(word) + 1);
        }
        let site = self.jump(None);
        self.pc_leave_sites.push((site, retry.is_some()));
    }

    // Only rel32 branches may target a separately placed exit.
    pub(crate) fn cold_target(&mut self, site: Rel32) {
        self.cold_sites.push((site, self.label()));
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn relocate(
        &mut self,
        hot_len: usize,
        hot_start: usize,
        cold_start: usize,
        leave: usize,
        pc_leave: usize,
        retry_leave: usize,
        up_probe: usize,
    ) -> Result<(), VmmError> {
        let total = self.bytes.len();
        let address = |offset: usize| {
            if offset < hot_len {
                hot_start + offset
            } else {
                cold_start + (offset - hot_len)
            }
        };
        let mut relocate = |site: Rel32, target| -> Result<(), VmmError> {
            let section_end = if site.0 < hot_len { hot_len } else { total };
            if section_end.saturating_sub(site.0) < 4 {
                return Err(VmmError::InvalidConfig("invalid JIT rel32 site".into()));
            }
            let delta = Rel32(address(site.0)).displacement(target)?;
            self.bytes[site.0..site.0 + 4].copy_from_slice(&delta);
            Ok(())
        };
        for &(site, target) in &self.cold_sites {
            // Deferred TLB probes also branch cold-to-cold on a miss
            // and cold-to-hot on a hit. Hot-local edges are patched inline.
            if target >= total || (site.0 < hot_len && target < hot_len) {
                return Err(VmmError::InvalidConfig("invalid JIT cold edge".into()));
            }
            relocate(site, address(target))?;
        }
        for &site in &self.leave_sites {
            relocate(site, leave)?;
        }
        for &(site, retry) in &self.pc_leave_sites {
            relocate(site, if retry { retry_leave } else { pc_leave })?;
        }
        for &site in &self.ibtc_miss_sites {
            relocate(site, pc_leave)?;
        }
        for &site in &self.up_probe_sites {
            relocate(site, up_probe)?;
        }
        Ok(())
    }

    pub fn patch(&mut self, at: Rel32, label: usize) -> Result<(), VmmError> {
        let delta = at.displacement(label)?;
        self.bytes
            .get_mut(at.0..at.0 + 4)
            .ok_or_else(|| VmmError::InvalidConfig("invalid x64 patch".into()))?
            .copy_from_slice(&delta);
        Ok(())
    }
}

/// Inspect the actual unlinked code for a baseline 4 KiB guest block.
/// The returned bytes contain no executable mapping or live host addresses.
#[doc(hidden)]
pub fn inspect_block(words: &[u32], smp: bool) -> Result<Vec<u8>, VmmError> {
    if words.len() > 64 {
        return Err(VmmError::InvalidConfig("oversized diagnostic block".into()));
    }
    let layout = crate::tlb::Layout::new(&fyrun_arm64::CpuState::default(), 256);
    Ok(crate::compile::compile(
        0,
        words,
        layout,
        fyrun_arm64::PauthPolicy::NullCompat,
        smp,
        Default::default(),
    )?
    .code
    .bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imul_imm32_encoding_matches_x64_opcode_69() {
        let mut enc = Encoder::default();
        enc.imul_imm32(Reg::Dx, Reg::Dx, 0x9e37_79b1u32 as i32);
        assert_eq!(enc.bytes, [0x69, 0xd2, 0xb1, 0x79, 0x37, 0x9e]);

        enc.bytes.clear();
        enc.imul_imm32(Reg::R9, Reg::R11, 0x1234_5678);
        assert_eq!(enc.bytes, [0x45, 0x69, 0xcb, 0x78, 0x56, 0x34, 0x12]);
    }

    #[test]
    fn rorx_register_extensions_and_legacy_fallback() {
        use Reg::{Cx, Dx, R8, R9};
        // Independent byte fixtures for low/high destination and source.
        // Force both feature paths without executing host-specific code.
        let cases = [
            (
                Cx,
                Dx,
                0xe3,
                0xca,
                &[0x89, 0xd1, 0xc1, 0xc9, 11][..],
                &[0x48, 0x89, 0xd1, 0x48, 0xc1, 0xc9, 11],
            ),
            (
                Cx,
                R9,
                0xc3,
                0xc9,
                &[0x44, 0x89, 0xc9, 0xc1, 0xc9, 11],
                &[0x4c, 0x89, 0xc9, 0x48, 0xc1, 0xc9, 11],
            ),
            (
                R8,
                Dx,
                0x63,
                0xc2,
                &[0x41, 0x89, 0xd0, 0x41, 0xc1, 0xc8, 11],
                &[0x49, 0x89, 0xd0, 0x49, 0xc1, 0xc8, 11],
            ),
            (
                R8,
                R9,
                0x43,
                0xc1,
                &[0x45, 0x89, 0xc8, 0x41, 0xc1, 0xc8, 11],
                &[0x4d, 0x89, 0xc8, 0x49, 0xc1, 0xc8, 11],
            ),
        ];
        for (dst, src, vex, modrm, fallback32, fallback64) in cases {
            for (wide, prefix, fallback) in [(false, 0x7b, fallback32), (true, 0xfb, fallback64)] {
                let mut enc = Encoder::default();
                enc.simd.bmi2 = true;
                enc.shift_from(Shift::Ror, dst, src, 11, wide);
                assert_eq!(enc.bytes, [0xc4, vex, prefix, 0xf0, modrm, 11]);
                enc.bytes.clear();
                enc.simd.bmi2 = false;
                enc.shift_from(Shift::Ror, dst, src, 11, wide);
                assert_eq!(enc.bytes, fallback);
            }
        }
    }

    #[test]
    fn integer_feature_ceiling() {
        use crate::probe::Simd;
        use fyrun_types::HostSimdCap;
        for cap in [HostSimdCap::Sse2, HostSimdCap::Auto] {
            let mut code = Encoder {
                simd: Simd::detect(cap),
                ..Default::default()
            };
            let auto = cap == HostSimdCap::Auto;
            assert_eq!(code.simd.aes, auto && is_x86_feature_detected!("aes"));
            assert_eq!(code.simd.sha, auto && is_x86_feature_detected!("sha"));
            assert_eq!(code.simd.sse41, auto && is_x86_feature_detected!("sse4.1"));
            assert_eq!(
                code.simd.pclmulqdq,
                auto && is_x86_feature_detected!("pclmulqdq")
            );
            code.shift_ax_by_cx(Shift::Shl, true);
            assert_eq!(
                code.bytes[0] == 0xc4,
                auto && is_x86_feature_detected!("bmi2")
            );
            code.bytes.clear();
            code.shift_ax_by_cx(Shift::Ror, true);
            assert_eq!(code.bytes, [0x48, 0xd3, 0xc8]);
            code.bytes.clear();
            code.scan_reverse(Reg::Ax, true);
            assert_eq!(
                code.bytes[0] == 0xf3,
                auto && is_x86_feature_detected!("lzcnt")
            );
        }
    }

    #[test]
    fn tso_dmb_elides_mfence_for_ld_st_and_smp_wfe_yield_emit_pause() -> Result<(), VmmError> {
        let mfences = |words: &[u32], smp: bool| -> Result<usize, VmmError> {
            Ok(inspect_block(words, smp)?
                .windows(3)
                .filter(|w| *w == [0x0f, 0xae, 0xf0])
                .count())
        };
        assert_eq!(
            mfences(&[0xd503_39bf, 0xd503_3abf, 0xd503_3dbf, 0xd503_3ebf], true)?,
            0
        );
        assert_eq!(mfences(&[0xd503_3bbf, 0xd503_3fbf, 0xd503_3b9f], true)?, 3);
        let pauses = |smp: bool| -> Result<usize, VmmError> {
            Ok(inspect_block(&[0xd503_205f, 0xd503_203f], smp)?
                .windows(2)
                .filter(|w| *w == [0xf3, 0x90])
                .count())
        };
        assert_eq!((pauses(false)?, pauses(true)?), (0, 2));
        Ok(())
    }
}
