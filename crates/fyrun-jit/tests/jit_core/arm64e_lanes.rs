use super::*;
use crate::common::read_bytes;
use fyrun_types::{Gpa, GuestMemory, VmmError};

const POST: u32 = 0x009f_0000;
const LOAD: u32 = 1 << 22;
const CAPS: [HostSimdCap; 2] = [HostSimdCap::Sse2, HostSimdCap::Auto];

fn lane_op(size: u32, lane: u32) -> u32 {
    let index = lane << size;
    let scale = [0, 0x4000, 0x8000, 0x8400][size as usize];
    0x0d00_0000 | scale | ((index & 8) << 27) | ((index & 7) << 10)
}

fn structure_words() -> Vec<u32> {
    // Cold LD1 itself must seed the page. Include the hot D lanes and both LD1R widths.
    let mut words = vec![
        0x4d40_8540, // LD1 {v0.d}[1], [x10]
        0x4d40_8541, // LD1 {v1.d}[1], [x10]
        0x0d40_8503, // LD1 {v3.d}[0], [x8]
        0x4d40_c122, // LD1R {v2.16b}, [x9]
        0x0ddf_c967, // LD1R {v7.2s}, [x11], #4
    ];
    for post in [0, POST] {
        for size in (0..4).rev() {
            for lane in 0..(16 >> size) {
                let op = lane_op(size, lane) | post;
                words.push(op | (12 << 5) | 31);
                words.push(op | LOAD | (10 << 5) | 31);
            }
            for q in [0, 1 << 30] {
                words.push(0x0d40_c000 | q | post | (size << 10) | (9 << 5) | 7);
            }
        }
        for (q, sizes) in [(1 << 30, 4), (0, 3)] {
            for size in 0..sizes {
                let rt = if post == 0 { 1 } else { 31 };
                words.push(0x0c00_8000 | q | post | (size << 10) | (11 << 5) | rt);
            }
        }
    }
    // This ST2 at line offset 48 must go slow only while a peer has a reservation.
    words.push(0x4c00_81a1);
    words
}

#[test]
fn all_widths_and_lanes_up_and_smp() {
    let words = structure_words();
    for (vcpus, guarded) in [(1, false), (2, false), (2, true)] {
        for cap in CAPS {
            let mv = build_machine(4, vcpus);
            let mj = build_machine(4, vcpus);
            let data: [u8; 768] = std::array::from_fn(|i| (i as u8).wrapping_mul(13) ^ 0xa7);
            for m in [&mv, &mj] {
                write_words(m.memory(), ENTRY_PA, &words);
                m.memory().write_gpa(Gpa(RESULT_PA), &data).unwrap();
                if guarded {
                    m.monitor()
                        .record_with::<VmmError>(1, RESULT_PA + 1024, 8, || Ok(0))
                        .unwrap()
                        .unwrap();
                }
            }
            let mut s = vectors();
            s.pc = ENTRY_PA;
            s.v[31] = 0xfedcba9876543210_0123456789abcdef;
            s.v[3] = u128::MAX;
            s.v[7] = u128::MAX;
            s.x[8] = RESULT_PA;
            s.x[9] = RESULT_PA + 64;
            s.x[10] = RESULT_PA + 128;
            s.x[11] = RESULT_PA + 256 - 4; // LD1R advances to the aligned ST2 buffer.
            s.x[12] = RESULT_PA + 448;
            s.x[13] = RESULT_PA + 512 + 48;
            let cfg = config(NullCompat);
            let mut vm = Interpreter::new(
                cfg,
                TranslationMode::SoftTlb,
                mv.vcpu_platform(0).unwrap(),
                0,
            )
            .unwrap();
            let mut jit =
                Tier1JitEngine::with_arena(cfg, mj.vcpu_platform(0).unwrap(), 0, 1 << 20).unwrap();
            jit.set_host_simd_cap(cap);
            vm.replace_state(s.clone()).unwrap();
            jit.replace_state(s).unwrap();
            for (i, &op) in words.iter().enumerate() {
                let case = format!("{op:08x} {cap:?} vcpus={vcpus} guarded={guarded}");
                assert_eq!(jit.run(1).unwrap(), vm.run(1).unwrap(), "{case}");
                assert_eq!(jit.state(), vm.state(), "{case}");
                assert_eq!(jit.state().sys.esr_el1, 0, "{case}");
                let crossing = guarded && i + 1 == words.len();
                assert_eq!(jit.stats().slow_steps, 1 + u64::from(crossing), "{case}");
                if op & LOAD == 0 {
                    assert_eq!(
                        read_bytes(mj.memory(), RESULT_PA, data.len()),
                        read_bytes(mv.memory(), RESULT_PA, data.len()),
                        "{case}"
                    );
                }
            }
        }
    }
}

#[test]
fn ld1r_and_lane_refill_at_end_of_ram() {
    for cap in CAPS {
        for size in 0..4 {
            let mut s = vectors();
            s.x[1] = 12288 - (1 << size);
            // First access is cold. A different destination on the warm hit catches a
            // dropped load even when the final element in the image is all zeroes.
            let lane = lane_op(size, (16 >> size) - 1) | (1 << 5);
            let replicate = 0x4d40_c020 | (size << 10);
            for op in [lane | LOAD, lane, replicate, replicate & !(1 << 30)] {
                let r = differential(&[op, op | POST | 1], s.clone(), NullCompat, cap, 1);
                assert_eq!(r.sys.esr_el1, 0);
                assert_eq!(r.x[1], 12288);
                if op & 0xc000 == 0xc000 {
                    assert_eq!(r.v[1], 0);
                }
            }
        }
    }
}

#[test]
fn dirty_vectors_and_st2_refill_in_one_block() {
    for cap in CAPS {
        let mut s = vectors();
        s.x[9] = 4096;
        s.x[10] = 4104;
        s.x[11] = 4096;
        s.x[12] = 4224;
        let words = [
            0x4c00_8161, // ST2 {v1.16b, v2.16b}, [x11] (cold)
            0x4d40_c122, // LD1R {v2.16b}, [x9]
            0x4d40_8542, // LD1 {v2.d}[1], [x10]
            0x0d40_0142, // LD1 {v2.b}[0], [x10]
            0x4d9f_8582, // ST1 {v2.d}[1], [x12], #8
            0x4c00_8181, // ST2 {v1.16b, v2.16b}, [x12]
        ];
        let r = differential(&words, s, NullCompat, cap, 1);
        assert_eq!(r.x[12], 4232);
    }
}

#[test]
fn structure_guards_and_writeback() {
    const WARM: u32 = 0xf940_0064; // LDR x4, [x3]
    for cap in CAPS {
        for (op, span) in [
            (0x4ddf_8420, 8),  // LD1 {v0.d}[1], [x1], #8
            (0x4d9f_8420, 8),  // ST1 {v0.d}[1], [x1], #8
            (0x4ddf_cc20, 8),  // LD1R {v0.2d}, [x1], #8
            (0x4c9f_8c20, 32), // ST2 {v0.2d, v1.2d}, [x1], #32
        ] {
            let mut s = vectors();
            s.x[3] = 4096;
            s.sys.cpacr_el1 = 0;
            let r = differential(&[WARM, op], s.clone(), NullCompat, cap, 2);
            assert_eq!((r.sys.esr_el1 >> 26, r.x[1], r.v[0]), (7, 4096, s.v[0]));

            s.sys.cpacr_el1 = 3 << 20;
            s.sys.sctlr_el1 |= 8;
            let sp = op | (31 << 5);
            s.sp_el1 = 4112;
            let r = differential(&[WARM, sp], s.clone(), NullCompat, cap, 1);
            assert_eq!(r.sp_el1, 4112 + span);
            s.sp_el1 = 4104;
            let r = differential(&[WARM, sp], s.clone(), NullCompat, cap, 2);
            assert_eq!((r.sys.esr_el1 >> 26, r.sp_el1), (0x26, 4104));

            s.x[1] = 4098;
            s.sys.sctlr_el1 |= 2;
            let r = differential(&[WARM, op], s.clone(), NullCompat, cap, 2);
            assert_eq!((r.sys.esr_el1 & 63, r.x[1]), (0x21, 4098));

            // Normal RAM with alignment checking disabled allows unaligned hits.
            s.sys.tcr_el1 = 39;
            s.sys.ttbr0_el1 = 8192;
            s.sys.mair_el1 = 255;
            s.sys.sctlr_el1 = 1;
            let r = differential(&[WARM, op], s.clone(), NullCompat, cap, 1);
            assert_eq!(r.x[1], 4098 + span);
            s.x[3] = 4088;
            s.x[1] = 4094;
            let r = differential(&[WARM, op], s, NullCompat, cap, 2);
            assert_eq!(r.x[1], 4094 + span);
        }
    }
}
