//! Unit 6.2 executable ISA probes. Emit raw words, including both halves of
//! vector results, so opposite lane errors cannot cancel in a checksum.
use super::{payloads::A64Asm, tier2_diff::run_bytes, tier2_live::Capture};
use vmm_arm64_exec::ExitReason;
use vmm_contracts::{PauthPolicy, VmmError};

use super::isa_expected as expected;

const DATA: u64 = 0x4020_0000;
const PTR: u64 = 0x4008_0000;

fn word(a: &mut A64Asm, reg: u32) {
    if reg != 8 {
        a.orr_x(8, 31, reg);
    }
    for _ in 0..8 {
        a.str_w(8, 19);
        a.emit(0xd348_fd08); // lsr x8,x8,#8
    }
}

fn vector(a: &mut A64Asm, reg: u32) {
    for mov in [0x4e08_3c08, 0x4e18_3c08] {
        a.emit(mov | (reg << 5)); // umov x8,vN.d[lane]
        word(a, 8);
    }
}

fn operands(a: &mut A64Asm, x: u64, y: u64) {
    a.load_u64(1, x);
    a.load_u64(2, y);
    a.emit(0x9e67_0021); // fmov d1,x1
    a.emit(0x9e67_0042);
}

fn control(a: &mut A64Asm, bits: u64) {
    a.load_u64(5, bits);
    a.emit(0xd51b_4405); // msr fpcr,x5
    a.emit(0xd53b_4408);
    word(a, 8);
}

fn status(a: &mut A64Asm) {
    a.emit(0xd53b_4428); // mrs x8,fpsr
    word(a, 8);
}

fn scalar(a: &mut A64Asm) {
    operands(a, 2.25f64.to_bits(), 2f64.to_bits());
    for op in [
        0x1e62_2820, // fadd
        0x1e62_3820, // fsub
        0x1e62_0820, // fmul
        0x1e62_1820, // fdiv
        0x1e61_c020, // fsqrt
        0x1e62_5820, // fmin
        0x1e62_4820, // fmax
        0x1e62_4020, // fcvt s0,d1
    ] {
        a.emit(op);
        vector(a, 0);
    }
    a.emit(0x1e62_2020); // fcmp d1,d2
    a.emit(0xd53b_4208);
    word(a, 8);
    a.emit(0x9e78_0028); // fcvtzs x8,d1
    word(a, 8);
    a.load_u64(1, (-13i64) as u64);
    a.emit(0x9e62_0020); // scvtf d0,x1
    vector(a, 0);
    // (1+2^-27)*(1-2^-27)-1 distinguishes fused from separately rounded.
    operands(a, 0x3ff0_0000_0200_0000, 0x3fef_ffff_fc00_0000);
    a.load_u64(3, (-1f64).to_bits());
    a.emit(0x9e67_0063);
    a.emit(0x1f42_0c20);
    vector(a, 0);
    status(a);
}

fn flags(a: &mut A64Asm) {
    for mode in 0..4 {
        control(a, mode << 22);
        for sign in [0, 1 << 63] {
            operands(a, sign | 1f64.to_bits(), sign | 0x3ca0_0000_0000_0000);
            a.emit(0x1e62_2820);
            vector(a, 0);
        }
        status(a);
    }
    control(a, 0);
    for (x, y, op) in [
        (0x3f80_0000, 0x8000_0000, 0x1e22_1820), // divide by -0
        (0, 0, 0x1e22_1820),                     // invalid
        (0x7f7f_ffff, 0x4000_0000, 0x1e22_0820), // overflow
        (1, 0x3f00_0000, 0x1e22_0820),           // inexact underflow
        (0xffc1_2345, 0, 0x1e22_2820),           // retain NaN payload
    ] {
        operands(a, x, y);
        a.emit(op);
        vector(a, 0);
        status(a);
    }
    control(a, 1 << 25);
    a.emit(0x1e22_2820); // default NaN
    vector(a, 0);
    control(a, 1 << 24);
    operands(a, 1, 1);
    a.emit(0x1e22_2820);
    vector(a, 0);
    status(a);
    a.emit(0xd51b_443f); // explicit sticky reset
    status(a);
}

fn simd(a: &mut A64Asm) {
    // Four different lanes, loaded from RAM to exercise both 64-bit halves.
    for (i, pair) in [[1f32, 4.], [9., 16.], [2., 4.], [3., 2.]]
        .into_iter()
        .enumerate()
    {
        a.load_u64(
            5,
            u64::from(pair[0].to_bits()) | (u64::from(pair[1].to_bits()) << 32),
        );
        a.emit(0xf900_0085 | ((i as u32) << 10));
    }
    a.emit(0xad40_0881); // ldp q1,q2,[x4]
    for op in [
        0x4e22_d420,
        0x4ea2_d420,
        0x6e22_dc20,
        0x6e22_fc20, // add/sub/mul/div
        0x4e22_cc20,
        0x6ea1_f820, // fmla (accumulate into quotient), fsqrt
        0x4ea2_f420,
        0x4e22_f420,
        0x4e22_e420, // min/max/equal
        0x4ea1_b820,
        0x4e21_d800, // fcvtzs v0.4s,v1.4s then scvtf
    ] {
        a.emit(op);
        vector(a, 0);
    }
    status(a);
}

fn integer(a: &mut A64Asm) {
    a.load_u64(1, (-17i64) as u64);
    a.load_u64(2, 3);
    a.load_u64(3, 11);
    for op in [
        0x9ac2_0828,
        0x9ac2_0c28,
        0x9b02_0c28,
        0x9b22_7c28,
        0x9ba2_7c28,
    ] {
        a.emit(op); // udiv, sdiv, madd, smull, umull
        word(a, 8);
    }
    for op in [0xfa42_0025, 0xba42_0025] {
        // ccmp/ccmn eq, fallback 0b0101 differs from both computed flag sets.
        for cmp in [1, 2] {
            a.subs_x(31, 1, cmp);
            a.emit(op);
            a.emit(0xd53b_4208);
            word(a, 8);
        }
    }
    a.load_u64(1, 0xffff_ffff);
    a.load_u64(2, u64::from_le_bytes(*b"12345678"));
    a.emit(0x9ac2_4c28); // crc32x
    word(a, 8);
    operands(a, 0x4553_13db, 0xfedc_ba98_7654_3210);
    a.emit(0x9e67_0040); // fmov d0,x2
    a.emit(0x4e28_4820); // aese v0.16b,v1.16b
    vector(a, 0);
    a.emit(0x4e28_6800); // aesmc v0.16b,v0.16b
    vector(a, 0);
    a.emit(0x0ee2_e020); // pmull v0.1q,v1.1d,v2.1d
    vector(a, 0);
}

fn memory(a: &mut A64Asm) {
    for (reg, val) in [(1, 0xabcd), (2, 0x5678)] {
        a.load_u64(reg, val);
        a.dup_4s(reg, reg);
    }
    a.emit(0xad00_0881); // stp q1,q2,[x4]
    a.emit(0xad40_0c80); // ldp q0,q3,[x4]
    vector(a, 0);
    vector(a, 3);
    a.emit(0xa900_0881); // stp x1,x2,[x4]
    a.emit(0xa940_1885); // ldp x5,x6,[x4]
    word(a, 5);
    word(a, 6);
    for reg in [0, 1, 2, 3] {
        a.load_u64(reg, [0xabcd, 0x5678, 19, 23][reg as usize]);
    }
    for _ in 0..2 {
        a.emit(0x4820_7c82); // casp x0,x1,x2,x3,[x4] success then failure
        word(a, 0);
        word(a, 1);
    }
    a.emit(0xad01_0881); // fill upper half of 64-byte region
    a.add_imm_x(7, 4, 31);
    a.emit(0xd50b_7427); // dc zva,x7
    for i in 0..8 {
        a.emit(0xf940_0088 | (i << 10));
        word(a, 8);
    }
}

fn signing(a: &mut A64Asm, policy: PauthPolicy) {
    if policy != PauthPolicy::NullCompat {
        a.emit(0xd518_211f); // zero APIAKeyLo/Hi_EL1
        a.emit(0xd518_213f);
    }
    a.load_u64(0, 0x8010_0010);
    a.emit(0xd518_2040); // TCR_EL1, T0SZ = T1SZ = 16
    a.emit(0xd538_1000);
    a.load_u64(1, 1 << 31);
    a.orr_x(0, 0, 1);
    a.emit(0xd518_1000);
    a.emit(0xd503_3fdf);
    a.add_imm_x(31, 4, 0);
    a.load_u64(30, PTR);
    a.emit(0xd503_233f); // paciasp
    word(a, 30);
    a.emit(0xd503_23bf); // autiasp
    word(a, 30);
}

pub fn qemu_available() -> bool {
    super::tier2_live::qemu_path().is_some()
}

/// Run six bare-metal programs per policy. Live mode requires an installed QEMU.
/// ImpdefFast has a private signature format. Compare its round trip locally.
pub fn check_isa(live: bool) -> Result<(usize, usize), VmmError> {
    let mut tcg = if live {
        Some(Capture::new("arm64-isa")?)
    } else {
        None
    };
    let mut local = 0;
    let mut external = 0;
    for p in [
        PauthPolicy::FullQarma5,
        PauthPolicy::ImpdefFast,
        PauthPolicy::NullCompat,
    ] {
        for name in ["scalar", "flags", "simd", "integer", "memory", "signing"] {
            let tag = format!("{name}-{p:?}");
            let mut a = A64Asm::new();
            a.emit_uart_init();
            a.load_u64(4, DATA);
            a.load_u64(0, 3 << 20);
            a.emit(0xd518_1040);
            a.emit(0xd503_3fdf);
            a.emit(0xd51b_441f);
            a.emit(0xd51b_443f);
            match name {
                "scalar" => scalar(&mut a),
                "flags" => flags(&mut a),
                "simd" => simd(&mut a),
                "integer" => integer(&mut a),
                "memory" => memory(&mut a),
                _ => signing(&mut a, p),
            }
            a.emit_psci_system_off();
            let count = a.pc() as u64; // header branch replaces the trailing hang
            let bytes = a.into_linux_image();
            let (reference, exit) = run_bytes(&bytes, p, count + 1, false)?;
            let (jit, out) = run_bytes(&bytes, p, count + 1, true)?;
            if exit != out
                || exit.reason != ExitReason::SystemOff
                || exit.steps != count
                || exit.retired != count
                || reference.state != jit.state
            {
                return Err(VmmError::Device(format!(
                    "{tag} expected={count} {exit:?} {out:?} ref={:?} jit={:?}",
                    reference.state, jit.state
                )));
            }
            let uart = &reference.state.uart;
            let words: Vec<_> = uart
                .as_chunks::<8>()
                .0
                .iter()
                .map(|b| u64::from_le_bytes(*b))
                .collect();
            println!(
                "{tag} retired={count} slow={} words={words:x?}",
                jit.stats.slow_steps
            );
            let golden = expected::golden(name, p);
            if golden.map_or_else(
                || !(name == "signing" && p == PauthPolicy::ImpdefFast),
                |want| words != want,
            ) || !uart.len().is_multiple_of(8)
                || (name == "signing"
                    && (words.len() != 2
                        || words[1] != PTR
                        || (words[0] == PTR) != (p == PauthPolicy::NullCompat)))
            {
                return Err(VmmError::Device(format!("invalid {tag} {words:x?}")));
            }
            local += 1;
            if let Some(capture) = &mut tcg
                && golden.is_some()
            {
                capture.tcg_bytes(&bytes, p, &tag, uart)?;
                external += 1;
            }
        }
    }
    #[cfg(windows)]
    if let Some(capture) = tcg {
        capture.check_teardown()?;
    }
    Ok((local, external))
}
