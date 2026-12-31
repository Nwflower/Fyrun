//! Offline E003 payload image, translation-table and opcode checks.

use fyrun_testkit::arm64::mmu_payloads::{
    IMAGE_PA, MAIR_EL1, MmuPayload, MmuWorkload, WINDOW_VA, build_mmu_payload,
};
use fyrun_types::{PauthPolicy, TcrGranule};

const POLICIES: [PauthPolicy; 2] = [PauthPolicy::FullQarma5, PauthPolicy::NullCompat];

fn quad(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn code(p: &MmuPayload) -> Vec<u32> {
    p.bytes[64..p.code_end]
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(u32::from_le_bytes)
        .collect()
}

fn pos3(ops: &[u32], pat: [u32; 3]) -> usize {
    ops.windows(3).position(|w| w == pat).unwrap()
}

#[test]
fn images_are_reproducible_and_code_ends_before_l1() {
    for kind in MmuWorkload::ALL {
        for policy in POLICIES {
            let p = build_mmu_payload(kind, policy, 7).unwrap();
            assert_eq!(p, build_mmu_payload(kind, policy, 7).unwrap());
            let page = u64::from(kind.granule().bytes());
            assert_eq!(&p.bytes[56..60], b"ARM\x64");
            assert_eq!(&p.bytes[..4], &0x1400_0010u32.to_le_bytes()); // B +64
            assert_eq!(quad(&p.bytes, 8), 0x80000);
            assert_eq!(IMAGE_PA, 0x4008_0000);
            assert_eq!((IMAGE_PA + 64) % 4, 0);
            assert_eq!(quad(&p.bytes, 16), p.bytes.len() as u64);
            assert_eq!(quad(&p.bytes, 24), if page == 4096 { 2 } else { 4 });
            assert_eq!(p.ttbr0_el1, IMAGE_PA + page);
            assert_eq!(p.code_end % 4, 0);
            assert!((68..=page as usize).contains(&p.code_end));
            assert!(p.bytes[p.code_end..page as usize].iter().all(|&b| b == 0));
            assert_eq!(p.bytes.len() as u64 % page, 0);
            assert!(IMAGE_PA + (p.bytes.len() as u64) < 0x4100_0000 - page);
        }
    }
}

// Decode the MOVZ/MOVK sequence feeding each MSR independently of builder metadata.
fn register_value(words: &[u32], msr: u32) -> u64 {
    let mut value = None;
    for &op in words {
        if op == msr {
            return value.unwrap();
        }
        if op & 31 != msr & 31 {
            continue;
        }
        let shift = ((op >> 21) & 3) * 16;
        let imm = u64::from((op >> 5) & 65535) << shift;
        match op >> 23 {
            0x1a5 => value = Some(imm),
            0x1e5 => value = Some((value.unwrap() & !(65535u64 << shift)) | imm),
            _ => {}
        }
    }
    panic!("missing MSR {msr:x}");
}

#[test]
fn stage1_registers_and_barriers_are_in_the_image() {
    for kind in MmuWorkload::ALL {
        let p = build_mmu_payload(kind, POLICIES[0], 1).unwrap();
        let ops = code(&p);
        assert_eq!(MAIR_EL1, 0xff00);
        assert_eq!(register_value(&ops, 0xd518_a200), 0xff00);
        assert_eq!(register_value(&ops, 0xd518_2000), p.ttbr0_el1);
        let tcr = register_value(&ops, 0xd518_2042);
        assert_eq!(tcr, p.tcr_el1);
        let tg0 = if kind == MmuWorkload::MmuTlbWalk4K {
            0
        } else {
            2
        };
        assert_eq!(tcr & 63, 25);
        assert_eq!((tcr >> 14) & 3, tg0);
        assert_eq!((tcr >> 12) & 3, 3);
        assert_eq!((tcr >> 10) & 3, 1);
        assert_eq!((tcr >> 8) & 3, 1);
        assert_eq!((tcr >> 32) & 7, 2);
        assert_eq!((tcr >> 23) & 1, 1);
        let tlbi = pos3(&ops, [0xd508_871f, 0xd503_3f9f, 0xd503_3fdf]);
        let enable = pos3(&ops, [0xd518_1000, 0xd503_3fdf, 0xd538_1000]);
        assert!(tlbi < enable);
        assert!(ops[enable..].contains(&0xd538_2040)); // TCR readback
    }
}

#[test]
fn independent_three_level_walk_checks_every_leaf_and_both_guard_pages() {
    for kind in MmuWorkload::ALL {
        let p = build_mmu_payload(kind, POLICIES[1], 2).unwrap();
        let (page, entries, shifts) = match kind {
            MmuWorkload::MmuTlbWalk4K => {
                assert_eq!(kind.granule(), TcrGranule::Granule4K);
                (4096u64, 512u64, [30, 21, 12])
            }
            _ => {
                assert_eq!(kind.granule(), TcrGranule::Granule16K);
                (16384, 2048, [36, 25, 14])
            }
        };
        let walk = |va: u64| {
            let mut table = p.ttbr0_el1;
            for shift in shifts {
                let index = (va >> shift) & (entries - 1);
                let desc = quad(&p.bytes, (table - IMAGE_PA + index * 8) as usize);
                if desc == 0 || shift == shifts[2] {
                    return desc;
                }
                assert_eq!(desc & (page - 1), 3);
                table = desc & !3;
                assert!(table >= p.ttbr0_el1 && table + page <= IMAGE_PA + p.bytes.len() as u64);
            }
            unreachable!()
        };
        assert_eq!(walk(IMAGE_PA), IMAGE_PA | 0x0040_0000_0000_0787);
        assert_eq!(walk(0x0900_0000), 0x0060_0000_0900_0603);
        let data = 0x0060_0000_0000_0707;
        assert_eq!(walk(0x4100_0000 - 16), (0x4100_0000 - page) | data);
        assert_eq!(WINDOW_VA, 0x10_0000_0000);
        for i in 0..256 {
            let pa = 0x4200_0000 + i * page;
            assert_eq!(walk(pa), pa | data);
            assert_eq!(walk(WINDOW_VA + i * page), pa | data);
        }
        assert_eq!(walk(WINDOW_VA - page), 0);
        assert_eq!(walk(WINDOW_VA + 256 * page), 0);
    }
}

#[test]
fn hot_loop_uses_high_alias_and_failures_exit_before_uart() {
    for kind in MmuWorkload::ALL {
        let p = build_mmu_payload(kind, PauthPolicy::FullQarma5, 3).unwrap();
        let ops = code(&p);
        // MOVZ/MOVK X9, #0x10_0000_0000, X11 = 3, X12 = X9, X13 = 256, LDR X14, [X12].
        let hot = ops
            .windows(6)
            .position(|w| {
                w == [
                    0xd280_0009,
                    0xf2c0_0209,
                    0xd280_006b,
                    0xaa09_03ec,
                    0xd280_200d,
                    0xf940_018e,
                ]
            })
            .unwrap();
        let stride = if kind == MmuWorkload::MmuTlbWalk4K {
            4096
        } else {
            16384
        };
        assert!(ops[..hot].contains(&(0xd280_000f | stride << 5)));
        let store = ops
            .windows(2)
            .position(|w| w == [0xf900_018e, 0x8b0f_018c])
            .unwrap();
        assert!(store > hot);
        // Both initialization and checksum use X10 (0x4200_0000).
        assert!(
            ops[..hot]
                .windows(2)
                .any(|w| w == [0xf2a8_400a, 0xaa0a_03ec])
        );
        assert!(ops[store..].contains(&0xaa0a_03ec));
        let uart = ops.iter().position(|&w| w == 0xb900_0274).unwrap();
        let mut guards = 0;
        for (i, &op) in ops[..uart].iter().enumerate() {
            if op == 0xd400_0002 {
                // B.EQ/NE +5 skips MOVZ/MOVK W0, #0x84000008, HVC #0, B .
                assert_eq!(ops[i - 3] & !1, 0x5400_00a0);
                assert_eq!(&ops[i - 2..i], &[0x5280_0100, 0x72b0_8000]);
                assert_eq!(ops[i + 1], 0x1400_0000);
                guards += 1;
            }
        }
        let expected_guards = if kind == MmuWorkload::XnuMixedTrace {
            4
        } else {
            2
        };
        assert_eq!(guards, expected_guards);
    }
}

#[test]
fn checksums_loop_counts_indirect_targets_and_policy_opcodes() {
    for policy in POLICIES {
        for kind in MmuWorkload::ALL {
            let p = build_mmu_payload(kind, policy, 3).unwrap();
            let ops = code(&p);
            let mixed = kind == MmuWorkload::XnuMixedTrace;
            let sum: u64 = (1..=256)
                .map(|i| i + 3 * if mixed && i % 2 == 1 { 3 } else { 1 })
                .sum();
            let tg = if kind == MmuWorkload::MmuTlbWalk4K {
                "4K"
            } else {
                "16K"
            };
            assert_eq!(
                p.expected_uart,
                format!("E003:MMU=ON:TG={tg}:{kind:?}:{policy:?}:SUM={sum:016x}\n")
            );
            assert!(ops.contains(&0xd37c_fd14)); // ubfx x20, x8, #60, #4
            if !mixed {
                assert_eq!(p.guest_insns, 3 * (256 * 6 + 4));
                continue;
            }
            let br = ops.iter().position(|&w| w == 0xd61f_0220).unwrap();
            let nop = u64::from(ops[br - 3] == 0xd503_201f);
            assert_eq!(p.guest_insns, 3 * (256 * (25 + nop) + 4));
            let table = 64 + 4 * (br + 1);
            assert_eq!(table % 8, 0);
            assert_eq!(quad(&p.bytes, table), IMAGE_PA + table as u64 + 16);
            assert_eq!(quad(&p.bytes, table + 8), IMAGE_PA + table as u64 + 24);
            assert_eq!(
                &ops[br + 5..br + 9],
                &[0xd280_0023, 0x1400_0003, 0xd280_0063, 0x1400_0001]
            );
            for op in [0xf900_03ee, 0xf940_03ee, 0x4ea1_8400, 0xd53b_e041] {
                assert!(ops.contains(&op));
            }
            let full = policy == PauthPolicy::FullQarma5;
            assert_eq!(ops.contains(&0xdac1_03fe), full);
            assert_eq!(ops.contains(&0xdac1_13fe), full);
            assert_eq!(ops.contains(&0xd503_233f), !full);
            assert_eq!(ops.contains(&0xd503_23bf), !full);
        }
    }
    for (policy, sweeps) in [
        (POLICIES[0], 0),
        (POLICIES[1], u32::MAX),
        (PauthPolicy::ImpdefFast, 1),
    ] {
        assert!(build_mmu_payload(MmuWorkload::XnuMixedTrace, policy, sweeps).is_err());
    }
}
