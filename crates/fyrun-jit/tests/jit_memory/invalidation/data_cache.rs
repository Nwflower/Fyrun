use super::*;

const CIVAC: u32 = 0xd50b_7e21;
const CVAC: u32 = 0xd50b_7a21;
const CVAU: u32 = 0xd50b_7b21;
const IVAC: u32 = 0xd508_7621;
const CMP: u32 = 0xf100_041f; // CMP X0,#1
const ADC: u32 = 0x9a1f_03e2; // ADC X2,XZR,XZR

#[test]
fn dc_cold_refill_then_native_preserves_nzcv_and_ram() {
    for word in [CIVAC, CVAC, CVAU, IVAC] {
        for el in [0, 1] {
            if el == 0 && word == IVAC {
                continue;
            }
            let (mut b, mut s) = mapped_16k(0x60000);
            (s.pstate.el, s.pstate.spsel) = (el, el == 1);
            let user = u64::from(el == 0) << 6;
            s.sys.sctlr_el1 |= u64::from(el == 0) << 26;
            s.sys.tcr_el1 |= 1 << 37;
            pte(&mut b, 0xc000, 0x20000, 0x20407 | user);
            // Clean ops need only read permission. Exercise an unaligned tagged VA.
            let ro = u64::from(word != IVAC) << 7;
            pte(&mut b, 0xc000, 0x24000, 0x34407 | user | ro);
            put_u64(&mut b, 0x37ff8, u64::MAX);
            put_words(&mut b, 0x20000, &[word, CMP, word, ADC, word]);
            (s.x[0], s.x[1]) = (1, 0xab00_0000_0002_7fff);
            let (_, mut jit, mut vm) = make_pair(b, &s);
            for n in [1, 4] {
                assert_eq!(vm.run(n).unwrap(), jit.run(n).unwrap());
                assert_eq!(jit.state(), vm.state());
                assert_eq!(jit.stats().slow_steps, 1, "EL{el} {word:#x}");
            }
            assert_eq!((jit.state().pstate.nzcv, jit.state().x[2]), (6, 1));
            assert_eq!(vm.platform().ram, jit.platform().to_bytes());
        }
    }
}

#[test]
fn dc_el0_denied_even_with_warm_writable_mapping() {
    for (word, uci) in [
        (CIVAC, false),
        (CVAC, false),
        (CVAU, false),
        (IVAC, false),
        (IVAC, true),
    ] {
        let (mut b, mut s) = mapped_16k(0x60000);
        (s.pstate.el, s.pstate.spsel) = (0, false);
        s.sys.sctlr_el1 |= u64::from(uci) << 26;
        pte(&mut b, 0xc000, 0x20000, 0x20447);
        pte(&mut b, 0xc000, 0x24000, 0x34447);
        (s.x[1], s.x[4]) = (0x24000, 0x24000);
        put_words(&mut b, 0x20000, &[LDR6, CMP, word]);
        let jit = run_pair(&b, &s, &[1, 2]);
        let sys = &jit.state().sys;
        assert_eq!(sys.esr_el1 >> 26, if word == IVAC { 0 } else { 0x18 });
        assert_eq!((sys.elr_el1, jit.stats().slow_steps), (0x20008, 2));
    }
}

#[test]
fn shared_el0_block_respects_each_engines_uci_setting() {
    let (mut b, mut s) = mapped_16k(0x60000);
    (s.pstate.el, s.pstate.spsel) = (0, false);
    s.sys.vbar_el1 = 0x28000;
    pte(&mut b, 0xc000, 0x20000, 0x20447);
    pte(&mut b, 0xc000, 0x24000, 0x34447);
    pte(&mut b, 0xc000, 0x28000, 0x38407); // Separate EL1 vectors.
    (s.x[1], s.x[4], s.x[30]) = (0x24000, 0x24000, 0x20004);
    put_words(&mut b, 0x20000, &[LDR6, CVAU, RET]);
    put_words(&mut b, 0x38400, &[0xd503_201f]);
    let lease = LeaseBus::from_bus(&b);
    let cache = Arc::new(SharedCodeCache::new(1 << 20).unwrap());
    let cfg = default_macos_config();
    for uci in [true, false] {
        let mut jit = Tier1JitEngine::new_shared(cfg, lease.clone(), 0, cache.clone()).unwrap();
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, b.clone(), 0).unwrap();
        s.sys.sctlr_el1 = 1 | (u64::from(uci) << 26);
        jit.replace_state(s.clone()).unwrap();
        vm.replace_state(s.clone()).unwrap();
        for n in [1, 2] {
            assert_eq!(jit.run(n).unwrap(), vm.run(n).unwrap());
            assert_eq!(jit.state(), vm.state());
        }
        assert_eq!(jit.state().pc, if uci { 0x20004 } else { 0x28404 });
    }
}

#[test]
fn dc_aborts_set_cm_and_wnr_at_the_faulting_pc() {
    for (word, va, dfsc) in [
        (IVAC, 0x24003, 15), // Read tag present, write permission denied.
        (IVAC, 0x28003, 7),
        (CIVAC, 0x28003, 7),
        (CVAC, 0x28003, 7),
        (CVAU, 0x28003, 7),
        (CVAU | 31, 0, 7), // XZR, even though SP is mapped.
    ] {
        let (mut b, mut s) = mapped_16k(0x60000);
        pte(&mut b, 0xc000, 0x24000, 0x34487);
        (s.x[1], s.x[4], s.sp_el1) = (va, 0x24000, 0x24000);
        put_words(&mut b, 0x20000, &[LDR6, CMP, word]);
        let jit = run_pair(&b, &s, &[1, 2]);
        let sys = &jit.state().sys;
        assert_eq!((sys.far_el1, sys.elr_el1), (va, 0x20008));
        assert_eq!(sys.esr_el1 >> 26, 0x25);
        assert_eq!(sys.esr_el1 & 0x17f, 0x140 | dfsc);
        assert_eq!(jit.stats().slow_steps, 2);
    }
}

#[test]
fn dc_device_mapping_never_promotes() {
    let (mut b, mut s) = mapped_16k(0x60000);
    pte(&mut b, 0xc000, 0x24000, 0x34403); // AttrIndx 0 is Device.
    s.x[1] = 0x24001;
    put_words(&mut b, 0x20000, &[CIVAC, CVAC, CVAU, IVAC, IVAC]);
    let jit = run_pair(&b, &s, &[5]);
    assert_eq!((jit.state().pc, jit.stats().slow_steps), (0x20014, 5));
}
