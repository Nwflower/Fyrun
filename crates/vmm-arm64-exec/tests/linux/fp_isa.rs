#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
use crate::common::{Bus, LeaseBus};
use vmm_arm64_exec::{
    CpuState, Interpreter, TranslationMode, default_macos_config, jit::Tier1JitEngine,
};

fn initial() -> CpuState {
    let mut s = CpuState::default();
    s.sys.cpacr_el1 = 3 << 20;
    s
}

fn diff(words: &[u32], state: CpuState, mut bus: Bus, exception: bool) -> (CpuState, Vec<u8>) {
    for (dst, w) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        dst.copy_from_slice(&w.to_le_bytes())
    }
    let config = default_macos_config();
    let mut jit = Tier1JitEngine::with_arena(config, LeaseBus::from_bus(&bus), 3, 65536).unwrap();
    let mut vm = Interpreter::new(config, TranslationMode::Uncached, bus, 3).unwrap();
    vm.replace_state(state.clone()).unwrap();
    jit.replace_state(state).unwrap();
    let budget = words.len() as u64;
    let reference = vm.run(budget).unwrap();
    assert_eq!(
        reference.retired,
        budget - u64::from(exception),
        "{words:x?} {reference:?}"
    );
    assert_eq!(reference, jit.run(budget).unwrap(), "{words:x?}");
    assert_eq!(vm.state(), jit.state(), "{words:x?}");
    assert_eq!(vm.platform().ram, jit.platform().to_bytes(), "{words:x?}");
    (vm.state().clone(), vm.platform().ram.clone())
}

fn run(words: &[u32], s: CpuState) -> CpuState {
    diff(words, s, Bus::new(4096), false).0
}

fn fp(w: u32, x: u64, y: u64, fpcr: u32) -> CpuState {
    let mut s = initial();
    s.fpcr = fpcr;
    s.v[0] = u128::MAX;
    s.v[1] = x.into();
    s.v[2] = y.into();
    run(&[w], s)
}

#[test]
fn ieee_rounding_denormals_zeros_and_flags() {
    let one = 1f64.to_bits();
    let half_ulp = 2f64.powi(-53).to_bits();
    for mode in 0..4 {
        let s = fp(0x1e622820, one, half_ulp, mode << 22);
        assert_eq!(s.v[0], u128::from(one) + u128::from(mode == 1));
        assert_eq!(s.fpsr, 16);
        let s = fp(
            0x1e622820,
            one | (1 << 63),
            half_ulp | (1 << 63),
            mode << 22,
        );
        assert_eq!(s.v[0], u128::from(one | (1 << 63)) + u128::from(mode == 2));
        let s = fp(0x1e623820, one, one, mode << 22);
        assert_eq!(s.v[0], u128::from(mode == 2) << 63);
    }
    for (word, x, y, control, out, flags) in [
        (0x1e222820, 1, 1, 0, 2, 0),
        (0x1e222820, 1, 1, 1 << 24, 0, 128),
        (0x1e220820, 0x00800000, 0x3f000000, 1 << 24, 0, 8),
        (0x1e220820, 1, 0x3f000000, 0, 0, 24),
        (0x1e220820, 0x7f7fffff, 0x40000000, 0, 0x7f800000, 20),
        (0x1e220820, 0x7f7fffff, 0x40000000, 3 << 22, 0x7f7fffff, 20),
        (0x1e221820, 0x3f800000, 0x80000000, 0, 0xff800000, 2),
        (0x1e221820, 0, 0, 0, 0x7fc00000, 1),
        (0x1e222820, 0xffc12345, 0x7f800001, 0, 0x7fc00001, 1),
        (0x1e222820, 0xffc12345, 0, 1 << 25, 0x7fc00000, 0),
        (0x1e225820, 0, 0x80000000, 0, 0x80000000, 0),
        (0x1e224820, 0x80000000, 0, 0, 0, 0),
        (0x1e226820, 0xffc12345, 1, 0, 1, 0),
        (0x1e227820, 1, 0xffc12345, 0, 1, 0),
        (0x1e21c020, 0xbf800000, 0, 0, 0x7fc00000, 1),
        (0x1e21c020, 0x80000000, 0, 0, 0x80000000, 0),
    ] {
        let s = fp(word, x, y, control);
        assert_eq!((s.v[0], s.fpsr), (out, flags), "{word:x} {x:x}");
    }
    let mut v = initial();
    v.fpsr = 1 << 27;
    v.v[1] = 0x3f800000_3f800000_00000000_7f7fffff;
    v.v[2] = 0x40400000_00000000_00000000_00800000;
    let r = run(&[0x6e22fc20], v);
    assert_eq!(r.fpsr, (1 << 27) | 0x17);
    assert_eq!(r.v[0], 0x3eaaaaab_7f800000_7fc00000_7f800000);
    let s = diff(&[0x1e622820], CpuState::default(), Bus::new(4096), true).0;
    assert_eq!(s.sys.esr_el1 >> 26, 7);
}

#[test]
fn fused_comparisons_moves_and_conversions() {
    let mut s = initial();
    s.v[1] = 2f64.to_bits().into();
    s.v[2] = 3f64.to_bits().into();
    s.v[3] = 5f64.to_bits().into();
    for (op, want) in [(0, 11f64), (0x8000, -1.), (0x200000, -11.), (0x208000, 1.)] {
        assert_eq!(
            run(&[0x1f420c20 | op], s.clone()).v[0],
            u128::from(want.to_bits())
        );
    }
    let r = run(&[0x1e604024, 0x1e614085, 0x1e60c0a6], s.clone());
    assert_eq!(r.v[4], s.v[1]);
    assert_eq!(r.v[5], s.v[1] | (1 << 63));
    assert_eq!(r.v[6], s.v[1]);
    let r = run(&[0x1e622020, 0x1e620c20], s.clone());
    assert_eq!((r.pstate.nzcv, r.v[0]), (8, s.v[2]));
    for op in [0x1e622020, 0x1e622030, 0x1e602028, 0x1e602038] {
        let r = fp(op, f64::NAN.to_bits(), 0, 0);
        assert_eq!((r.pstate.nzcv, r.fpsr), (3, (op >> 4) & 1));
    }
    let r = run(
        &[
            0x1e2e1000, 0x1e22c001, 0x1e624022, 0x1e260043, 0x1e270064, 0x9e660025, 0x9e6700a6,
        ],
        s.clone(),
    );
    assert_eq!(r.v[4], u128::from(1f32.to_bits()));
    assert_eq!(r.v[6], u128::from(1f64.to_bits()));
    for (op, out) in [
        (0, 2f64),
        (1, 3.),
        (2, 2.),
        (3, 2.),
        (4, 3.),
        (6, 2.),
        (7, 2.),
    ] {
        let r = fp(0x1e644020 | (op << 15), 2.5f64.to_bits(), 0, 0);
        assert_eq!(
            (r.v[0], r.fpsr),
            (out.to_bits().into(), u32::from(op == 6) * 16)
        );
    }
    for (code, want) in [(0, 2), (4, 3), (8, 3), (16, 2), (24, 2), (25, 2)] {
        let r = fp(0x9e600020 | (code << 16), 2.5f64.to_bits(), 0, 0);
        assert_eq!((r.x[0], r.fpsr), (want, 16));
    }
    for (op, x, want) in [
        (0x1e780020, f64::INFINITY, 0x7fffffff),
        (0x9e780020, f64::NEG_INFINITY, 1 << 63),
        (0x9e790020, -1., 0),
        (0x9e790020, f64::NAN, 0),
        (0x9e790020, 2f64.powi(64), u64::MAX),
    ] {
        let r = fp(op, x.to_bits(), 0, 0);
        assert_eq!((r.x[0], r.fpsr), (want, 1));
    }
    s.x[1] = u64::MAX;
    assert_eq!(
        run(&[0x9e620020], s.clone()).v[0],
        u128::from((-1f64).to_bits())
    );
    assert_eq!(
        run(&[0x1e230020], s).v[0],
        u128::from((u32::MAX as f32).to_bits())
    );
}

#[test]
fn vector_lanes_conversions_and_masks() {
    for (base, len, bits) in [(0, 64, 32), (1 << 30, 128, 32), (0x40400000, 128, 64)] {
        let splat = |x: f64| {
            let n = if bits == 64 {
                x.to_bits()
            } else {
                u64::from((x as f32).to_bits())
            };
            (0..len / bits).fold(0u128, |v, i| v | (u128::from(n) << (i * bits)))
        };
        let mut s = initial();
        s.v[0] = splat(1.);
        s.v[1] = splat(4.);
        s.v[2] = splat(2.);
        for (w, out) in [
            (0x0e22d420, 6.),
            (0x0ea2d420, 2.),
            (0x2e22dc20, 8.),
            (0x2e22fc20, 2.),
            (0x0e22cc20, 9.),
            (0x0ea2cc20, -7.),
            (0x0ea0f820, 4.),
            (0x2ea0f820, -4.),
            (0x2ea1f820, 2.),
            (0x0e22f420, 4.),
            (0x0ea2f420, 2.),
        ] {
            assert_eq!(run(&[base | w], s.clone()).v[0], splat(out), "{w:x}");
        }
        for w in [0x0e22e420, 0x2ea2e420, 0x2e22e420] {
            assert_eq!(
                run(&[base | w], s.clone()).v[0],
                if w == 0x0e22e420 {
                    0
                } else {
                    u128::MAX >> (128 - len)
                }
            );
        }
        for u in [0, 1 << 29] {
            assert_eq!(
                run(&[base | u | 0x0ea1b820, base | u | 0x0e21d800], s.clone()).v[0],
                s.v[1]
            );
        }
    }
}

#[test]
fn integer_extensions_and_select_aliases() {
    for (w, want) in [
        (0x9ac20820, 3),
        (0x9ac20c20, 3),
        (0x9ac22020, 28),
        (0x9ac22420, 1),
        (0x9ac22820, 1),
        (0x9ac22c20, 7u64.rotate_right(2)),
        (0xdac00020, 7u64.reverse_bits()),
        (0xdac00420, 7 << 8),
        (0xdac00820, 7 << 24),
        (0xdac00c20, 7 << 56),
        (0xdac01020, 61),
        (0xdac01420, 60),
        (0x93c20c20, 7 << 61),
        (0x9a020020, 10),
        (0xba020020, 10),
        (0xda020020, 5),
        (0xfa020020, 5),
        (0x9b227c20, 14),
        (0x9ba27c20, 14),
        (0x9b220c20, 31),
        (0x9ba20c20, 31),
        (0x9b228c20, 3),
        (0x9ba28c20, 3),
        (0x9a9f17e0, 1),
        (0x9a811420, 8),
        (0xda811020, !7),
        (0xda811420, 7u64.wrapping_neg()),
    ] {
        let mut s = initial();
        s.x[1..4].copy_from_slice(&[7, 2, 17]);
        s.pstate.nzcv = 6;
        assert_eq!(run(&[w], s).x[0], want, "{w:x}");
    }
    let mut s = initial();
    s.x[1] = 1 << 63;
    s.x[2] = u64::MAX;
    let r = run(&[0x9ac20c20, 0x9adf0823, 0x9b427c24, 0x9bc27c25], s.clone());
    assert_eq!(
        (r.x[0], r.x[3], r.x[4], r.x[5]),
        (1 << 63, 0, 0, (1 << 63) - 1)
    );
    for w in [0xfa42002a, 0xba42002a, 0xfa42082a, 0xba42082a] {
        assert_eq!(run(&[w], s.clone()).pstate.nzcv, 10);
        s.pstate.nzcv = 4;
        assert_ne!(run(&[w], s.clone()).pstate.nzcv, 10);
        s.pstate.nzcv = 0;
    }
}

#[test]
fn crc_aes_and_polynomial_products() {
    let mut s = initial();
    s.x[2] = u64::from_le_bytes(*b"12345678");
    s.x[1] = 0xffff_ffff;
    for (base, want) in [(0x1ac24020, 0x9ae0daaf), (0x1ac25020, 0x6087809a)] {
        let mut parts = s.clone();
        for width in 0..3 {
            let mut crc = 0xffff_ffff;
            for chunk in b"12345678".chunks_exact(1 << width) {
                parts.x[1] = crc;
                parts.x[2] = chunk.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b));
                crc = run(&[base | (width << 10)], parts.clone()).x[0];
            }
            assert_eq!(crc ^ 0xffff_ffff, want);
        }
        assert_eq!(
            run(&[base | 0x80000c00], s.clone()).x[0] ^ 0xffff_ffff,
            want
        );
    }
    s.v[1] = 0x455313db;
    let r = run(&[0x4e286820, 0x4e287802], s.clone());
    assert_eq!(r.v[0], 0xbca14d8e);
    assert_eq!(r.v[2], s.v[1]);
    s.v[1] = 0;
    let r = run(&[0x4e284820, 0x4e285820], s.clone());
    assert_eq!(r.v[0], 0);
    assert_eq!(
        run(&[0x4e284820], s.clone()).v[0],
        u128::from_le_bytes([0x63; 16])
    );
    s.v[1] = 3 | (7 << 64);
    s.v[2] = 3 | (3 << 64);
    for (w, want) in [
        (0x0ee2e020, 5),
        (0x4ee2e020, 9),
        (0x0e22e020, 5),
        (0x4e22e020, 9),
    ] {
        assert_eq!(run(&[w], s.clone()).v[0], want);
    }
}

#[test]
fn signed_addressing_literals_and_non_temporal_pairs() {
    let mut bus = Bus::new(4096);
    bus.ram[256..288].fill(0x80);
    let mut s = initial();
    s.x[1] = 256;
    for size in [0, 1] {
        for narrow in [0, 1] {
            for base in [0x39800020, 0x38800020, 0x38800c20, 0x38800420, 0x38a26820] {
                let w = base | (size << 30) | (narrow << 22);
                let r = diff(&[w], s.clone(), bus.clone(), false).0;
                let want = if size == 0 { -128i64 } else { -32640 };
                assert_eq!(
                    r.x[0],
                    if narrow == 0 {
                        want as u64
                    } else {
                        u64::from(want as u32)
                    }
                );
            }
        }
    }
    for (w, len) in [
        (0x18000800, 4),
        (0x58000800, 8),
        (0x98000800, 4),
        (0x1c000800, 4),
        (0x5c000800, 8),
        (0x9c000800, 16),
    ] {
        let r = diff(&[w], s.clone(), bus.clone(), false).0;
        let val = if w & 0x04000000 != 0 {
            r.v[0]
        } else {
            u128::from(r.x[0])
        };
        let mut want = [0; 16];
        want[..len].fill(0x80);
        if w == 0x98000800 {
            want[4..8].fill(255)
        }
        assert_eq!(val, u128::from_le_bytes(want));
    }
    s.x[0] = 45;
    s.x[2] = 91;
    let r = run(&[0xa8000820, 0xa8401023, 0xf8010022, 0xf8410025], s);
    assert_eq!(&r.x[3..6], &[45, 91, 91]);
}

#[test]
fn structures_and_atomic_pairs() {
    let mut s = initial();
    s.x[1] = 256;
    s.x[2] = 256;
    s.v[..4].copy_from_slice(&[1, 2, 3, 4]);
    for (i, code) in [7, 10, 6, 2].into_iter().enumerate() {
        let tag = (code << 12) | ((i as u32) << 10);
        let r = run(&[0x4c9f0020 | tag, 0x4cdf0044 | tag], s.clone());
        assert_eq!(&r.v[4..=4 + i], &s.v[..=i]);
        assert_eq!(r.x[1], 256 + 16 * (i as u64 + 1));
    }
    s.v[0] |= 91 << 64;
    let r = run(&[0x4d008420, 0x4dc28423], s.clone());
    assert_eq!(r.x[1], 512);
    assert_eq!(r.v[3], (91 << 64) | 4);
    s.x[..5].copy_from_slice(&[0, 0, 9, 11, 256]);
    for size in [0, 1 << 30] {
        for order in [0, 1 << 15] {
            let ld = 0x887f0480 | size | order;
            let st = 0x88250c82 | size | order;
            let r = run(&[ld, st, ld], s.clone());
            assert_eq!((r.x[0], r.x[1], r.x[5]), (9, 11, 0));
            assert_eq!(run(&[ld, 0xb900009f, st], s.clone()).x[5], 1);
            for acq in [0, 1 << 22] {
                let cas = 0x08207c82 | size | order | acq;
                let r = run(&[cas, cas], s.clone());
                assert_eq!(&r.x[..2], &[9, 11]);
            }
        }
    }
}

#[test]
fn at_permissions_and_faults() {
    let mut bus = Bus::new(0x6000);
    let mut s = initial();
    s.sys.sctlr_el1 = 1;
    s.sys.tcr_el1 = 25;
    s.sys.mair_el1 = 255;
    s.sys.ttbr0_el1 = 0x1000;
    s.x[1] = 0x1234;
    s.x[2] = 0x2000;
    for (addr, val) in [
        (0x1000, 0x2003u64),
        (0x2000, 0x3003),
        (0x3000, 0x483),
        (0x3008, 0x4783),
    ] {
        bus.ram[addr..addr + 8].copy_from_slice(&val.to_le_bytes());
    }
    let mut words = vec![];
    for op in 0..4 {
        words.extend([0xd5087801 | (op << 5), 0xd5387404 + op]);
    }
    words.extend([0xd5087802, 0xd5387408]);
    let r = diff(&words, s, bus, false).0;
    assert_eq!(&r.x[4..9], &[0xff00000000004b80, 31, 31, 31, 15]);
    assert_eq!(r.sys.esr_el1, 0);
}

#[test]
fn el0_permissions_and_kernel_state() {
    let mut s = initial();
    s.x[1] = 7;
    for id in [
        0xd000, 0xc681, 0xc3a0, 0xc081, 0xc288, 0xc289, 0xc518, 0x8012,
    ] {
        let r = run(&[0xd5000001 | (id << 5), 0xd5200000 | (id << 5)], s.clone());
        assert_eq!(r.x[0], 7);
    }
    s.pstate.el = 0;
    s.pstate.spsel = false;
    for w in [0xd50b7421, 0xd53be020, 0xd53b0020] {
        let r = diff(&[w], s.clone(), Bus::new(4096), true).0;
        assert_eq!(r.sys.esr_el1 >> 26, 0x18);
    }
    assert_eq!(run(&[0xd53b00e0], s.clone()).x[0], 20);
    s.sys.cntkctl_el1 = 1;
    s.sys.sctlr_el1 = 3 << 14;
    s.x[1] = 256;
    let r = run(&[0xd53be020, 0xd50b7421, 0xd53b00e2], s);
    assert_eq!((r.x[0], r.x[2]), (3000000, 4));
}

#[test]
fn linux_early_boot_pattern() {
    let mut bus = Bus::new(4096);
    bus.ram[255..321].fill(0xaa);
    bus.ram[128..136].copy_from_slice(&84u64.to_le_bytes());
    let mut s = initial();
    s.x[4] = 256;
    s.x[6] = 2;
    s.x[7] = 301;
    s.v[1] = 0x123456789abcdef;
    let mut words = vec![];
    for (i, id) in [
        0xc000, 0xc005, 0xc006, 0xd801, 0xd807, 0xc801, 0xc800, 0xc020, 0xc021, 0xc030, 0xc031,
        0xc038, 0xc039, 0xc03a, 0xc028,
    ]
    .into_iter()
    .enumerate()
    {
        words.push(0xd5200000 | (id << 5) | (i as u32 + 10));
    }
    words.extend([
        0xd50b7427, // dc zva,x7
        0x58000201, // ldr x1, [pc+64]
        0x9ac60822, // udiv x2,x1,x6
        0x9ac24fe3, // crc32x w3,wzr,x2
        0xd5087804, 0xd5387408, 0x3d800881, 0x3dc00882, // str/ldr q at base+32
        0xc87f0480, 0xc8250c82,
    ]);
    let (r, ram) = diff(&words, s, bus, false);
    assert_eq!(r.x[11], 0x80000003);
    assert_eq!(r.x[14], 4);
    assert_eq!(r.x[19], 0x0021_1120);
    assert_eq!(r.x[2], 42);
    assert_eq!(r.x[5], 0);
    assert_eq!(r.x[8], 0xb00);
    assert_eq!(r.v[2], r.v[1]);
    assert_eq!((ram[255], ram[320]), (0xaa, 0xaa));
    assert_eq!(&ram[272..288], &[0; 16]);
    assert_eq!(&ram[256..264], &42u64.to_le_bytes());
}
