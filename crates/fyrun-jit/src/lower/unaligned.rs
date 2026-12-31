//! Unit tests for unaligned same-granule FastTLB lookups on Normal RAM.

#[cfg(test)]
mod tests {
    use crate::{JitStats, Tier1JitEngine};
    use fyrun_arm64::{CpuState, Interpreter, TranslationMode};
    use fyrun_machine_arm64::platform::RAM_BASE;
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig};
    use fyrun_types::{Gpa, GuestMemory, VmmError};

    const K4: u64 = 0xffff_ff80_0000_0000;
    const K16: u64 = 0xffff_fff0_0000_0000;
    const UBASE: u64 = 0x4000;
    const NORMAL_RW: u64 = 0x703;
    const DEV_RW: u64 = 0x707;
    const DEV_RO: u64 = 0x787;

    fn put_u64(m: &Arm64Machine, pa: u64, v: u64) -> Result<(), VmmError> {
        m.memory().write_gpa(Gpa(pa), &v.to_le_bytes())
    }
    fn put_words(m: &Arm64Machine, pa: u64, words: &[u32]) -> Result<(), VmmError> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        m.memory().write_gpa(Gpa(pa), &bytes)
    }
    fn seed_ram(m: &Arm64Machine, pa: u64, len: usize) -> Result<(), VmmError> {
        let data: Vec<u8> = (0..len).map(|i| ((i * 37 + 19) & 0xff) as u8).collect();
        m.memory().write_gpa(Gpa(pa), &data)
    }

    struct MmuFixture {
        m: Arm64Machine,
        cpu: CpuState,
        code_pa: u64,
        data0_pa: u64,
        dev_rw_pa: u64,
        dev_ro_pa: u64,
        data_va: u64,
        dev_rw_va: u64,
        dev_ro_va: u64,
        lower_va: u64,
        granule: u64,
    }

    fn setup_mmu(
        lower_16k: bool,
        upper_16k: bool,
        vcpus: u16,
        map_wrap: bool,
    ) -> Result<MmuFixture, VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 8 << 20).with_vcpus(vcpus))?;
        let base = RAM_BASE + 0x10_0000;
        let g_up = if upper_16k { 0x4000 } else { 0x1000 };
        let g_lo = if lower_16k { 0x4000 } else { 0x1000 };
        let (code_pa, data0_pa, data1_pa) = (base + 0x10_0000, base + 0x11_0000, base + 0x12_0000);
        let (dev_rw_pa, dev_ro_pa, lower_pa) =
            (base + 0x13_0000, base + 0x14_0000, base + 0x15_0000);
        let (wrap_hi_pa, wrap_lo_pa) = (base + 0x16_0000, base + 0x17_0000);
        for (pa, sz) in [
            (data0_pa, g_up),
            (data1_pa, g_up),
            (lower_pa, g_lo * 2),
            (dev_rw_pa, g_up),
            (dev_ro_pa, g_up),
            (wrap_hi_pa, 0x1000),
            (wrap_lo_pa, 0x1000),
        ] {
            seed_ram(&m, pa, sz as usize)?;
        }
        let ttbr1 = base;
        let l3_up = if upper_16k {
            put_u64(&m, ttbr1, (base + 0x4000) | 3)?;
            base + 0x4000
        } else {
            put_u64(&m, ttbr1, (base + 0x1000) | 3)?;
            put_u64(&m, base + 0x1000, (base + 0x2000) | 3)?;
            if map_wrap {
                put_u64(&m, ttbr1 + 511 * 8, (base + 0x3000) | 3)?;
                put_u64(&m, base + 0x3000 + 511 * 8, (base + 0x4000) | 3)?;
                put_u64(&m, base + 0x4000 + 511 * 8, wrap_hi_pa | NORMAL_RW)?;
            }
            base + 0x2000
        };
        for (i, d) in [
            code_pa | NORMAL_RW,
            data0_pa | NORMAL_RW,
            data1_pa | NORMAL_RW,
            dev_rw_pa | DEV_RW,
            dev_ro_pa | DEV_RO,
        ]
        .into_iter()
        .enumerate()
        {
            put_u64(&m, l3_up + (i as u64) * 8, d)?;
        }
        let ttbr0 = base + 0x2_0000;
        let (l3_lo, lower_va) = if lower_16k {
            put_u64(&m, ttbr0, (ttbr0 + 0x4000) | 3)?;
            (ttbr0 + 0x4000, 0x1_0000)
        } else {
            put_u64(&m, ttbr0, (ttbr0 + 0x1000) | 3)?;
            put_u64(&m, ttbr0 + 0x1000, (ttbr0 + 0x2000) | 3)?;
            if map_wrap {
                put_u64(&m, ttbr0 + 0x2000, wrap_lo_pa | NORMAL_RW)?;
            }
            (ttbr0 + 0x2000, UBASE)
        };
        put_u64(&m, l3_lo + 4 * 8, lower_pa | NORMAL_RW)?;
        put_u64(&m, l3_lo + 5 * 8, (lower_pa + g_lo) | NORMAL_RW)?;
        let kbase = if upper_16k { K16 } else { K4 };
        let t0sz = if lower_16k { 28 } else { 25 };
        let t1sz = if upper_16k { 28 } else { 25 };
        let (tg0, tg1) = (if lower_16k { 2 } else { 0 }, if upper_16k { 1 } else { 2 });
        let mut cpu = CpuState {
            pc: kbase,
            sp_el1: kbase + g_up + 0x800,
            ..Default::default()
        };
        (cpu.sys.sctlr_el1, cpu.sys.mair_el1, cpu.sys.cpacr_el1) = (1, 0x00ff, 3 << 20);
        cpu.sys.tcr_el1 = (2 << 32) | (tg1 << 30) | (t1sz << 16) | (tg0 << 14) | t0sz;
        (cpu.sys.ttbr0_el1, cpu.sys.ttbr1_el1, cpu.sys.vbar_el1) = (ttbr0, ttbr1, kbase + 0x800);
        Ok(MmuFixture {
            m,
            cpu,
            code_pa,
            data0_pa,
            dev_rw_pa,
            dev_ro_pa,
            data_va: kbase + g_up,
            dev_rw_va: kbase + 3 * g_up,
            dev_ro_va: kbase + 4 * g_up,
            lower_va,
            granule: g_up,
        })
    }

    fn run_parity(
        f: &MmuFixture,
        cpu: CpuState,
        words: &[u32],
        warm: u64,
        hot: u64,
    ) -> Result<(CpuState, JitStats, JitStats), VmmError> {
        put_words(&f.m, f.code_pa, words)?;
        let cfg = f.m.config().exec_config;
        let mut jit = Tier1JitEngine::new(cfg, f.m.vcpu_platform(0)?, 0)?;
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, f.m.vcpu_platform(0)?, 0)?;
        let mut snap = vec![0u8; f.granule as usize];
        f.m.memory().read_gpa(Gpa(f.data0_pa), &mut snap)?;
        jit.replace_state(cpu.clone())?;
        vm.replace_state(cpu)?;
        let o1 = jit.run(warm)?;
        let s_warm = jit.stats();
        let o2 = if hot != 0 { jit.run(hot)? } else { o1 };
        let s_hot = jit.stats();
        let mut jit_data = vec![0u8; f.granule as usize];
        f.m.memory().read_gpa(Gpa(f.data0_pa), &mut jit_data)?;
        f.m.memory().write_gpa(Gpa(f.data0_pa), &snap)?;
        put_words(&f.m, f.code_pa, words)?;
        let (v1, v2) = (vm.run(warm)?, if hot != 0 { vm.run(hot)? } else { o1 });
        assert_eq!((o1, o2), (v1, if hot != 0 { v2 } else { v1 }));
        assert_eq!(jit.state(), vm.state());
        let mut vm_data = vec![0u8; f.granule as usize];
        f.m.memory().read_gpa(Gpa(f.data0_pa), &mut vm_data)?;
        assert_eq!(jit_data, vm_data);
        Ok((jit.state().clone(), s_warm, s_hot))
    }

    // Warm FastTLB on `warm_va` (asserting fast_hits >= 1), then verify `insn` on `test_va`.
    fn run_warm_tlb(
        f: &MmuFixture,
        mut cpu: CpuState,
        (warm_va, test_va): (u64, u64),
        insn: u32,
        (expect_hit, expect_fault): (bool, bool),
    ) -> Result<CpuState, VmmError> {
        (cpu.x[0], cpu.x[1]) = (warm_va, test_va);
        let words = [0xf940_0004, 0xf940_0005, insn, 0xd503_201f];
        let (st, sw, sa) = run_parity(f, cpu, &words, 2, if expect_fault { 1 } else { 2 })?;
        assert!(sw.fast_hits >= 1, "expected warm FastTLB hit");
        assert_eq!(
            (sa.slow_steps - sw.slow_steps, sa.fast_hits - sw.fast_hits),
            if expect_hit { (0, 1) } else { (1, 0) }
        );
        Ok(st)
    }

    #[test]
    fn unaligned_normal_ram_4k_16k_and_mixed_hit_natively_with_zero_slow_steps()
    -> Result<(), VmmError> {
        let prog = [
            0x7861_7854u32, // LDRH W20, [X2, X1, LSL #1] (Alpine gzip hot insn, odd X2)
            0x7900_0043,    // STRH W3, [X2]
            0x7940_0044,    // LDRH W4, [X2]
            0x7980_0045,    // LDRSH X5, [X2]
            0xb900_0443,    // STR W3, [X2, #4]
            0xb940_0446,    // LDR W6, [X2, #4]
            0xb980_0447,    // LDRSW X7, [X2, #4]
            0xf900_0843,    // STR X3, [X2, #16] (memory_run fallback with unaligned X2)
            0xf940_0848,    // LDR X8, [X2, #16]
            0xf802_3043,    // STUR X3, [X2, #35]
            0xf842_3049,    // LDUR X9, [X2, #35]
            0xa903_0c43,    // STP X3, X3, [X2, #48]
            0xa943_2c4a,    // LDP X10, X11, [X2, #48]
            0x7800_3c43,    // STRH W3, [X2, #3]! (pre)
            0x7840_344c,    // LDRH W12, [X2], #3 (post)
            0xf840_344d,    // LDR X13, [X2], #3 (post)
            0xf81f_7c43,    // STR X3, [X2, #-9]! (pre, restores X2)
            0x3d80_2040,    // STR Q0, [X2, #128]
            0x3dc0_2041,    // LDR Q1, [X2, #128]
            0xad05_0440,    // STP Q0, Q1, [X2, #160]
            0xad45_0c42,    // LDP Q2, Q3, [X2, #160]
            0xf940_026e,    // LDR X14, [X19] (lower half TTBR0 in mixed test)
            0x17ff_ffea,    // B -88
        ];
        for (lower_16k, upper_16k) in [(false, false), (true, true), (false, true), (true, false)] {
            let f = setup_mmu(lower_16k, upper_16k, 1, false)?;
            let mut cpu = f.cpu.clone();
            (cpu.x[1], cpu.x[2], cpu.x[3]) = (3, f.data_va + 0x101, 0xfeed_face_8001_8002);
            (cpu.x[19], cpu.v[0]) = (f.lower_va + 0x13, 0x1122_3344_5566_7788_99aa_bbcc_ddee_ff01);
            let n = prog.len() as u64;
            let (_, s_warm, s_hot) = run_parity(&f, cpu, &prog, n, n * 4)?;
            assert_eq!(s_hot.slow_steps - s_warm.slow_steps, 0);
            assert!(s_hot.fast_hits - s_warm.fast_hits >= 4 * 22);
        }
        Ok(())
    }

    #[test]
    fn warm_tlb_cross_page_wraparound_and_tbi_mixed_granule_parity() -> Result<(), VmmError> {
        let f4 = setup_mmu(false, false, 1, true)?;
        for (off, insn) in [
            (0xfff, 0x7940_0026),
            (0xffe, 0xb940_0026),
            (0xff8, 0xa940_1c26),
        ] {
            let addrs = (f4.data_va, f4.data_va + off);
            run_warm_tlb(&f4, f4.cpu.clone(), addrs, insn, (false, false))?;
        }
        // Warm top-page FastTLB, then verify u64::MAX wrap-around (4B LDR & 16B LDP) misses cleanly.
        for (va, insn) in [(u64::MAX - 1, 0xb940_0026), (u64::MAX - 7, 0xa940_1c26)] {
            let st = run_warm_tlb(&f4, f4.cpu.clone(), (!0xfff, va), insn, (false, false))?;
            assert_ne!(st.x[6], 0);
        }
        // TBI-tagged (VA[63:56]!=0) mixed 4K-lower/16K-upper: bit 63 opposite VA[55], warm hit vs miss.
        let fm = setup_mmu(false, true, 1, false)?;
        let mut tbi = fm.cpu.clone();
        tbi.sys.tcr_el1 |= (1 << 37) | (1 << 38); // TBI0 | TBI1
        let tag_lo = 0xab00_0000_0000_0000 | fm.lower_va; // VA[63]=1, VA[55]=0 (4K)
        let tag_hi = 0x5a00_0000_0000_0000 | (fm.data_va & 0x00ff_ffff_ffff_ffff); // VA[63]=0, VA[55]=1 (16K)
        for (warm, test, insn, hit) in [
            (tag_lo, tag_lo + 0xff9, 0xb940_0026, true),
            (tag_lo, tag_lo + 0xffe, 0xb940_0026, false),
            (tag_hi, tag_hi + 0x3fef, 0xa940_1c26, true),
            (tag_hi, tag_hi + 0x3ff8, 0xa940_1c26, false),
        ] {
            run_warm_tlb(&fm, tbi.clone(), (warm, test), insn, (hit, false))?;
        }
        Ok(())
    }

    #[test]
    fn alignment_faults_sctlr_a_mmu_off_device_sp_and_warm_ordered_preserved()
    -> Result<(), VmmError> {
        let f = setup_mmu(false, false, 1, false)?;
        let mut c = f.cpu.clone();
        (c.sys.sctlr_el1, c.x[1]) = (3, f.data_va + 1); // SCTLR.M=1, A=1
        let (st, _, _) = run_parity(&f, c, &[0xb940_0024], 1, 0)?;
        assert_eq!((st.sys.esr_el1 >> 26, st.sys.esr_el1 & 0x3f), (0x25, 0x21));

        let mut c = f.cpu.clone();
        (c.sys.sctlr_el1, c.pc, c.x[1]) = (0, f.code_pa, f.data0_pa + 1); // MMU OFF
        let (st, _, _) = run_parity(&f, c, &[0xb940_0024], 1, 0)?;
        assert_eq!((st.sys.esr_el1 >> 26, st.sys.esr_el1 & 0x3f), (0x25, 0x21));

        // Warm FastTLB ordered LDAR/STLR/LDAPR/LDAPUR/STLUR with MMU ON && SCTLR.A==0 -> DFSC=0x21.
        for insn in [
            0xc8df_fc26,
            0xc89f_fc22,
            0xf8bf_c026,
            0xd940_0026,
            0xd900_0022,
        ] {
            let mut oc = f.cpu.clone();
            oc.x[2] = 0x1234_5678_9abc_def0;
            let st = run_warm_tlb(&f, oc, (f.data_va, f.data_va + 1), insn, (false, true))?;
            assert_eq!((st.sys.esr_el1 >> 26, st.sys.esr_el1 & 0x3f), (0x25, 0x21));
        }

        // Device memory (RW & RO) with SCTLR.A==0 -> Priority 25 Device Alignment Fault, untouched.
        for (va, pa, insn) in [
            (f.dev_rw_va, f.dev_rw_pa, 0xb900_0022),
            (f.dev_ro_va, f.dev_ro_pa, 0xb900_0022),
            (f.dev_rw_va, f.dev_rw_pa, 0xb940_0024),
        ] {
            let (mut before, mut after) = ([0u8; 16], [0u8; 16]);
            f.m.memory().read_gpa(Gpa(pa), &mut before)?;
            let mut c = f.cpu.clone();
            (c.x[1], c.x[2]) = (va + 1, 0xdead_beef);
            let (st, _, _) = run_parity(&f, c, &[insn], 1, 0)?;
            assert_eq!((st.sys.esr_el1 >> 26, st.sys.esr_el1 & 0x3f), (0x25, 0x21));
            f.m.memory().read_gpa(Gpa(pa), &mut after)?;
            assert_eq!(before, after);
        }

        let mut c = f.cpu.clone();
        (c.sys.sctlr_el1, c.sp_el1) = (9, f.data_va + 4); // SCTLR.SA=1 misaligned SP
        let (st, _, _) = run_parity(&f, c, &[0xb940_03e4], 1, 0)?;
        assert_eq!(st.sys.esr_el1 >> 26, 0x26);
        Ok(())
    }

    #[test]
    fn unaligned_smc_store_into_code_page_evicts_and_matches_interpreter() -> Result<(), VmmError> {
        let f = setup_mmu(false, false, 1, false)?;
        let prog = [
            0x9100_0400,
            0x1400_0001,
            0x7900_0022,
            0xd503_3fdf,
            0x17ff_fffc,
        ];
        let mut c = f.cpu.clone();
        (c.x[1], c.x[2]) = (K4 + 1, 0x001c);
        let (st, _, _) = run_parity(&f, c, &prog, 6, 0)?;
        assert_eq!(st.x[0], 8);
        Ok(())
    }

    #[test]
    fn smp_lockfree_unaligned_native_and_reserved_reuse_store_coherence() -> Result<(), VmmError> {
        let f = setup_mmu(false, false, 2, false)?;
        let lf = [
            0xb940_0024,
            0x1100_0484,
            0xb900_0024,
            0xf100_0442,
            0x54ff_ff81,
        ];
        put_words(&f.m, f.code_pa, &lf)?;
        put_words(&f.m, f.code_pa + 0x80, &[0xb940_0024, 0xb940_0025])?;
        let mut c0 = f.cpu.clone();
        (c0.x[1], c0.x[2]) = (f.data_va + 0x3e, 32);
        let cfg = f.m.config().exec_config;
        let mut j0 = Tier1JitEngine::new(cfg, f.m.vcpu_platform(0)?, 0)?;
        j0.replace_state(c0)?;
        assert_eq!(j0.run(5)?.retired, 5);
        let warm = j0.stats();
        assert_eq!(j0.run(155)?.retired, 155);
        assert_eq!(j0.stats().slow_steps - warm.slow_steps, 0);
        assert!(j0.stats().fast_hits - warm.fast_hits >= 60);

        // Part B: vCPU 1 reserves 64B line +0x40 (`StoreGuard::Smp`). Warm vCPU 0's FastTLB on
        // `data_va`, then enter 4x-unrolled self-loop (budget=20) at straddling +0x3e -> reuse_store bails!
        let mut j1 = Tier1JitEngine::new(cfg, f.m.vcpu_platform(1)?, 1)?;
        put_words(&f.m, f.code_pa + 0x100, &[0xc85f_7c24, 0xc805_7c23])?; // LDXR; STXR
        let mut c1 = f.cpu.clone();
        (c1.pc, c1.x[1], c1.x[3]) = (K4 + 0x100, f.data_va + 0x40, 0xaaaa_bbbb_cccc_dddd);
        j1.replace_state(c1)?;
        assert_eq!(j1.run(1)?.retired, 1);

        let mut w0 = f.cpu.clone();
        (w0.pc, w0.x[1]) = (K4 + 0x80, f.data_va);
        j0.replace_state(w0)?;
        assert_eq!(j0.run(2)?.retired, 2); // warms data_va (rd_tag & wr_tag)
        let pre = j0.stats();
        assert!(pre.fast_hits >= 1);

        let cpu = j0.vm.native_entry().cpu;
        (cpu.pc, cpu.x[1], cpu.x[2]) = (K4, f.data_va + 0x3e, 4);
        assert_eq!(j0.run(20)?.retired, 20); // budget=20 enters 4x self_loop -> reuse_store guard!
        let post = j0.stats();
        assert_eq!(post.slow_steps - pre.slow_steps, 1);
        assert!(post.native_retired > pre.native_retired && post.fast_hits > pre.fast_hits);

        assert_eq!(j1.run(1)?.retired, 1);
        assert_eq!(j1.state().x[5], 1); // reservation on line +0x40 cleared by slow store
        Ok(())
    }
}
