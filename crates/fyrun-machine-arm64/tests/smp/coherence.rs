#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use crate::common::{Bus, LeaseBus};
use fyrun_arm64::{CpuState, ExitReason, Interpreter, TranslationMode, default_macos_config};
use fyrun_jit::Tier1JitEngine;
use fyrun_machine_arm64::{Arm64Machine, Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{Gpa, GuestMemory};

const SEC_ENTRY_PA: u64 = RAM_BASE + 0x4000;

fn put_words(bus: &mut Bus, offset: usize, words: &[u32]) {
    for (slot, w) in bus.ram[offset..]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(words)
    {
        slot.copy_from_slice(&w.to_le_bytes());
    }
}

#[test]
fn b01_warm_tlb_store_clears_exclusive_reservation_interp_and_jit() {
    // Warm Fast-TLB with LDR, then LDXR -> STR (same addr) -> STXR (MUST return status 1).
    let words = [
        0xf940_0020, // ldr  x0, [x1] (warms Fast-TLB)
        0xc85f_7c22, // ldxr x2, [x1]
        0xf900_0023, // str  x3, [x1] (must clear reservation even in JIT!)
        0xc805_7c24, // stxr w5, x4, [x1]
    ];
    let mut s = CpuState::default();
    s.x[1] = 0x2000;
    s.x[3] = 0xaaaa_bbbb_cccc_dddd;
    s.x[4] = 0x1111_2222_3333_4444;
    let mut bus = Bus::new(16384);
    put_words(&mut bus, 0, &words);
    let cfg = default_macos_config();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus.clone(), 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    vm.replace_state(s.clone()).unwrap();
    jit.replace_state(s).unwrap();
    assert_eq!(vm.run(4).unwrap().retired, 4);
    assert_eq!(jit.run(4).unwrap().retired, 4);
    assert_eq!(vm.state().x[5], 1);
    assert_eq!(jit.state().x[5], 1);
    let jram = jit.platform().to_bytes();
    assert_eq!(vm.platform().ram, jram);
    let stored = u64::from_le_bytes(jram[0x2000..0x2008].try_into().unwrap());
    assert_eq!(stored, 0xaaaa_bbbb_cccc_dddd);
}

#[test]
fn b02_aligned_u32_load_never_tears_under_concurrent_swp() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let machine = build_machine(TEST_RAM_MIB, 2);
        let target = RESULT_PA;
        let stop = RESULT_PA + 8;
        let torn = RESULT_PA + 16;
        let val_a = 0x0000_00ffu32;
        let val_b = 0xffff_0000u32;
        machine
            .memory()
            .write_gpa(Gpa(target), &val_a.to_le_bytes())
            .unwrap();

        let mut sec = Asm::new();
        sec.mov_imm(1, target);
        sec.mov_imm(2, stop);
        sec.mov_imm32(3, val_b);
        sec.label("swp_loop");
        sec.emit(0xb8e3_8024); // swpal w3, w4, [x1]
        sec.mov_reg(3, 4);
        sec.ldr64(5, 2, 0);
        sec.cbz(5, "swp_loop", true);
        sec.mov_imm(0, 0x8400_0002);
        sec.hvc(0);
        sec.label("sec_h");
        sec.b("sec_h");

        let mut bsp = Asm::new();
        bsp.mov_imm(0, 0xC400_0003);
        bsp.mov_imm(1, 1);
        bsp.mov_imm(2, SEC_ENTRY_PA);
        bsp.mov_imm(3, 0);
        bsp.hvc(0);
        bsp.mov_imm(1, target);
        bsp.mov_imm32(2, val_a);
        bsp.mov_imm32(3, val_b);
        bsp.mov_imm(4, 2000);
        bsp.label("read_loop");
        bsp.ldr32(5, 1, 0);
        bsp.cmp_reg(5, 2);
        bsp.bcond(COND_EQ, "ok");
        bsp.cmp_reg(5, 3);
        bsp.bcond(COND_EQ, "ok");
        bsp.mov_imm(6, torn);
        bsp.str64(5, 6, 0);
        bsp.label("ok");
        bsp.sub_imm(4, 4, 1);
        bsp.cbnz(4, "read_loop", true);
        bsp.mov_imm(6, stop);
        bsp.mov_imm(7, 1);
        bsp.str64(7, 6, 0);
        hvc_system_off(&mut bsp);

        write_words(machine.memory(), ENTRY_PA, &bsp.finish());
        write_words(machine.memory(), SEC_ENTRY_PA, &sec.finish());
        let out = Arm64SmpRunner::new(&machine, kind)
            .run(machine.initial_cpu_state(), 2_000_000)
            .unwrap();
        assert_eq!(out.vcpus[0].reason, ExitReason::SystemOff);
        assert_eq!(
            read_u64(machine.memory(), torn),
            0,
            "torn 32-bit read observed under {kind:?}"
        );
    }
}

#[test]
fn b03_eret_and_replace_state_clear_exclusive_reservations() {
    let words = [
        0xc85f_7c20, // ldxr x0, [x1]
        0xd69f_03e0, // eret -> jumps to 0x100, MUST clear reservation!
    ];
    let after = [
        0xc803_7c22, // stxr w3, x2, [x1] -> MUST return 1
    ];
    let mut bus = Bus::new(16384);
    put_words(&mut bus, 0, &words);
    put_words(&mut bus, 0x100, &after);
    let mut s = CpuState::default();
    s.x[1] = 0x2000;
    s.x[2] = 0xdead_beef;
    s.sys.elr_el1 = 0x100;
    s.sys.spsr_el1 = 5; // EL1h

    let cfg = default_macos_config();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus.clone(), 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    vm.replace_state(s.clone()).unwrap();
    jit.replace_state(s.clone()).unwrap();
    assert_eq!(vm.run(3).unwrap().retired, 3);
    assert_eq!(jit.run(3).unwrap().retired, 3);
    assert_eq!(vm.state().x[3], 1);
    assert_eq!(jit.state().x[3], 1);

    // replace_state must also clear an armed reservation.
    let mut vm2 = Interpreter::new(cfg, TranslationMode::SoftTlb, Bus::new(16384), 0).unwrap();
    let mut b2 = Bus::new(16384);
    put_words(&mut b2, 0, &[0xc85f_7c20]);
    put_words(&mut b2, 0x100, &after);
    *vm2.platform_mut() = b2;
    vm2.replace_state(s.clone()).unwrap();
    assert_eq!(vm2.run(1).unwrap().retired, 1);
    let mut s2 = s;
    s2.pc = 0x100;
    vm2.replace_state(s2).unwrap();
    assert_eq!(vm2.run(1).unwrap().retired, 1);
    assert_eq!(vm2.state().x[3], 1);
}

fn setup_16k_tables(machine: &Arm64Machine, l2_pa: u64, l3_pa: u64, old_pa: u64) {
    let put = |tbl: u64, idx: usize, val: u64| {
        machine
            .memory()
            .write_gpa(Gpa(tbl + idx as u64 * 8), &val.to_le_bytes())
            .unwrap();
    };
    put(l2_pa, 128, l3_pa | 3);
    for i in 0..1024u64 {
        put(l3_pa, i as usize, (RAM_BASE + i * 0x4000) | 0x703);
    }
    put(l3_pa, 0x100, old_pa | 0x703);
}

fn emit_mmu_on(asm: &mut Asm, l2_pa: u64) {
    let tcr = (2u64 << 32) | (1 << 30) | (28 << 16) | (2 << 14) | (3 << 12) | 28;
    asm.mov_imm(1, 0xff);
    asm.msr(0xc510, 1);
    asm.mov_imm(1, tcr);
    asm.msr(0xc102, 1);
    asm.mov_imm(1, l2_pa);
    asm.msr(0xc100, 1);
    asm.emit(0xd503_3f9f);
    asm.emit(0xd503_3fdf);
    asm.mov_imm(1, 0x1005);
    asm.msr(0xc080, 1);
    asm.emit(0xd503_3fdf);
}

#[test]
fn b04_all_four_tlbi_is_variants_invalidate_chained_jit() {
    // Test VMALLE1IS (0), VAE1IS (1), ASIDE1IS (2), VAAE1IS (3).
    let variants = [0xd508_831fu32, 0xd508_8331, 0xd508_8351, 0xd508_8371];
    for (idx, &tlbi_word) in variants.iter().enumerate() {
        let machine = build_machine(TEST_RAM_MIB, 2);
        let (l2_pa, l3_pa) = (DATA_PA + 0x4000, DATA_PA + 0x8000);
        let (pa_a, pa_b) = (DATA_PA + 0x1_0000, DATA_PA + 0x1_4000);
        let test_va = RAM_BASE + 0x40_0000;
        let (val_a, val_b) = (
            0x1234_0000_0000_0000u64 + idx as u64,
            0xfedc_0000_0000_0000u64 + idx as u64,
        );
        let ng = if idx == 2 { 1u64 << 11 } else { 0 };
        let asid = if idx == 2 { 7u64 << 48 } else { 0 };
        setup_16k_tables(&machine, l2_pa, l3_pa, pa_a);
        if ng != 0 {
            machine
                .memory()
                .write_gpa(Gpa(l3_pa + 0x100 * 8), &(pa_a | 0x703 | ng).to_le_bytes())
                .unwrap();
        }
        machine
            .memory()
            .write_gpa(Gpa(pa_a), &val_a.to_le_bytes())
            .unwrap();
        machine
            .memory()
            .write_gpa(Gpa(pa_b), &val_b.to_le_bytes())
            .unwrap();
        let (stage_pa, got_pa) = (RESULT_PA, RESULT_PA + 8);

        let mut sec = Asm::new();
        emit_mmu_on(&mut sec, l2_pa | asid);
        sec.mov_imm(10, test_va);
        sec.ldr64(11, 10, 0);
        sec.mov_imm(13, stage_pa);
        sec.mov_imm(14, 1);
        sec.str64(14, 13, 0);
        sec.label("spin");
        sec.ldr64(14, 13, 0);
        sec.cmp_imm(14, 2);
        sec.bcond(COND_NE, "spin");
        sec.emit(0xd503_3f9f);
        sec.ldr64(11, 10, 0);
        sec.mov_imm(12, got_pa);
        sec.str64(11, 12, 0);
        sec.mov_imm(14, 3);
        sec.str64(14, 13, 0);
        sec.mov_imm(0, 0x8400_0002);
        sec.hvc(0);
        sec.label("h");
        sec.b("h");

        let mut bsp = Asm::new();
        emit_mmu_on(&mut bsp, l2_pa | asid);
        bsp.mov_imm(0, 0xC400_0003);
        bsp.mov_imm(1, 1);
        bsp.mov_imm(2, SEC_ENTRY_PA);
        bsp.mov_imm(3, 0);
        bsp.hvc(0);
        bsp.mov_imm(13, stage_pa);
        bsp.label("w1");
        bsp.ldr64(14, 13, 0);
        bsp.cmp_imm(14, 1);
        bsp.bcond(COND_NE, "w1");
        bsp.mov_imm(15, l3_pa + 0x100 * 8);
        bsp.mov_imm(16, pa_b | 0x703 | ng);
        bsp.str64(16, 15, 0);
        bsp.emit(0xd503_3f9f);
        bsp.mov_imm(17, if idx == 2 { asid } else { test_va >> 12 });
        bsp.emit(tlbi_word);
        bsp.emit(0xd503_3f9f);
        bsp.emit(0xd503_3fdf);
        bsp.mov_imm(14, 2);
        bsp.str64(14, 13, 0);
        bsp.label("w3");
        bsp.ldr64(14, 13, 0);
        bsp.cmp_imm(14, 3);
        bsp.bcond(COND_NE, "w3");
        hvc_system_off(&mut bsp);

        write_words(machine.memory(), ENTRY_PA, &bsp.finish());
        write_words(machine.memory(), SEC_ENTRY_PA, &sec.finish());
        // Both native spin loops consume guest instructions while the peer
        // is descheduled. Keep the chains intact and allow for a cold AP on
        // a shared host. A stalled handshake must still fail at the limit.
        let out = Arm64SmpRunner::new(&machine, SmpEngineKind::Jit)
            .run(machine.initial_cpu_state(), 100_000_000)
            .unwrap();
        assert_eq!(
            out.vcpus[0].reason,
            ExitReason::SystemOff,
            "TLBI variant {idx}, stage {}, BSP PC {:#x}, AP PC {:#x}",
            read_u64(machine.memory(), stage_pa),
            out.vcpus[0].state.pc,
            out.vcpus[1].state.pc
        );
        assert_eq!(
            read_u64(machine.memory(), got_pa),
            val_b,
            "TLBI variant {idx}"
        );
    }
}

#[test]
fn b05_cross_vcpu_smc_dc_cvau_ic_ivau_coherence() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let machine = build_machine(TEST_RAM_MIB, 2);
        let patch_pa = RAM_BASE + 0x5000;
        let (stage_pa, res_pa) = (RESULT_PA, RESULT_PA + 8);
        // Patch target initially returns 11 in x0 (`mov x0, #11; ret`).
        write_words(machine.memory(), patch_pa, &[0xd280_0160, 0xd65f_03c0]);

        let mut sec = Asm::new();
        sec.mov_imm(10, patch_pa);
        sec.emit(0xd63f_0140); // blr x10 -> caches old code (11)
        sec.mov_imm(13, stage_pa);
        sec.mov_imm(14, 1);
        sec.str64(14, 13, 0);
        sec.label("w2");
        sec.ldr64(14, 13, 0);
        sec.cmp_imm(14, 2);
        sec.bcond(COND_NE, "w2");
        sec.emit(0xd503_3fdf); // isb
        sec.emit(0xd63f_0140); // blr x10 -> MUST execute new code (77)!
        sec.mov_imm(12, res_pa);
        sec.str64(0, 12, 0);
        sec.mov_imm(14, 3);
        sec.str64(14, 13, 0);
        sec.mov_imm(0, 0x8400_0002);
        sec.hvc(0);
        sec.label("sh");
        sec.b("sh");

        let mut bsp = Asm::new();
        bsp.mov_imm(0, 0xC400_0003);
        bsp.mov_imm(1, 1);
        bsp.mov_imm(2, SEC_ENTRY_PA);
        bsp.mov_imm(3, 0);
        bsp.hvc(0);
        bsp.mov_imm(13, stage_pa);
        bsp.label("w1");
        bsp.ldr64(14, 13, 0);
        bsp.cmp_imm(14, 1);
        bsp.bcond(COND_NE, "w1");
        bsp.mov_imm(10, patch_pa);
        bsp.mov_imm32(11, 0xd280_09a0); // mov x0, #77
        bsp.str32(11, 10, 0);
        bsp.emit(0xd50b_7b2a); // dc cvau, x10
        bsp.emit(0xd503_3f9f); // dsb sy
        bsp.emit(0xd50b_752a); // ic ivau, x10
        bsp.emit(0xd503_3f9f); // dsb sy
        bsp.emit(0xd503_3fdf); // isb
        bsp.mov_imm(14, 2);
        bsp.str64(14, 13, 0);
        bsp.label("w3");
        bsp.ldr64(14, 13, 0);
        bsp.cmp_imm(14, 3);
        bsp.bcond(COND_NE, "w3");
        hvc_system_off(&mut bsp);

        write_words(machine.memory(), ENTRY_PA, &bsp.finish());
        write_words(machine.memory(), SEC_ENTRY_PA, &sec.finish());
        let out = Arm64SmpRunner::new(&machine, kind)
            .run(machine.initial_cpu_state(), 5_000_000)
            .unwrap();
        assert_eq!(out.vcpus[0].reason, ExitReason::SystemOff);
        assert_eq!(
            read_u64(machine.memory(), res_pa),
            77,
            "SMC failed on {kind:?}"
        );
    }
}

#[test]
fn b06_exclusive_and_lse_on_pl011_mmio_abort_without_side_effects() {
    for &insn in &[0xb8e0_8021u32, 0x885f_7c21u32] {
        // swpal w0, w1, [x1] and ldxr w1, [x1] against PL011 DR
        let machine = build_machine(TEST_RAM_MIB, 1);
        machine.uart().receive_byte(b'Q').unwrap();
        let mut asm = Asm::new();
        asm.mov_imm(1, VECTOR_PA);
        asm.msr(0xc600, 1);
        asm.mov_imm(1, UART_DR);
        asm.mov_imm32(0, b'X' as u32);
        asm.emit(insn);
        hvc_system_off(&mut asm);

        let mut sync_handler = Asm::new();
        sync_handler.mrs(20, 0xc290); // esr_el1
        sync_handler.mov_imm(21, RESULT_PA);
        sync_handler.str64(20, 21, 0);
        hvc_system_off(&mut sync_handler);
        let mut table = vec![0x1400_0000u32; 0x800 / 4];
        let h = sync_handler.finish();
        table[0x200 / 4..0x200 / 4 + h.len()].copy_from_slice(&h);
        write_words(machine.memory(), VECTOR_PA, &table);
        write_words(machine.memory(), ENTRY_PA, &asm.finish());

        let init = machine.initial_cpu_state();
        let (mut vm, outcome) = run_interpreter(machine, init, 200);
        assert_eq!(outcome.reason, ExitReason::SystemOff);
        assert_eq!(read_u64(vm.platform().memory(), RESULT_PA) >> 26, 0x25);
        assert!(vm.platform().uart().tx_bytes().unwrap().is_empty());
        assert_eq!(
            vm.platform_mut().read_u32(UART_DR).unwrap() & 0xff,
            u32::from(b'Q')
        );
    }
}
