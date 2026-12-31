#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
mod simd;
mod system;
use crate::common::{Bus, LeaseBus};
use PauthPolicy::*;
use fyrun_arm64::*;
use fyrun_jit::*;

const POLICIES: [PauthPolicy; 3] = [FullQarma5, ImpdefFast, NullCompat];

fn cpu() -> CpuState {
    let mut state = CpuState::default();
    state.sys.cpacr_el1 = 3 << 20;
    state.sys.sctlr_el1 = (1 << 31) | (1 << 30) | (1 << 27) | (1 << 13);
    state.sp_el1 = 0x1100;
    state.keys = PauthKeys {
        ia: 1,
        ib: 2,
        da: 3,
        db: 4,
        ga: 5,
    };
    state
}

fn code(bus: &mut Bus, off: usize, words: &[u32]) {
    for (buf, word) in bus.ram[off..].as_chunks_mut::<4>().0.iter_mut().zip(words) {
        buf.copy_from_slice(&word.to_le_bytes());
    }
}
fn config(policy: PauthPolicy) -> Arm64ExecConfig {
    Arm64ExecConfig {
        pauth_policy: policy,
        ..default_macos_config()
    }
}

fn compare(
    bus: Bus,
    state: CpuState,
    policy: PauthPolicy,
    steps: u64,
) -> (CpuState, Bus, JitStats) {
    let cfg = config(policy);
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 16, 65536).unwrap();
    let mut vm = Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, bus, 16).unwrap();
    vm.replace_state(state.clone()).unwrap();
    jit.replace_state(state).unwrap();
    let out = vm.run(steps).unwrap();
    assert_eq!(out.reason, ExitReason::Budget);
    assert_eq!(jit.run(steps).unwrap(), out);
    assert_eq!(jit.state(), vm.state());
    assert!(jit.platform().to_bytes() == vm.platform().ram);
    (vm.state().clone(), vm.platform().clone(), jit.stats())
}

fn run(words: &[u32], state: CpuState, policy: PauthPolicy) -> CpuState {
    let mut bus = Bus::new(8192);
    code(&mut bus, 0, words);
    compare(bus, state, policy, words.len() as u64).0
}

#[test]
fn pacga_qarma_vector_and_register_roles() {
    let mut s = cpu();
    s.sys.sctlr_el1 = 0;
    s.x[1] = 0xfb623599da6e8127;
    s.sp_el1 = 0x477d469dec0b8762;
    s.keys.ga = 0x84be85ce9804e94b_ec2802d4e0a488e9;
    s.x[2] = s.sp_el1;
    for p in POLICIES {
        let r = run(
            &[0x9adf3020, 0x9ac23023, 0x9adf33e4, 0x9adf30a6],
            s.clone(),
            p,
        );
        assert_eq!(r.x[0], r.x[3]);
        assert_eq!(r.x[4], r.x[6]);
        assert_eq!(r.x[0] as u32, 0);
        assert_eq!(r.x[0] == 0, p == NullCompat);
        if p == FullQarma5 {
            assert_eq!(r.x[0], 0xc003b93900000000);
        }
    }
}

#[test]
fn branches_link_after_auth_and_poison_next_fetch() {
    for p in POLICIES {
        for b in [0, 0x400] {
            for (sign, branch, link) in [
                (0xdac103fe, 0xd71f0bdf, false), // BRAA LR,SP
                (0xdac103fe, 0xd73f0bdf, true),
                (0xdac123fe, 0xd61f0bdf, false),
                (0xdac123fe, 0xd63f0bdf, true),
                (0xdac103fe, 0xd65f0bff, false),
                (0xdac103c1, 0xd73f083e, true), // BLRAA X1,LR
            ] {
                let mut s = cpu();
                s.x[30] = 0x100;
                s.x[1] = 0x100;
                let signed = run(&[sign | b], s, p);
                let target = if sign == 0xdac103c1 { 1 } else { 30 };
                for bad in [false, true] {
                    let mut s = signed.clone();
                    s.pc = 0;
                    if bad {
                        s.x[target] ^= 1 << 50;
                    }
                    let r = run(&[branch | b], s, p);
                    if link {
                        assert_eq!(r.x[30], 4);
                    }
                    if bad {
                        assert_ne!(r.pc, 0x100);
                        let fault = compare(Bus::new(8192), r, p, 1).0;
                        assert_eq!(fault.sys.esr_el1 >> 26, 0x21);
                    } else {
                        assert_eq!(r.pc, 0x100);
                    }
                }
            }
        }
    }
    assert_eq!(decode(0xd65f0bc0), Err(DecodeFault::Undefined));
}

#[test]
fn eret_auth_uses_old_sp_restores_pan_and_checks_mode() {
    for p in POLICIES {
        for b in [0, 0x400] {
            let mut s = cpu();
            s.x[30] = 0x100;
            let signed = run(&[0xdac103fe | b], s.clone(), p).x[30];
            s.sys.spsr_el1 = 1 << 22;
            for bad in [false, true] {
                s.sys.elr_el1 = signed ^ (u64::from(bad) << 49);
                let r = run(&[0xd69f0bff | b], s.clone(), p);
                assert_eq!(r.pc == 0x100, !bad);
                assert_eq!(r.pstate.el, 0);
                // Keep both steps in one engine: replace_state deliberately clears PAN.
                let fault = run(&[0xd69f0bff | b, 0], s.clone(), p);
                assert_eq!(fault.sys.spsr_el1, 1 << 22);
                assert_eq!(fault.sys.elr_el1, r.pc);
                assert_eq!(fault.sys.esr_el1 >> 26, if bad { 0x20 } else { 0 });
            }
            s.sys.spsr_el1 = 3;
            assert_eq!(run(&[0xd69f0bff | b], s, p).sys.esr_el1 >> 26, 14);
        }
    }
}

#[test]
fn authenticated_load_signed_offset_writeback_only_on_success() {
    for p in POLICIES {
        for b in [0, 1] {
            let mut s = cpu();
            s.x[1] = 0x1008;
            let signed = run(&[0xdac12be1 | (b << 10)], s.clone(), p).x[1];
            for bad in [false, true] {
                for wb in [false, true] {
                    s.x[1] = signed ^ (u64::from(bad) << 50);
                    let mut bus = Bus::new(8192);
                    code(
                        &mut bus,
                        0,
                        &[0xf87ff420 | (b << 23) | (u32::from(wb) << 11)],
                    );
                    bus.ram[4096] = 0x55;
                    let r = compare(bus, s.clone(), p, 1).0;
                    assert_eq!(r.x[1], if wb && !bad { 4096 } else { s.x[1] });
                    assert_eq!(r.x[0], if bad { 0 } else { 0x55 });
                    assert_eq!(r.sys.esr_el1 >> 26, if bad { 0x25 } else { 0 });
                }
            }
        }
    }
}

#[test]
fn lse_extrema_all_widths_and_store_aliases() {
    for size in 0..=3 {
        for op in 4..=7 {
            for rt in [0, 31] {
                let mut s = cpu();
                s.x[1] = 4096;
                s.x[2] = 7;
                let mut bus = Bus::new(8192);
                let len = 1usize << size;
                bus.ram[4096..4096 + len].fill(255);
                code(&mut bus, 0, &[0x38e20020 | (size << 30) | (op << 12) | rt]);
                let (r, b, _) = compare(bus, s, NullCompat, 1);
                let max = u64::MAX >> (64 - len * 8);
                assert_eq!(r.x[0], if rt == 31 { 0 } else { max });
                let stored = u64::from_le_bytes(b.ram[4096..4104].try_into().unwrap());
                assert_eq!(stored, if matches!(op, 4 | 7) { 7 } else { max });
            }
        }
    }
}

#[test]
fn rcpc_signed_widths_and_unscaled_negative_offsets() {
    for size in 0..=3 {
        let mut s = cpu();
        s.x[1] = 4096;
        s.x[0] = u64::MAX - 1;
        let prefix = size << 30;
        let mut words = vec![
            prefix | 0x19000020,
            prefix | 0x38bfc022,
            prefix | 0x191f8020,
            prefix | 0x195f8023,
        ];
        if size < 3 {
            words.push(prefix | 0x199f8024);
        }
        if size < 2 {
            words.push(prefix | 0x19df8025);
        }
        let r = run(&words, s, NullCompat);
        assert_eq!(r.pc, words.len() as u64 * 4);
        assert_eq!(r.x[2], (u64::MAX >> (64 - (8 << size))) - 1);
        assert_eq!(r.x[3], r.x[2]);
        if size < 3 {
            assert_eq!(r.x[4], u64::MAX - 1);
        }
        if size < 2 {
            assert_eq!(r.x[5], 0xffff_fffe);
        }
    }
    let mut s = cpu();
    s.x[1] = 4097;
    assert_eq!(run(&[0xf8bfc020], s, NullCompat).sys.esr_el1 & 63, 0x21);
}

#[test]
fn disabled_auth_uses_plain_sp_and_preserves_alignment_checks() {
    for op in [0xf8201fe0, 0xf8a01fe0] {
        let mut s = cpu();
        s.sys.sctlr_el1 = 8;
        s.sp_el1 = 4096;
        let mut bus = Bus::new(8192);
        code(&mut bus, 0, &[op]);
        put_data(&mut bus, 4104, 91);
        let r = compare(bus, s.clone(), FullQarma5, 1).0;
        assert_eq!((r.x[0], r.sp_el1), (91, 4104));
        s.sp_el1 = 4104;
        let r = run(&[op], s, FullQarma5);
        assert_eq!((r.sys.esr_el1 >> 26, r.sp_el1), (0x26, 4104));
    }
}

#[test]
fn extrema_invalidates_reservation_even_if_value_is_unchanged() {
    let mut s = cpu();
    s.x[1] = 4096;
    s.x[2] = 2;
    let mut bus = Bus::new(8192);
    put_data(&mut bus, 4096, 9);
    code(&mut bus, 0, &[0xc85f7c20, 0xf8224023, 0xc8047c22]);
    let (r, mem, _) = compare(bus, s, NullCompat, 3);
    assert_eq!((r.x[0], r.x[3], r.x[4], mem.ram[4096]), (9, 9, 1, 9));
}

fn put_data(bus: &mut Bus, addr: usize, value: u64) {
    bus.ram[addr..addr + 8].copy_from_slice(&value.to_le_bytes());
}
