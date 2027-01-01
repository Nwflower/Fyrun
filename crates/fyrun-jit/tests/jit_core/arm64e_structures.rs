use super::*;

#[path = "arm64e_lanes.rs"]
mod lanes;

#[test]
fn ld2_interleaved_structures() {
    let fill_pattern = |s: &mut CpuState, addr: u64, words: &[u32]| {
        let mut bus = image(words);
        for (i, b) in bus.ram[addr as usize..addr as usize + 32]
            .iter_mut()
            .enumerate()
        {
            *b = (i as u8).wrapping_mul(13).wrapping_add(0x37);
        }
        let cfg = config(NullCompat);
        (bus, cfg, s.clone())
    };
    let run_ld2 = |words: &[u32], state: CpuState, addr: u64, cap: HostSimdCap, cold: u64| {
        let (mut bus, cfg, s) = fill_pattern(&mut state.clone(), addr, words);
        if s.sys.sctlr_el1 & 1 != 0 {
            bus.ram[8192..8200].copy_from_slice(&0x401u64.to_le_bytes());
        }
        let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
        let mut vm = Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
        jit.set_host_simd_cap(cap);
        vm.replace_state(s.clone()).unwrap();
        jit.replace_state(s).unwrap();
        let n = words.len() as u64;
        assert_eq!(
            jit.run(n).unwrap(),
            vm.run(n).unwrap(),
            "{words:x?} {cap:?}"
        );
        assert_eq!(jit.state(), vm.state(), "{words:x?} {cap:?}");
        assert_eq!(jit.stats().slow_steps, cold, "{words:x?} {cap:?}");
        vm.state().clone()
    };

    // All 7 valid LD2 shapes, post = None and Some(31), Auto and Sse2, plus rt = 31 wraparound.
    for (q, size) in [
        (0, 0),
        (0, 1),
        (0, 2),
        (1 << 30, 0),
        (1 << 30, 1),
        (1 << 30, 2),
        (1 << 30, 3),
    ] {
        for post in [0, 0x009f_0000] {
            for rt in [0u32, 31] {
                let op = 0x0c40_8020 | q | post | (size << 10) | rt;
                let rt2 = ((rt + 1) & 31) as usize;
                for cap in [HostSimdCap::Auto, HostSimdCap::Sse2] {
                    let mut s = vectors();
                    // Non-zero upper 64 bits on both destinations to verify D-form zero-extension.
                    s.v[rt as usize] = 0xdead_beef_cafe_babe_1122_3344_5566_7788;
                    s.v[rt2] = 0xfeed_face_0bad_f00d_8877_6655_4433_2211;
                    let r = run_ld2(&[0xf940_0024, op], s.clone(), 4096, cap, 1);
                    if q == 0 {
                        assert_eq!(r.v[rt as usize] >> 64, 0, "D-form high64 rt");
                        assert_eq!(r.v[rt2] >> 64, 0, "D-form high64 rt2");
                    }
                    let expected_rn = if post != 0 {
                        4096 + if q == 0 { 16 } else { 32 }
                    } else {
                        4096
                    };
                    assert_eq!(r.x[1], expected_rn);
                }
            }
        }
    }

    // Non-64B-aligned offsets (16, 32, 48) and 4-byte-aligned offset (4) must hit natively.
    for off in [4u64, 16, 32, 48] {
        let mut s = vectors();
        s.x[1] = 4096 + off;
        // LD2 {v0.4s, v1.4s}, [x1]
        run_ld2(
            &[0xf940_03e4, 0x4c40_8820],
            s,
            4096 + off,
            HostSimdCap::Auto,
            1,
        );
    }

    // Cold LD2 itself refills the full 32-byte span so a second LD2 hits with 0 extra slow steps.
    {
        let s = vectors();
        run_ld2(&[0x4c40_8820, 0x4c40_8820], s, 4096, HostSimdCap::Auto, 1);
    }

    // With MMU on and SCTLR.A = 0, unaligned LD2.4S hits natively without faulting.
    {
        let mut s = vectors();
        s.sys.tcr_el1 = 39;
        s.sys.ttbr0_el1 = 8192;
        s.sys.mair_el1 = 255;
        s.sys.sctlr_el1 |= 1;
        s.x[1] = 4096 + 2;
        run_ld2(
            &[0xf940_03e4, 0x4c40_8820],
            s,
            4096 + 2,
            HostSimdCap::Auto,
            1,
        );
    }

    // Valid SP-based LD2 with post-index writeback (SP += 32).
    for cap in [HostSimdCap::Auto, HostSimdCap::Sse2] {
        let mut s = vectors();
        s.sp_el1 = 4096 + 16;
        let r = run_ld2(&[0xf940_03e4, 0x4cdf_8be0], s, 4096 + 16, cap, 1);
        assert_eq!(r.sp_el1, 4096 + 48);
    }

    // Page-crossing LD2 (4096 - 16) falls back cleanly to slow path and matches interpreter.
    for cap in [HostSimdCap::Auto, HostSimdCap::Sse2] {
        let mut s = vectors();
        s.x[1] = 4096 - 16;
        let op = 0x4cdf_8820; // LD2 {v0.4s, v1.4s}, [x1], #32
        let r = run_ld2(&[0xf940_0024, op], s, 4096 - 16, cap, 2);
        assert_eq!(r.x[1], 4096 + 16);
    }

    // CPACR_EL1 == 0 FP trap: no vector modification or writeback.
    {
        let mut s = vectors();
        s.sys.cpacr_el1 = 0;
        let before_v0 = s.v[0];
        let before_v1 = s.v[1];
        let r = run_ld2(&[0x4cdf_8820], s, 4096, HostSimdCap::Auto, 1);
        assert_eq!(
            (r.sys.esr_el1 >> 26, r.x[1], r.v[0], r.v[1]),
            (7, 4096, before_v0, before_v1)
        );
    }

    // SP alignment fault: no vector modification or SP writeback.
    {
        let mut s = vectors();
        s.sp_el1 = 4096 + 8;
        s.sys.sctlr_el1 |= 8;
        let before_v0 = s.v[0];
        let before_v1 = s.v[1];
        let r = run_ld2(&[0x4cdf_8be0], s, 4096, HostSimdCap::Auto, 1);
        assert_eq!(
            (r.sys.esr_el1 >> 26, r.sp_el1, r.v[0], r.v[1]),
            (0x26, 4096 + 8, before_v0, before_v1)
        );
    }

    // Element alignment fault when MMU off / SCTLR.A = 1: zero partial write or writeback.
    {
        let mut s = vectors();
        s.x[1] = 4096 + 2; // misaligned for .4S (elem=4)
        let before_v0 = s.v[0];
        let before_v1 = s.v[1];
        let r = run_ld2(&[0xf940_03e4, 0x4cdf_8820], s, 4096, HostSimdCap::Auto, 2);
        assert_eq!(
            (r.sys.esr_el1 & 63, r.x[1], r.v[0], r.v[1]),
            (0x21, 4096 + 2, before_v0, before_v1)
        );
    }

    // Unmapped faulting address with MMU on: zero partial write or writeback.
    {
        let mut s = vectors();
        s.sys.tcr_el1 = 39;
        s.sys.ttbr0_el1 = 8192;
        s.sys.mair_el1 = 255;
        s.sys.sctlr_el1 |= 1;
        s.x[1] = 0x2000_0000;
        let before_v0 = s.v[0];
        let before_v1 = s.v[1];
        let r = run_ld2(&[0x4cdf_8820], s, 4096, HostSimdCap::Auto, 1);
        assert_eq!(
            (r.sys.esr_el1 >> 26, r.x[1], r.v[0], r.v[1]),
            (0x25, 0x2000_0000, before_v0, before_v1)
        );
    }

    // Multi-register siblings and register post-index forms stay on the slow path.
    for other in [
        0x4c82_8820, // ST2 {v0.4s, v1.4s}, [x1], x2
        0x4c40_4820, // LD3 {v0.4s, v1.4s, v2.4s}, [x1]
        0x4c40_0820, // LD4 {v0.4s..v3.4s}, [x1]
        0x4cc2_8820, // LD2 {v0.4s, v1.4s}, [x1], x2
        0x4dc2_8020, // LD1 {v0.s}[2], [x1], x2
        0x4d82_8020, // ST1 {v0.s}[2], [x1], x2
        0x4dc2_c820, // LD1R {v0.4s}, [x1], x2
        0x4d60_c820, // LD2R {v0.4s, v1.4s}, [x1] (replicate: true)
    ] {
        check(&[0xf940_0024, other], vectors(), NullCompat, 2);
    }
}

fn ld1_st1_word(load: bool, q: u32, post: bool, count_op: u32, size: u32, rn: u32, rt: u32) -> u32 {
    (q << 30)
        | 0x0c00_0000
        | (u32::from(post) << 23)
        | (u32::from(load) << 22)
        | (if post { 0x1f } else { 0 } << 16)
        | (count_op << 12)
        | (size << 10)
        | (rn << 5)
        | rt
}

#[test]
fn multi_register_ld1_st1() {
    // count = 2 (op=10), 3 (op=6), 4 (op=2); q=0 (8B) and q=1 (16B); post=None/Some(31).
    for (count, count_op) in [(2u32, 10u32), (3, 6), (4, 2)] {
        for q in [0u32, 1] {
            let bytes = 8u64 << q;
            for post in [false, true] {
                for off in [16u64, 32, 48] {
                    for rt in [0u32, 30] {
                        let st1 = ld1_st1_word(false, q, post, count_op, 2, 1, rt);
                        let ld1 = ld1_st1_word(true, q, post, count_op, 2, 3, rt);
                        let mut s = vectors();
                        s.v[30] = 0x0102030405060708_1112131415161718;
                        s.v[31] = 0x2122232425262728_3132333435363738;
                        s.x[1] = 4096 + off;
                        s.x[3] = 4096 + off;
                        // Warm page 4096 first so ST1/LD1 execute with zero slow exits.
                        let words = [0xf940_0024, st1, ld1];
                        let r = check(&words, s.clone(), NullCompat, 1);
                        let want_post = if post { count as u64 * bytes } else { 0 };
                        assert_eq!(r.x[1], 4096 + off + want_post);
                        assert_eq!(r.x[3], 4096 + off + want_post);
                        if q == 0 {
                            for i in 0..count {
                                let reg = ((rt + i) & 31) as usize;
                                assert_eq!(r.v[reg] >> 64, 0, "count={count} rt={rt} i={i}");
                            }
                        }
                    }
                }
                // Warm run of pure multi-reg LD1/ST1 with non-64B alignment -> 0 extra slow exits.
                let bus = image(&[
                    ld1_st1_word(false, q, post, count_op, 2, 1, 0),
                    ld1_st1_word(true, q, post, count_op, 2, 3, 4),
                    0xf100_04a5, // SUBS X5, X5, #1
                    0x54ff_ffa1, // B.NE -12
                ]);
                let mut s = vectors();
                s.x[1] = 4096 + 16;
                s.x[3] = 4096 + 16;
                s.x[5] = 2;
                let mut jit = Tier1JitEngine::with_arena(
                    config(NullCompat),
                    LeaseBus::from_bus(&bus),
                    0,
                    65536,
                )
                .unwrap();
                jit.replace_state(s).unwrap();
                assert_eq!(jit.run(4).unwrap().retired, 4);
                let cold = jit.stats().slow_steps;
                assert_eq!(cold, 1);
                assert_eq!(jit.run(4).unwrap().retired, 4);
                assert_eq!(
                    jit.stats().slow_steps - cold,
                    0,
                    "count={count} q={q} post={post}"
                );
                let st1_wrap = ld1_st1_word(false, q, post, count_op, 2, 1, 30);
                let ld1_wrap = ld1_st1_word(true, q, post, count_op, 2, 3, 30);
                let mut s_cmp = vectors();
                s_cmp.v[30] = 0xaabbccddeeff0011_2233445566778899;
                s_cmp.v[31] = 0x1122334455667788_99aabbccddeeff00;
                s_cmp.x[1] = 4096 + 16;
                s_cmp.x[3] = 4096 + 16;
                check(&[st1_wrap, ld1_wrap], s_cmp, NullCompat, 1);
            }
            // Page-crossing address (4096 - 16) falls back cleanly and matches Interpreter.
            let mut s = vectors();
            s.x[1] = 8192 - 16;
            s.x[3] = 8192 - 16;
            let st1 = ld1_st1_word(false, q, true, count_op, 2, 1, 30);
            let ld1 = ld1_st1_word(true, q, true, count_op, 2, 3, 30);
            let expected_slow = if count == 2 && q == 0 { 1 } else { 2 };
            check(&[0xf940_0024, st1], s.clone(), NullCompat, expected_slow);
            check(&[0xf940_0064, ld1], s, NullCompat, expected_slow);
        }
    }

    // CPACR_EL1 == 0 FP trap: no guest state or memory change.
    let mut fp_off = vectors();
    fp_off.sys.cpacr_el1 = 0;
    let st1_4q = ld1_st1_word(false, 1, true, 2, 2, 1, 0);
    let ld1_4q = ld1_st1_word(true, 1, true, 2, 2, 1, 0);
    let r = check(&[st1_4q], fp_off.clone(), NullCompat, 1);
    assert_eq!((r.sys.esr_el1 >> 26, r.x[1]), (7, fp_off.x[1]));
    let r = check(&[ld1_4q], fp_off.clone(), NullCompat, 1);
    assert_eq!((r.sys.esr_el1 >> 26, r.x[1]), (7, fp_off.x[1]));

    // SP alignment fault and aligned SP post-index writeback.
    let st1_sp = ld1_st1_word(false, 1, true, 2, 2, 31, 0);
    let mut sp_bad = vectors();
    sp_bad.sp_el1 = 4096 + 8;
    sp_bad.sys.sctlr_el1 = 8;
    let r = check(&[st1_sp], sp_bad.clone(), NullCompat, 1);
    assert_eq!((r.sys.esr_el1 >> 26, r.sp_el1), (0x26, sp_bad.sp_el1));
    let mut sp_ok = vectors();
    sp_ok.sp_el1 = 4096 + 16;
    sp_ok.sys.sctlr_el1 = 8;
    let r = check(&[st1_sp], sp_ok, NullCompat, 1);
    assert_eq!(r.sp_el1, 4096 + 80);

    // Read-only page ST1 permission fault: zero partial stores and zero post-index writeback.
    {
        let mut bus = Bus::new(24576);
        // Code at 0x0000, RW L3 page at 0x1000, RO L3 page at 0x2000; L1=0x3000, L2=0x4000, L3=0x5000.
        bus.ram[0..4].copy_from_slice(&st1_4q.to_le_bytes());
        bus.ram[0x2000..0x2040].fill(0x5a);
        bus.ram[0x3000..0x3008].copy_from_slice(&0x4003u64.to_le_bytes());
        bus.ram[0x4000..0x4008].copy_from_slice(&0x5003u64.to_le_bytes());
        // L3 entry 0 (0x0000): RW RAM; entry 1 (0x1000): RW RAM; entry 2 (0x2000): RO RAM (AP=0b10).
        bus.ram[0x5000..0x5008].copy_from_slice(&0x0403u64.to_le_bytes());
        bus.ram[0x5008..0x5010].copy_from_slice(&0x1403u64.to_le_bytes());
        bus.ram[0x5010..0x5018].copy_from_slice(&0x2483u64.to_le_bytes());
        let mut s = vectors();
        s.x[1] = 0x2000;
        s.sys.tcr_el1 = 25;
        s.sys.ttbr0_el1 = 0x3000;
        s.sys.mair_el1 = 0xff;
        s.sys.sctlr_el1 = 1;
        let cfg = config(NullCompat);
        let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
        let mut vm = Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
        vm.replace_state(s.clone()).unwrap();
        jit.replace_state(s.clone()).unwrap();
        assert_eq!(jit.run(1).unwrap(), vm.run(1).unwrap());
        assert_eq!(jit.state(), vm.state());
        assert_eq!(jit.state().x[1], s.x[1]);
        assert_eq!(jit.state().sys.esr_el1 >> 26, 0x25);
        assert_eq!(jit.platform().to_bytes()[0x2000..0x2040], [0x5a; 64]);
    }

    // Compiled-code-page ST1 SMC eviction: overwrite live instructions with ST1 {v0..v3.4s}.
    {
        let mut target_fn = [0xd503_201fu32; 16];
        target_fn[..2].copy_from_slice(&[0xd280_0020, 0xd65f_03c0]); // MOV X0, #1; RET
        let mut patched_fn = [0xd503_201fu32; 16];
        patched_fn[..2].copy_from_slice(&[0xd280_0540, 0xd65f_03c0]); // MOV X0, #42; RET
        let mut s = vectors();
        for i in 0..4 {
            let chunk = &patched_fn[i * 4..i * 4 + 4];
            let mut buf = [0u8; 16];
            for (dst, w) in buf.as_chunks_mut::<4>().0.iter_mut().zip(chunk) {
                dst.copy_from_slice(&w.to_le_bytes());
            }
            s.v[i] = u128::from_le_bytes(buf);
        }
        let mut code = vec![0x9400_0003, st1_4q, 0x9400_0001]; // BL +12; ST1; BL +4
        code.extend(target_fn);
        s.x[1] = 12; // overwrite target_fn inside the same code page
        let r = check(&code, s, NullCompat, 1);
        assert_eq!(r.x[0], 42);
    }
}

#[test]
fn structure_store_exclusive_monitor() {
    use fyrun_types::{Gpa, GuestMemory};
    let st1_4q = ld1_st1_word(false, 1, false, 2, 2, 2, 0); // st1 {v0..v3.4s}, [x2]
    let st1_2q = ld1_st1_word(false, 1, false, 10, 2, 2, 0); // st1 {v0,v1.4s}, [x2]
    let st2 = 0x4c00_8041; // ST2 {v1.16b, v2.16b}, [x2]
    let lane = 0x4d00_8441; // ST1 {v1.d}[1], [x2]
    let cases = [
        (st1_4q, 0u64, 0u64, 1u64), // 64B aligned, same line -> invalidated
        (st1_4q, 0, 64, 0),         // 64B aligned, different line -> preserved (fast hit!)
        (st1_4q, 32, 64, 1),        // cross-stripe into reserved line -> invalidated
        (st1_2q, 16, 64, 0),        // [16,48) fits first line -> preserved (fast hit!)
        (st1_2q, 48, 64, 1),        // [48,80) crosses into reserved line -> invalidated
        (st2, 0, 0, 1),
        (st2, 32, 64, 0),
        (st2, 48, 64, 1),
        (lane, 0, 0, 1),
        (lane, 56, 64, 0),
    ];
    for vcpus in [1, 2] {
        for (store, store_off, res_off, want_fail) in cases {
            // Warm page, LDXR X3,[X1], structure store [X2], STXR W4,X5,[X1].
            let words = [0xf940_0028, 0xc85f_7c23, store, 0xc804_7c25];
            let mv = build_machine(4, vcpus);
            let mj = build_machine(4, vcpus);
            let mut s = vectors();
            s.pc = ENTRY_PA;
            s.x[1] = RESULT_PA + res_off;
            s.x[2] = RESULT_PA + store_off;
            s.x[5] = 0xdead_beef;
            for mem in [mv.memory(), mj.memory()] {
                write_words(mem, ENTRY_PA, &words);
                mem.write_gpa(Gpa(RESULT_PA), &[0xa5; 128]).unwrap();
            }
            let cfg = config(NullCompat);
            let mut vm = Interpreter::new(
                cfg,
                TranslationMode::SoftTlb,
                mv.vcpu_platform(0).unwrap(),
                0,
            )
            .unwrap();
            let mut jit =
                Tier1JitEngine::with_arena(cfg, mj.vcpu_platform(0).unwrap(), 0, 65536).unwrap();
            vm.replace_state(s.clone()).unwrap();
            jit.replace_state(s).unwrap();
            assert_eq!(vm.run(4).unwrap(), jit.run(4).unwrap());
            assert_eq!(jit.state(), vm.state());
            assert_eq!(
                jit.state().x[4],
                want_fail,
                "store_off={store_off} res_off={res_off}"
            );
            let (mut rv, mut rj) = ([0u8; 128], [0u8; 128]);
            mv.memory().read_gpa(Gpa(RESULT_PA), &mut rv).unwrap();
            mj.memory().read_gpa(Gpa(RESULT_PA), &mut rj).unwrap();
            assert_eq!(rv, rj);
        }
    }
}
