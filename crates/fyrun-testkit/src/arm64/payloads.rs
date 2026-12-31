//! Pure-Rust AArch64 bare-metal ARM64 Linux-Image payload builder for QEMU `-M virt`.
//!
//! Emits deterministic AArch64 machine code targeting EL1 (MMU off, PSCI HVC conduit, PL011 UART
//! at `0x0900_0000`, RAM at `0x4000_0000`) with exact known guest instruction counts for
//! TCG profiling (`cold_exit`, `alu_branch`, `mem_tlb_walk` 4K/16K, `neon_simd`, `pauth_loop`).

use serde::{Deserialize, Serialize};

/// QEMU `virt` PL011 UART0 base address.
pub const VIRT_PL011_UART_BASE: u64 = 0x0900_0000;
/// QEMU `virt` guest RAM base address.
pub const VIRT_RAM_BASE: u64 = 0x4000_0000;
/// Scratch RAM base used for strided memory/SoftTLB walk benchmarks (`+32 MiB` into RAM).
pub const VIRT_WALK_BUFFER_BASE: u64 = 0x4200_0000;
/// Stack pointer base inside guest RAM (`+16 MiB` into RAM).
pub const VIRT_STACK_BASE: u64 = 0x4100_0000;
/// ARM64 Linux Image header magic (`"ARM\x64"` little-endian).
pub const ARM64_IMAGE_MAGIC: u32 = 0x644D_5241;
/// PSCI v0.2 `SYSTEM_OFF` function ID invoked over `hvc #0`.
pub const PSCI_SYSTEM_OFF: u32 = 0x8400_0008;

/// Catalog of bare-metal AArch64 microbenchmarks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Arm64WorkloadKind {
    ColdExit,
    AluBranch,
    MemTlbWalk4k,
    MemTlbWalk16k,
    NeonSimd,
    PauthLoop,
}

impl Arm64WorkloadKind {
    /// Returns a stable identifier suitable for file names and JSON keys.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ColdExit => "cold_exit",
            Self::AluBranch => "alu_branch",
            Self::MemTlbWalk4k => "mem_tlb_walk_4k",
            Self::MemTlbWalk16k => "mem_tlb_walk_16k",
            Self::NeonSimd => "neon_simd",
            Self::PauthLoop => "pauth_loop",
        }
    }

    /// Exact PL011 output for the selected E002 signing policy, including the final LF.
    pub(super) fn uart_line(self, null_compat: bool) -> String {
        match self {
            Self::PauthLoop if null_compat => "PAUTH:N\n".into(),
            Self::PauthLoop => "PAUTH:S\n".into(),
            _ => format!("{}\n", self.expected_marker()),
        }
    }

    /// Returns the expected ASCII marker prefix printed to PL011 UART before `SYSTEM_OFF`.
    pub const fn expected_marker(self) -> &'static str {
        match self {
            Self::ColdExit => "COLD",
            Self::AluBranch => "ALU",
            Self::MemTlbWalk4k => "TLB4K",
            Self::MemTlbWalk16k => "TLB16K",
            Self::NeonSimd => "NEON",
            Self::PauthLoop => "PAUTH:",
        }
    }
}

/// Built AArch64 bootable kernel image and exact instruction accounting metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltPayload {
    pub kind: Arm64WorkloadKind,
    pub iterations: u64,
    pub guest_insns: u64,
    pub memory_ops: u64,
    pub pauth_ops: u64,
    pub bytes: Vec<u8>,
}

/// Default iteration counts calibrated for high-SNR steady-state TCG runs on x86-64 hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadScale {
    pub alu_iters: u64,
    pub mem_walk_outer_iters: u64,
    pub neon_iters: u64,
    pub pauth_iters: u64,
}

impl Default for PayloadScale {
    fn default() -> Self {
        Self {
            // 150M * 10 insns = 1.5B ALU/branch guest insns (~300-400 ms steady-state on TCG)
            alu_iters: 150_000_000,
            // 60k * (256 * 6 + 4) = 92.4M guest insns (30.72M loads+stores across 256 pages)
            mem_walk_outer_iters: 60_000,
            // 100M * 10 insns = 1.0B NEON/ASIMD guest insns (~250-350 ms steady-state on TCG)
            neon_iters: 100_000_000,
            // 1.5M * 10 insns = 15M guest insns (12M PACIASP/AUTIASP ops)
            pauth_iters: 1_500_000,
        }
    }
}

/// Minimal pure-Rust AArch64 instruction emitter.
pub(super) struct A64Asm {
    insns: Vec<u32>,
}

impl A64Asm {
    pub(super) fn new() -> Self {
        Self { insns: Vec::new() }
    }
    pub(super) fn pc(&self) -> usize {
        self.insns.len()
    }
    pub(super) fn emit(&mut self, word: u32) {
        self.insns.push(word);
    }
    pub(super) fn movz_x(&mut self, rd: u32, imm16: u16, hw: u32) {
        self.emit(0xD280_0000 | ((hw & 3) << 21) | (u32::from(imm16) << 5) | (rd & 31));
    }
    fn movk_x(&mut self, rd: u32, imm16: u16, hw: u32) {
        self.emit(0xF280_0000 | ((hw & 3) << 21) | (u32::from(imm16) << 5) | (rd & 31));
    }
    fn movz_w(&mut self, rd: u32, imm16: u16, hw: u32) {
        self.emit(0x5280_0000 | ((hw & 3) << 21) | (u32::from(imm16) << 5) | (rd & 31));
    }
    fn movk_w(&mut self, rd: u32, imm16: u16, hw: u32) {
        self.emit(0x7280_0000 | ((hw & 3) << 21) | (u32::from(imm16) << 5) | (rd & 31));
    }
    pub(super) fn load_u64(&mut self, rd: u32, val: u64) {
        self.movz_x(rd, (val & 0xFFFF) as u16, 0);
        for hw in 1..4u32 {
            let chunk = ((val >> (hw * 16)) & 0xFFFF) as u16;
            if chunk != 0 {
                self.movk_x(rd, chunk, hw);
            }
        }
    }
    pub(super) fn add_imm_x(&mut self, rd: u32, rn: u32, imm12: u16) {
        self.emit(0x9100_0000 | ((u32::from(imm12) & 0xFFF) << 10) | ((rn & 31) << 5) | (rd & 31));
    }
    pub(super) fn subs_imm_x(&mut self, rd: u32, rn: u32, imm12: u16) {
        self.emit(0xF100_0000 | ((u32::from(imm12) & 0xFFF) << 10) | ((rn & 31) << 5) | (rd & 31));
    }
    pub(super) fn add_x(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x8B00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }
    fn sub_x(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0xCB00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }
    pub(super) fn subs_x(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0xEB00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }
    pub(super) fn orr_x(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0xAA00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }
    pub(super) fn eor_x(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0xCA00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }
    pub(super) fn ldr_x(&mut self, rt: u32, rn: u32) {
        self.emit(0xF940_0000 | ((rn & 31) << 5) | (rt & 31));
    }
    pub(super) fn str_x(&mut self, rt: u32, rn: u32) {
        self.emit(0xF900_0000 | ((rn & 31) << 5) | (rt & 31));
    }
    pub(super) fn str_w(&mut self, rt: u32, rn: u32) {
        self.emit(0xB900_0000 | ((rn & 31) << 5) | (rt & 31));
    }
    pub(super) fn b_rel(&mut self, insn_offset: i32) {
        self.emit(0x1400_0000 | ((insn_offset as u32) & 0x03FF_FFFF));
    }
    pub(super) fn b_cond(&mut self, cond: u32, insn_offset: i32) {
        self.emit(0x5400_0000 | (((insn_offset as u32) & 0x7_FFFF) << 5) | (cond & 0xF));
    }
    pub(super) fn dup_4s(&mut self, vd: u32, wn: u32) {
        self.emit(0x4E04_0C00 | ((wn & 31) << 5) | (vd & 31));
    }
    pub(super) fn add_4s(&mut self, vd: u32, vn: u32, vm: u32) {
        self.emit(0x4EA0_8400 | ((vm & 31) << 16) | ((vn & 31) << 5) | (vd & 31));
    }
    fn eor_16b(&mut self, vd: u32, vn: u32, vm: u32) {
        self.emit(0x6E20_1C00 | ((vm & 31) << 16) | ((vn & 31) << 5) | (vd & 31));
    }
    pub(super) fn umov_w_s0(&mut self, wd: u32, vn: u32) {
        self.emit(0x0E04_3C00 | ((vn & 31) << 5) | (wd & 31));
    }
    pub(super) fn emit_uart_init(&mut self) {
        self.movz_x(19, 0x0900, 1);
    }
    pub(super) fn emit_uart_str(&mut self, text: &str) {
        for byte in text.bytes() {
            self.movz_w(20, u16::from(byte), 0);
            self.str_w(20, 19);
        }
    }
    pub(super) fn emit_psci_system_off(&mut self) {
        self.movz_w(0, (PSCI_SYSTEM_OFF & 0xFFFF) as u16, 0);
        self.movk_w(0, (PSCI_SYSTEM_OFF >> 16) as u16, 1);
        self.emit(0xD400_0002); // hvc #0
        self.b_rel(0); // b .
    }

    pub(super) fn into_linux_image(self) -> Vec<u8> {
        let code_bytes = self.insns.len() * 4;
        let image_size = ((64 + code_bytes + 0xFFF) & !0xFFF) as u64;
        let mut buf = Vec::with_capacity(64 + code_bytes);
        // 64-byte ARM64 Linux Image header
        buf.extend_from_slice(&0x1400_0010u32.to_le_bytes()); // code0: b +64
        buf.extend_from_slice(&0xD503_201Fu32.to_le_bytes()); // code1: nop
        buf.extend_from_slice(&0x0008_0000u64.to_le_bytes()); // text_offset
        buf.extend_from_slice(&image_size.to_le_bytes()); // image_size
        buf.extend_from_slice(&0u64.to_le_bytes()); // flags
        buf.extend_from_slice(&0u64.to_le_bytes()); // res2
        buf.extend_from_slice(&0u64.to_le_bytes()); // res3
        buf.extend_from_slice(&0u64.to_le_bytes()); // res4
        buf.extend_from_slice(&ARM64_IMAGE_MAGIC.to_le_bytes()); // magic "ARM\x64"
        buf.extend_from_slice(&0u32.to_le_bytes()); // res5
        for word in self.insns {
            buf.extend_from_slice(&word.to_le_bytes());
        }
        buf
    }
}

/// Builds a bare-metal payload for the given workload and scale.
pub fn build_payload(kind: Arm64WorkloadKind, scale: PayloadScale) -> BuiltPayload {
    match kind {
        Arm64WorkloadKind::ColdExit => build_cold_exit(),
        Arm64WorkloadKind::AluBranch => build_alu_branch(scale.alu_iters),
        Arm64WorkloadKind::MemTlbWalk4k => {
            build_mem_tlb_walk(kind, scale.mem_walk_outer_iters, 4096)
        }
        Arm64WorkloadKind::MemTlbWalk16k => {
            build_mem_tlb_walk(kind, scale.mem_walk_outer_iters, 16_384)
        }
        Arm64WorkloadKind::NeonSimd => build_neon_simd(scale.neon_iters),
        Arm64WorkloadKind::PauthLoop => build_pauth_loop(scale.pauth_iters),
    }
}

/// Builds all 6 standard microbenchmark payloads.
pub fn build_all_payloads(scale: PayloadScale) -> Vec<BuiltPayload> {
    [
        Arm64WorkloadKind::ColdExit,
        Arm64WorkloadKind::AluBranch,
        Arm64WorkloadKind::MemTlbWalk4k,
        Arm64WorkloadKind::MemTlbWalk16k,
        Arm64WorkloadKind::NeonSimd,
        Arm64WorkloadKind::PauthLoop,
    ]
    .into_iter()
    .map(|kind| build_payload(kind, scale))
    .collect()
}

fn build_cold_exit() -> BuiltPayload {
    let mut a = A64Asm::new();
    a.emit_uart_init();
    a.emit_uart_str("COLD\n");
    a.emit_psci_system_off();
    let total = a.pc() as u64;
    BuiltPayload {
        kind: Arm64WorkloadKind::ColdExit,
        iterations: 1,
        guest_insns: total,
        memory_ops: 0,
        pauth_ops: 0,
        bytes: a.into_linux_image(),
    }
}

fn build_alu_branch(iters: u64) -> BuiltPayload {
    let mut a = A64Asm::new();
    a.emit_uart_init();
    a.load_u64(2, iters.max(1));
    a.movz_x(3, 0x1357, 0);
    a.movz_x(4, 0x2468, 0);
    a.movz_x(5, 0x369C, 0);
    a.movz_x(6, 0x48AE, 0);

    let loop_pc = a.pc();
    a.add_x(3, 3, 4);
    a.eor_x(4, 4, 3);
    a.add_x(5, 5, 6);
    a.sub_x(6, 6, 5);
    a.add_imm_x(3, 3, 1);
    a.eor_x(5, 5, 3);
    a.add_x(4, 4, 6);
    a.add_imm_x(6, 6, 3);
    a.subs_imm_x(2, 2, 1);
    let back = (loop_pc as i32) - (a.pc() as i32);
    a.b_cond(1, back); // b.ne loop (10 insns / iter)

    a.emit_uart_str("ALU\n");
    a.emit_psci_system_off();
    let iters_eff = iters.max(1);
    BuiltPayload {
        kind: Arm64WorkloadKind::AluBranch,
        iterations: iters_eff,
        guest_insns: iters_eff * 10,
        memory_ops: 0,
        pauth_ops: 0,
        bytes: a.into_linux_image(),
    }
}

fn build_mem_tlb_walk(
    kind: Arm64WorkloadKind,
    outer_iters: u64,
    stride_bytes: u64,
) -> BuiltPayload {
    const PAGES: u64 = 256;
    let mut a = A64Asm::new();
    a.emit_uart_init();
    a.load_u64(10, VIRT_WALK_BUFFER_BASE);
    a.load_u64(11, outer_iters.max(1));
    a.load_u64(15, stride_bytes);

    let outer_pc = a.pc();
    a.orr_x(12, 31, 10); // mov x12, x10
    a.movz_x(13, PAGES as u16, 0);
    let inner_pc = a.pc();
    a.ldr_x(14, 12);
    a.add_imm_x(14, 14, 1);
    a.str_x(14, 12);
    a.add_x(12, 12, 15);
    a.subs_imm_x(13, 13, 1);
    let inner_back = (inner_pc as i32) - (a.pc() as i32);
    a.b_cond(1, inner_back); // 6 insns per page
    a.subs_imm_x(11, 11, 1);
    let outer_back = (outer_pc as i32) - (a.pc() as i32);
    a.b_cond(1, outer_back); // +4 insns per outer iter

    let marker = if stride_bytes == 4096 {
        "TLB4K\n"
    } else {
        "TLB16K\n"
    };
    a.emit_uart_str(marker);
    a.emit_psci_system_off();

    let outer_eff = outer_iters.max(1);
    BuiltPayload {
        kind,
        iterations: outer_eff,
        guest_insns: outer_eff * (PAGES * 6 + 4),
        memory_ops: outer_eff * PAGES * 2, // 1 ldr + 1 str per page touch
        pauth_ops: 0,
        bytes: a.into_linux_image(),
    }
}

fn build_neon_simd(iters: u64) -> BuiltPayload {
    let mut a = A64Asm::new();
    a.emit_uart_init();
    // Enable FP/ASIMD at EL1: CPACR_EL1.FPEN = 0b11 (bits [21:20])
    a.movz_x(0, 0x0030, 1);
    a.emit(0xD518_1040); // msr CPACR_EL1, x0
    a.emit(0xD503_3FDF); // isb

    a.movz_w(3, 0x1111, 0);
    a.movz_w(4, 0x2222, 0);
    a.movz_w(5, 0x3333, 0);
    a.movz_w(6, 0x4444, 0);
    a.dup_4s(0, 3);
    a.dup_4s(1, 4);
    a.dup_4s(2, 5);
    a.dup_4s(3, 6);
    a.load_u64(2, iters.max(1));

    let loop_pc = a.pc();
    a.add_4s(0, 0, 1);
    a.eor_16b(1, 1, 0);
    a.add_4s(2, 2, 3);
    a.eor_16b(3, 3, 2);
    a.add_4s(0, 0, 2);
    a.eor_16b(2, 2, 1);
    a.add_4s(1, 1, 3);
    a.eor_16b(3, 3, 0);
    a.subs_imm_x(2, 2, 1);
    let back = (loop_pc as i32) - (a.pc() as i32);
    a.b_cond(1, back); // 10 insns / iter

    a.umov_w_s0(7, 0);
    a.emit_uart_str("NEON\n");
    a.emit_psci_system_off();
    let iters_eff = iters.max(1);
    BuiltPayload {
        kind: Arm64WorkloadKind::NeonSimd,
        iterations: iters_eff,
        guest_insns: iters_eff * 10,
        memory_ops: 0,
        pauth_ops: 0,
        bytes: a.into_linux_image(),
    }
}

fn build_pauth_loop(iters: u64) -> BuiltPayload {
    let mut a = A64Asm::new();
    a.emit_uart_init();
    // Enable SCTLR_EL1.EnIA (bit 31) without touching APIAKeyLo_EL1 (which UNDEFs when pauth=off).
    a.emit(0xD538_1000); // mrs x0, SCTLR_EL1
    a.movz_x(1, 0x8000, 1);
    a.orr_x(0, 0, 1);
    a.emit(0xD518_1000); // msr SCTLR_EL1, x0
    a.emit(0xD503_3FDF); // isb

    // Initialize SP and X30 to canonical EL1 RAM addresses.
    a.load_u64(1, VIRT_STACK_BASE);
    a.add_imm_x(31, 1, 0); // mov sp, x1
    a.load_u64(30, VIRT_RAM_BASE + 0x0008_0000);
    a.orr_x(3, 31, 30); // mov x3, x30

    // Probe whether PACIASP mutates X30 ('S' = signed active PAuth, 'N' = null/nop compat).
    a.emit(0xD503_233F); // paciasp
    a.subs_x(31, 3, 30); // cmp x3, x30
    a.emit(0xD503_23BF); // autiasp
    a.emit_uart_str("PAUTH:");
    a.b_cond(0, 3); // b.eq -> 'N'
    a.movz_w(20, u16::from(b'S'), 0);
    a.b_rel(2);
    a.movz_w(20, u16::from(b'N'), 0);
    a.str_w(20, 19);

    a.load_u64(2, iters.max(1));
    let loop_pc = a.pc();
    for _ in 0..4 {
        a.emit(0xD503_233F); // paciasp
        a.emit(0xD503_23BF); // autiasp
    }
    a.subs_imm_x(2, 2, 1);
    let back = (loop_pc as i32) - (a.pc() as i32);
    a.b_cond(1, back); // 10 insns / iter (8 PAuth ops)

    a.emit_uart_str("\n");
    a.emit_psci_system_off();
    let iters_eff = iters.max(1);
    BuiltPayload {
        kind: Arm64WorkloadKind::PauthLoop,
        iterations: iters_eff,
        guest_insns: iters_eff * 10,
        memory_ops: 0,
        pauth_ops: iters_eff * 8,
        bytes: a.into_linux_image(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_payloads_have_valid_arm64_linux_image_header() {
        let payloads = build_all_payloads(PayloadScale::default());
        assert_eq!(payloads.len(), 6);
        for p in &payloads {
            assert!(p.bytes.len() > 64);
            assert_eq!((p.bytes.len() - 64) % 4, 0);
            let magic =
                u32::from_le_bytes([p.bytes[0x38], p.bytes[0x39], p.bytes[0x3A], p.bytes[0x3B]]);
            assert_eq!(magic, ARM64_IMAGE_MAGIC);
            assert!(p.guest_insns > 0);
        }
    }

    #[test]
    fn exact_instruction_counts_match_loop_shapes() {
        let scale = PayloadScale {
            alu_iters: 1_000,
            mem_walk_outer_iters: 10,
            neon_iters: 500,
            pauth_iters: 200,
        };
        assert_eq!(
            build_payload(Arm64WorkloadKind::AluBranch, scale).guest_insns,
            10_000
        );
        let mem4k = build_payload(Arm64WorkloadKind::MemTlbWalk4k, scale);
        assert_eq!(mem4k.guest_insns, 10 * (256 * 6 + 4));
        assert_eq!(mem4k.memory_ops, 10 * 256 * 2);
        assert_eq!(
            build_payload(Arm64WorkloadKind::NeonSimd, scale).guest_insns,
            5_000
        );
        let pauth = build_payload(Arm64WorkloadKind::PauthLoop, scale);
        assert_eq!(pauth.guest_insns, 2_000);
        assert_eq!(pauth.pauth_ops, 1_600);
    }
}
