#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use fyrun_arm64::ExitReason;
use fyrun_gpu_reims::{MockEvent, MockReimsGpuBackend};
use fyrun_machine_arm64::platform::{GITS_TRANSLATER_GPA, pci_requester_id};
use fyrun_machine_arm64::{Arm64Machine, Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{Gpa, GuestMemory};

const SEC_ENTRY_PA: u64 = RAM_BASE + 0x4000;
const GPU_SLOT: u8 = 0x04;
const GPU_BAR0: u64 = PCI_MMIO_PA;
const GPU_BAR4: u64 = PCI_MMIO_PA + 0x0040_0000;
const GPU_BAR2: u64 = 0x8000_0000;
const GPU_LPI: u32 = 8192;

fn ldaddal64(asm: &mut Asm, rs: u8, rt: u8, rn: u8) {
    asm.emit(0xf8e0_0000 | (u32::from(rs) << 16) | (u32::from(rn) << 5) | u32::from(rt));
}

fn ldsetal64(asm: &mut Asm, rs: u8, rt: u8, rn: u8) {
    asm.emit(0xf8e0_3000 | (u32::from(rs) << 16) | (u32::from(rn) << 5) | u32::from(rt));
}

fn casal64(asm: &mut Asm, rs: u8, rt: u8, rn: u8) {
    asm.emit(0xc8e0_fc00 | (u32::from(rs) << 16) | (u32::from(rn) << 5) | u32::from(rt));
}

fn emit_atomic_inc_loop(asm: &mut Asm, cnt_add: u64, cnt_cas: u64, n: u64, prefix: &str) {
    let l1 = format!("{prefix}_loop");
    let l2 = format!("{prefix}_cas");
    asm.mov_imm(1, cnt_add);
    asm.mov_imm(2, cnt_cas);
    asm.mov_imm(3, 1);
    asm.mov_imm(4, n);
    asm.label(&l1);
    ldaddal64(asm, 3, 5, 1);
    asm.label(&l2);
    asm.ldr64(6, 2, 0);
    asm.add_imm(7, 6, 1);
    asm.mov_reg(8, 6);
    casal64(asm, 8, 7, 2);
    asm.cmp_reg(8, 6);
    asm.bcond(COND_NE, &l2);
    asm.sub_imm(4, 4, 1);
    asm.cbnz(4, &l1, true);
}

fn run_4vcpu_psci_lse_stress(kind: SmpEngineKind) {
    const N: u64 = 200;
    let machine = build_machine(TEST_RAM_MIB, 4);
    let (cnt_add, cnt_cas, done_mask, ctx_base) =
        (RESULT_PA, RESULT_PA + 8, RESULT_PA + 16, RESULT_PA + 32);

    let mut sec = Asm::new();
    sec.mov_reg(10, 0);
    sec.mov_imm(11, ctx_base);
    sec.lsl_imm(12, 10, 3);
    sec.emit(0x8b0c_016b); // add x11, x11, x12
    sec.str64(10, 11, 0);
    emit_atomic_inc_loop(&mut sec, cnt_add, cnt_cas, N, "sec");
    sec.mov_imm(1, done_mask);
    sec.mov_imm(2, 1);
    sec.mov_reg(9, 10);
    sec.label("shift_bit");
    sec.cbz(9, "shift_done", true);
    sec.lsl_imm(2, 2, 1);
    sec.sub_imm(9, 9, 1);
    sec.b("shift_bit");
    sec.label("shift_done");
    ldsetal64(&mut sec, 2, 5, 1);
    sec.mov_imm(0, 0x8400_0002); // PSCI_CPU_OFF
    sec.hvc(0);
    sec.label("sec_halt");
    sec.b("sec_halt");

    let mut bsp = Asm::new();
    for vcpu in 1..4u64 {
        bsp.mov_imm(0, 0xC400_0003); // PSCI_CPU_ON_64
        bsp.mov_imm(1, vcpu);
        bsp.mov_imm(2, SEC_ENTRY_PA);
        bsp.mov_imm(3, vcpu);
        bsp.hvc(0);
    }
    emit_atomic_inc_loop(&mut bsp, cnt_add, cnt_cas, N, "bsp");
    bsp.mov_imm(1, done_mask);
    bsp.mov_imm(2, 1);
    ldsetal64(&mut bsp, 2, 5, 1);
    bsp.label("wait_all");
    bsp.ldr64(6, 1, 0);
    bsp.cmp_imm(6, 0x0f);
    bsp.bcond(COND_NE, "wait_all");
    hvc_system_off(&mut bsp);

    write_words(machine.memory(), ENTRY_PA, &bsp.finish());
    write_words(machine.memory(), SEC_ENTRY_PA, &sec.finish());
    let outcome = Arm64SmpRunner::new(&machine, kind)
        .run(machine.initial_cpu_state(), 20_000_000)
        .unwrap();
    assert_eq!(outcome.vcpus.len(), 4);
    assert_eq!(outcome.vcpus[0].reason, ExitReason::SystemOff);
    assert!(outcome.vcpus.iter().all(|v| v.started));
    assert_eq!(read_u64(machine.memory(), cnt_add), 4 * N);
    assert_eq!(read_u64(machine.memory(), cnt_cas), 4 * N);
    assert_eq!(read_u64(machine.memory(), done_mask), 0x0f);
    for vcpu in 1..4u64 {
        assert_eq!(read_u64(machine.memory(), ctx_base + vcpu * 8), vcpu);
    }
}

#[test]
fn smp_4vcpu_psci_lse_stress_interp_and_jit() {
    run_4vcpu_psci_lse_stress(SmpEngineKind::Interpreter);
    run_4vcpu_psci_lse_stress(SmpEngineKind::Jit);
}

fn emit_irq_handler(machine: &Arm64Machine) {
    let mut handler = Asm::new();
    handler.mrs(20, ICC_IAR1_EL1);
    handler.mov_imm(21, RESULT_PA);
    handler.str64(20, 21, 0);
    handler.msr(ICC_EOIR1_EL1, 20);
    handler.mov_imm(22, 0x600d);
    handler.str64(22, 21, 8);
    handler.eret();
    write_words(
        machine.memory(),
        VECTOR_PA,
        &vector_table(&handler.finish()),
    );
}

fn run_sgi_wakeup_from_wfi(kind: SmpEngineKind) {
    let mut machine = build_machine(TEST_RAM_MIB, 2);
    machine.write_u32(GICD_BASE, 0x32).unwrap();
    machine.write_u32(GICR_BASE + 0x14, 0).unwrap();
    machine.write_u32(GICR_BASE + 0x2_0014, 0).unwrap();
    machine
        .write_u32(GICR_BASE + 0x2_0000 + 0x1_0080, 0xffff_ffff)
        .unwrap();
    machine
        .write_u32(GICR_BASE + 0x2_0000 + 0x1_0100, 0x0000_ffff)
        .unwrap();
    emit_irq_handler(&machine);

    let ready_pa = RESULT_PA + 16;
    let mut sec = Asm::new();
    sec.mov_imm(1, VECTOR_PA);
    sec.msr(0xc600, 1);
    sec.mov_imm32(2, 7);
    sec.msr(ICC_SRE_EL1, 2);
    sec.mov_imm32(2, 0xf8);
    sec.msr(ICC_PMR_EL1, 2);
    sec.mov_imm32(2, 1);
    sec.msr(ICC_IGRPEN1_EL1, 2);
    sec.daif_clr(2);
    sec.mov_imm(1, ready_pa);
    sec.mov_imm(2, 1);
    sec.str64(2, 1, 0);
    sec.wfi();
    sec.mov_imm(0, 0x8400_0002);
    sec.hvc(0);
    sec.label("halt1");
    sec.b("halt1");

    let mut bsp = Asm::new();
    bsp.mov_imm(0, 0xC400_0003);
    bsp.mov_imm(1, 1);
    bsp.mov_imm(2, SEC_ENTRY_PA);
    bsp.mov_imm(3, 0);
    bsp.hvc(0);
    bsp.mov_imm(1, ready_pa);
    bsp.label("wait_ready");
    bsp.ldr64(2, 1, 0);
    bsp.cbz(2, "wait_ready", true);
    for _ in 0..20 {
        bsp.nop();
    }
    bsp.mov_imm32(2, 0x0500_0002); // SGI #5 -> vCPU 1
    bsp.msr(ICC_SGI1R_EL1, 2);
    bsp.mov_imm(1, RESULT_PA + 8);
    bsp.label("wait_irq");
    bsp.ldr64(2, 1, 0);
    bsp.mov_imm(3, 0x600d);
    bsp.cmp_reg(2, 3);
    bsp.bcond(COND_NE, "wait_irq");
    hvc_system_off(&mut bsp);

    write_words(machine.memory(), ENTRY_PA, &bsp.finish());
    write_words(machine.memory(), SEC_ENTRY_PA, &sec.finish());
    // Leave scheduling headroom for the secondary host thread during both BSP polls.
    let outcome = Arm64SmpRunner::new(&machine, kind)
        .with_slice_budget(16_384)
        .run(machine.initial_cpu_state(), 50_000_000)
        .unwrap();
    assert_eq!(outcome.vcpus.len(), 2);
    assert_eq!(outcome.vcpus[0].reason, ExitReason::SystemOff);
    assert_eq!(read_u64(machine.memory(), RESULT_PA), 5);
    assert_eq!(read_u64(machine.memory(), RESULT_PA + 8), 0x600d);
}

#[test]
fn smp_sgi_wakeup_from_wfi_interp_and_jit() {
    run_sgi_wakeup_from_wfi(SmpEngineKind::Interpreter);
    run_sgi_wakeup_from_wfi(SmpEngineKind::Jit);
}

fn setup_16k_smp_tables(machine: &Arm64Machine, l2_pa: u64, l3_pa: u64, old_pa: u64) {
    let write_pte = |tbl: u64, idx: usize, val: u64| {
        machine
            .memory()
            .write_gpa(Gpa(tbl + idx as u64 * 8), &val.to_le_bytes())
            .unwrap();
    };
    // T0SZ=28 (36-bit VA) + TG0=16K starts walking at L2: index = (RAM_BASE >> 25) & 0x7ff = 128.
    write_pte(l2_pa, 128, l3_pa | 3);
    // AttrIdx=0 (MAIR byte 0 = 0xff Normal WB), AF=1 (bit 10), SH=3, page desc (3).
    let attr_normal = 0x703u64;
    for i in 0..1024u64 {
        let pa = RAM_BASE + i * 0x4000;
        write_pte(l3_pa, i as usize, pa | attr_normal);
    }
    write_pte(l3_pa, 0x100, old_pa | attr_normal);
}

fn emit_enable_mmu(asm: &mut Asm, l2_pa: u64) {
    let tcr = (2u64 << 32) | (1 << 30) | (28 << 16) | (2 << 14) | (3 << 12) | 28;
    asm.mov_imm(1, 0xff);
    asm.msr(0xc510, 1); // MAIR_EL1 (AttrIdx 0 = Normal WB)
    asm.mov_imm(1, tcr);
    asm.msr(0xc102, 1); // TCR_EL1 (TG0=16K, T0SZ=28, IPS=40-bit)
    asm.mov_imm(1, l2_pa);
    asm.msr(0xc100, 1); // TTBR0_EL1 (L2 start level)
    asm.emit(0xd503_3f9f); // dsb sy
    asm.emit(0xd503_3fdf); // isb
    asm.mov_imm(1, 0x1005); // M | C | I
    asm.msr(0xc080, 1); // SCTLR_EL1
    asm.emit(0xd503_3fdf); // isb
}

fn run_tlbi_is_coherence(kind: SmpEngineKind) {
    let machine = build_machine(TEST_RAM_MIB, 2);
    let (l2_pa, l3_pa) = (DATA_PA + 0x4000, DATA_PA + 0x8000);
    let (old_pa, new_pa) = (DATA_PA + 0x1_0000, DATA_PA + 0x1_4000);
    let test_va = RAM_BASE + 0x40_0000;
    let (old_val, new_val) = (0x1111_2222_3333_4444u64, 0xaaaa_bbbb_cccc_ddddu64);
    setup_16k_smp_tables(&machine, l2_pa, l3_pa, old_pa);
    machine
        .memory()
        .write_gpa(Gpa(old_pa), &old_val.to_le_bytes())
        .unwrap();
    machine
        .memory()
        .write_gpa(Gpa(new_pa), &new_val.to_le_bytes())
        .unwrap();

    let (stage_pa, v1_old, v1_new, v1_back) =
        (RESULT_PA, RESULT_PA + 8, RESULT_PA + 16, RESULT_PA + 24);

    let mut sec = Asm::new();
    emit_enable_mmu(&mut sec, l2_pa);
    sec.mov_imm(10, test_va);
    sec.ldr64(11, 10, 0);
    sec.mov_imm(12, v1_old);
    sec.str64(11, 12, 0);
    sec.mov_imm(13, stage_pa);
    sec.mov_imm(14, 1);
    sec.str64(14, 13, 0);
    sec.label("wait_s2");
    sec.ldr64(14, 13, 0);
    sec.cmp_imm(14, 2);
    sec.bcond(COND_NE, "wait_s2");
    sec.emit(0xd503_3f9f); // dsb sy (syncs remote TLBI *IS before reading test_va)
    sec.ldr64(11, 10, 0);
    sec.mov_imm(12, v1_new);
    sec.str64(11, 12, 0);
    sec.mov_imm(14, 3);
    sec.str64(14, 13, 0);
    sec.label("wait_s4");
    sec.ldr64(14, 13, 0);
    sec.cmp_imm(14, 4);
    sec.bcond(COND_NE, "wait_s4");
    sec.emit(0xd503_3f9f); // dsb sy
    sec.ldr64(11, 10, 0);
    sec.mov_imm(12, v1_back);
    sec.str64(11, 12, 0);
    sec.mov_imm(14, 5);
    sec.str64(14, 13, 0);
    sec.mov_imm(0, 0x8400_0002);
    sec.hvc(0);
    sec.label("halt1");
    sec.b("halt1");

    let mut bsp = Asm::new();
    emit_enable_mmu(&mut bsp, l2_pa);
    bsp.mov_imm(0, 0xC400_0003);
    bsp.mov_imm(1, 1);
    bsp.mov_imm(2, SEC_ENTRY_PA);
    bsp.mov_imm(3, 0);
    bsp.hvc(0);
    bsp.mov_imm(10, test_va);
    bsp.ldr64(11, 10, 0);
    bsp.mov_imm(13, stage_pa);
    bsp.label("wait_s1");
    bsp.ldr64(14, 13, 0);
    bsp.cmp_imm(14, 1);
    bsp.bcond(COND_NE, "wait_s1");
    bsp.mov_imm(15, l3_pa + 0x100 * 8);
    bsp.mov_imm(16, new_pa | 0x703);
    bsp.str64(16, 15, 0);
    bsp.emit(0xd503_3f9f);
    bsp.mov_imm(17, test_va >> 12);
    bsp.emit(0xd508_8320 | 17); // tlbi vae1is, x17
    bsp.emit(0xd503_3f9f);
    bsp.emit(0xd503_3fdf);
    bsp.mov_imm(14, 2);
    bsp.str64(14, 13, 0);
    bsp.label("wait_s3");
    bsp.ldr64(14, 13, 0);
    bsp.cmp_imm(14, 3);
    bsp.bcond(COND_NE, "wait_s3");
    bsp.mov_imm(16, old_pa | 0x703);
    bsp.str64(16, 15, 0);
    bsp.emit(0xd503_3f9f);
    bsp.emit(0xd508_831f); // tlbi vmalle1is
    bsp.emit(0xd503_3f9f);
    bsp.emit(0xd503_3fdf);
    bsp.mov_imm(14, 4);
    bsp.str64(14, 13, 0);
    bsp.label("wait_s5");
    bsp.ldr64(14, 13, 0);
    bsp.cmp_imm(14, 5);
    bsp.bcond(COND_NE, "wait_s5");
    hvc_system_off(&mut bsp);

    write_words(machine.memory(), ENTRY_PA, &bsp.finish());
    write_words(machine.memory(), SEC_ENTRY_PA, &sec.finish());
    // Use a generous budget so the fast Tier-2 JIT poll loop cannot exhaust its budget
    // before the OS scheduler brings up the sibling vCPU worker thread.
    let outcome = Arm64SmpRunner::new(&machine, kind)
        .run(machine.initial_cpu_state(), 10_000_000)
        .unwrap();
    assert_eq!(outcome.vcpus[0].reason, ExitReason::SystemOff);
    assert_eq!(read_u64(machine.memory(), v1_old), old_val);
    assert_eq!(read_u64(machine.memory(), v1_new), new_val);
    assert_eq!(read_u64(machine.memory(), v1_back), old_val);
}

#[test]
fn smp_cross_vcpu_tlbi_is_coherence_interp_and_jit() {
    run_tlbi_is_coherence(SmpEngineKind::Interpreter);
    run_tlbi_is_coherence(SmpEngineKind::Jit);
}

#[test]
fn live_reims_gpu_ecam_bar_doorbell_and_msix_lpi() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    let (lpi_cfg, lpi_pend) = (DATA_PA + 0x1000, DATA_PA + 0x2000);
    machine.memory().write_gpa(Gpa(lpi_cfg), &[0xa1]).unwrap();
    machine.write_u64(GICR0_PROPBASER, lpi_cfg | 0xf).unwrap();
    machine.write_u64(GICR_BASE + 0x78, lpi_pend).unwrap();
    machine.write_u32(ITS_CTLR, 1).unwrap();
    machine
        .map_msi_event(pci_requester_id(GPU_SLOT, 0), 0, GPU_LPI, 0)
        .unwrap();
    let mock = machine.devices().gpu.mock_backend().unwrap().clone();
    emit_irq_handler(&machine);

    let mut asm = Asm::new();
    asm.mov_imm(1, VECTOR_PA);
    asm.msr(0xc600, 1);
    asm.mov_imm(1, GICD_CTLR);
    asm.mov_imm32(2, 0x32);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICR0_WAKER);
    asm.mov_imm32(2, 0);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICR0_CTLR);
    asm.mov_imm32(2, 1);
    asm.str32(2, 1, 0);
    asm.mov_imm32(2, 7);
    asm.msr(ICC_SRE_EL1, 2);
    asm.mov_imm32(2, 0xf8);
    asm.msr(ICC_PMR_EL1, 2);
    asm.mov_imm32(2, 1);
    asm.msr(ICC_IGRPEN1_EL1, 2);
    asm.mov_imm(1, ecam(GPU_SLOT, 0, 0));
    asm.ldr32(2, 1, 0);
    asm.mov_imm(3, RESULT_PA + 16);
    asm.str32(2, 3, 0);
    asm.mov_imm(1, ecam(GPU_SLOT, 0, 0x10));
    asm.mov_imm32(2, GPU_BAR0 as u32);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, ecam(GPU_SLOT, 0, 0x18));
    asm.mov_imm32(2, GPU_BAR2 as u32);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, ecam(GPU_SLOT, 0, 0x20));
    asm.mov_imm32(2, GPU_BAR4 as u32);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, ecam(GPU_SLOT, 0, 0x04));
    asm.mov_imm32(2, 6);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GPU_BAR0 + 0x800);
    asm.mov_imm(2, GITS_TRANSLATER_GPA);
    asm.str64(2, 1, 0);
    asm.mov_imm32(2, 0);
    asm.str32(2, 1, 8);
    asm.str32(2, 1, 12);
    asm.mov_imm(1, ecam(GPU_SLOT, 0, 0x40));
    asm.mov_imm32(2, 0x8000_0000);
    asm.str32(2, 1, 0);
    asm.daif_clr(2);
    asm.mov_imm(1, GPU_BAR4);
    asm.mov_imm32(2, 0x1234_5678);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GPU_BAR0 + MockReimsGpuBackend::INTERRUPT);
    asm.mov_imm32(2, 1);
    asm.str32(2, 1, 0);
    asm.nop();
    asm.nop();
    hvc_system_off(&mut asm);

    write_words(machine.memory(), ENTRY_PA, &asm.finish());
    let init = machine.initial_cpu_state();
    let (jit, outcome) = run_jit(machine, init, 2000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    assert_eq!(
        read_u32(jit.platform().memory(), RESULT_PA + 16),
        0x5247_1234
    );
    assert_eq!(
        read_u64(jit.platform().memory(), RESULT_PA),
        u64::from(GPU_LPI)
    );
    assert_eq!(read_u64(jit.platform().memory(), RESULT_PA + 8), 0x600d);
    assert!(mock.events().contains(&MockEvent::Page(0, 0x1234_5678)));
}
