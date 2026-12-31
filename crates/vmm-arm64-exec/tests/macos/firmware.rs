#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
//! Deterministic regression suite for VMApple dual-window JIT execution (`FW_BASE` + `RAM_BASE`).

use crate::common::{Asm, RAM_BASE, read_bytes, write_words};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use vmm_arm64_exec::jit::{JitPlatform, JitStats, Ram, Tier1JitEngine};
use vmm_arm64_exec::platform::{
    Arm64Machine, Arm64MachineBackends, Arm64MachineConfig, vmapple_misc::FW_BASE,
};
use vmm_arm64_exec::{
    CpuState, ExitReason, Interpreter, Platform, TranslationMode, default_macos_config,
};
use vmm_contracts::{
    AddressRangeKind, BusAccessResult, Gpa, GuestMemory, MemoryLayout, MemoryProt, VmmError,
};
use vmm_core::memory::{AlignedBacking, GuestMemoryManager, RegionLease};

const TEST_RAM: u64 = 8 << 20;
const RAM_CODE: u64 = RAM_BASE + 0x4000;
const RAM_BUF: u64 = RAM_BASE + 0x1_0000;
const RAM_VECTOR: u64 = RAM_BASE + 0x2_0000;
const FW_DATA: u64 = FW_BASE + 0x4_0000;
const BLR_X9: u32 = 0xd63f_0120;
const IC_IALLU: u32 = 0xd508_751f;
const IC_IVAU_X9: u32 = 0xd50b_7529;
const DSB_ISH: u32 = 0xd503_3b9f;
const ISB: u32 = 0xd503_3fdf;
const ADD_X0_X0_1: u32 = 0x9100_0400;
const ADD_X0_X0_7: u32 = 0x9100_1c00;
const B_NEG4: u32 = 0x17ff_ffff;
const RET: u32 = 0xd65f_03c0;

fn words_to_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn vmapple(fw: &[u32]) -> Arm64Machine {
    let cfg = Arm64MachineConfig::vmapple(TEST_RAM).with_vcpus(2);
    let b = Arm64MachineBackends {
        vmapple_firmware: Some(words_to_bytes(fw)),
        ..Default::default()
    };
    Arm64Machine::new_with_backends(cfg, b).unwrap()
}

fn init_ram(mem: &GuestMemoryManager, base: u64, count: u32) {
    let mut data = Vec::with_capacity(count as usize * 4);
    for i in 0..count {
        let w = i.wrapping_mul(0x9e37_79b1) ^ 0xa5a5_5a5a;
        data.extend_from_slice(&w.to_le_bytes());
    }
    mem.write_gpa(Gpa(base), &data).unwrap();
}

fn assert_hot(s: JitStats, min_hits: u64) {
    assert_eq!((s.cache_flushes, s.arena_resets), (0, 0), "{s:?}");
    assert!(
        s.fast_hits >= min_hits && s.compiled_blocks > 0 && s.native_retired > 0,
        "{s:?}"
    );
}

fn map_rx_fw(len: usize, words: &[u32]) -> (Arc<GuestMemoryManager>, RegionLease) {
    let mem = Arc::new(GuestMemoryManager::empty(MemoryLayout::vmapple_arm64()).unwrap());
    let backing = Arc::new(AlignedBacking::allocate(len).unwrap());
    let map = |prot| {
        mem.map_region_slice(
            Gpa(FW_BASE),
            backing.clone(),
            0,
            len as u64,
            AddressRangeKind::Firmware,
            prot,
            true,
        )
        .unwrap()
    };
    let tmp = map(MemoryProt::RWX);
    mem.write_gpa(Gpa(FW_BASE), &words_to_bytes(words)).unwrap();
    mem.unmap_region_and_wait(tmp, Duration::from_secs(1))
        .unwrap();
    map(MemoryProt::RX);
    let lease = mem.acquire_lease(Gpa(FW_BASE), len).unwrap();
    assert!(!lease.prot().write, "ROM lease must be read-only");
    (mem, lease)
}

fn new_jit<P: JitPlatform>(plat: P, cpu: CpuState) -> Tier1JitEngine<P> {
    let mut jit = Tier1JitEngine::new(default_macos_config(), plat, 0).unwrap();
    jit.replace_state(cpu).unwrap();
    jit
}

/// Test 1: Firmware loop (`FW_BASE`) performing >= 4,096 4-byte RAM loads and stores (`RAM_BASE`).
#[test]
fn firmware_4096_ram_word_loads_and_stores_have_zero_cache_thrash() {
    const ITERS: u32 = 4096;
    let mut a = Asm::new();
    a.mov_imm(1, RAM_BUF);
    a.mov_imm(2, RAM_BUF + 0x1_0000);
    a.mov_imm(3, u64::from(ITERS));
    a.mov_imm(4, 0);
    a.mov_imm(5, 0x1357_9bdf);
    a.label("loop");
    a.ldr32(6, 1, 0);
    a.eor_reg(6, 6, 5);
    a.str32(6, 2, 0);
    a.add_imm(4, 4, 1);
    a.eor_reg(4, 4, 6);
    a.add_imm(1, 1, 4);
    a.add_imm(2, 2, 4);
    a.sub_imm(3, 3, 1);
    a.cbnz(3, "loop", true);
    a.hvc(1);
    let fw = a.finish();

    let interp_m = vmapple(&fw);
    init_ram(interp_m.memory(), RAM_BUF, ITERS);
    let cpu = interp_m.initial_cpu_state();
    assert_eq!(cpu.pc, FW_BASE);
    let (vm, vm_out) = crate::common::run_interpreter(interp_m, cpu.clone(), 200_000);
    assert_eq!(vm_out.reason, ExitReason::Hvc(1));
    let dst = RAM_BUF + 0x1_0000;
    let expected = read_bytes(vm.platform().memory(), dst, ITERS as usize * 4);

    // 1a) Direct `Tier1JitEngine<Arm64Machine>`
    let jit_m = vmapple(&fw);
    init_ram(jit_m.memory(), RAM_BUF, ITERS);
    let (jit, jit_out) = crate::common::run_jit(jit_m, cpu.clone(), 200_000);
    assert_eq!((jit_out, jit.state()), (vm_out, vm.state()));
    assert_eq!(
        read_bytes(jit.platform().memory(), dst, expected.len()),
        expected
    );
    assert_hot(jit.stats(), u64::from(ITERS));

    // 1b) Per-vCPU `Tier1JitEngine<PlatformContext>` + XMM probe on FW_BASE
    let smp_m = vmapple(&fw);
    init_ram(smp_m.memory(), RAM_BUF, ITERS);
    let mut jp = new_jit(smp_m.vcpu_platform(0).unwrap(), cpu);
    let (probed, xmm_ok) = jp.run_one_block_checking_xmm(4).unwrap();
    assert!(probed > 0 && xmm_ok);
    assert_eq!(jp.run(200_000).unwrap().reason, ExitReason::Hvc(1));
    assert_eq!(jp.state(), vm.state());
    assert_eq!(read_bytes(smp_m.memory(), dst, expected.len()), expected);
    assert_hot(jp.stats(), u64::from(ITERS));
}

/// Test 2: Firmware (`FW_BASE`) calling RAM code (`RAM_BASE + 0x4000`) via `BLR`/`RET`.
#[test]
fn firmware_to_ram_blr_ret_roundtrips_keep_cache_hot() {
    const ITERS: u32 = 256;
    let mut callee = Asm::new();
    callee.ldr32(7, 1, 0);
    callee.add_imm(7, 7, 17);
    callee.str32(7, 2, 0);
    callee.eor_reg(0, 0, 7);
    callee.ret();
    let ram_words = callee.finish();

    let mut fw = Asm::new();
    fw.mov_imm(0, 0xfeed_face);
    fw.mov_imm(1, RAM_BUF);
    fw.mov_imm(2, RAM_BUF + 0x4000);
    fw.mov_imm(3, u64::from(ITERS));
    fw.mov_imm(9, RAM_CODE);
    fw.label("call_loop");
    fw.ldr32(8, 1, 0);
    fw.emit(BLR_X9);
    fw.ldr32(10, 2, 0);
    fw.eor_reg(0, 0, 8);
    fw.eor_reg(0, 0, 10);
    fw.add_imm(1, 1, 4);
    fw.add_imm(2, 2, 4);
    fw.sub_imm(3, 3, 1);
    fw.cbnz(3, "call_loop", true);
    fw.hvc(2);
    let fw_words = fw.finish();

    let (interp_m, jit_m) = (vmapple(&fw_words), vmapple(&fw_words));
    for m in [&interp_m, &jit_m] {
        init_ram(m.memory(), RAM_BUF, ITERS);
        write_words(m.memory(), RAM_CODE, &ram_words);
    }
    let cpu = interp_m.initial_cpu_state();
    let (vm, vm_out) = crate::common::run_interpreter(interp_m, cpu.clone(), 100_000);
    assert_eq!(vm_out.reason, ExitReason::Hvc(2));
    let dst = RAM_BUF + 0x4000;
    let expected = read_bytes(vm.platform().memory(), dst, ITERS as usize * 4);

    let mut jit = new_jit(jit_m.vcpu_platform(0).unwrap(), cpu);
    assert_eq!(jit.run(100_000).unwrap(), vm_out);
    assert_eq!(jit.state(), vm.state());
    assert_eq!(read_bytes(jit_m.memory(), dst, expected.len()), expected);
    assert_hot(jit.stats(), 1);
    assert!(jit.stats().chained_transitions > 0, "{:?}", jit.stats());
}

/// Read-only firmware ROM platform with 1 or 2 distinct host backings at identical `(FW_BASE, len, RX)`.
struct RomBankPlatform {
    ram_mem: Arc<GuestMemoryManager>,
    ram: RegionLease,
    fw_mems: Vec<Arc<GuestMemoryManager>>,
    fw_leases: Vec<RegionLease>,
    bank: Arc<AtomicUsize>,
    fw_calls: Arc<AtomicUsize>,
    flip_at: Arc<AtomicUsize>,
}

fn in_lease(l: &RegionLease, gpa: Gpa, len: usize) -> bool {
    gpa.0
        .checked_sub(l.gpa().0)
        .and_then(|o| o.checked_add(len as u64))
        .is_some_and(|e| e <= l.len() as u64)
}

impl RomBankPlatform {
    fn new(fw_len: usize, banks: &[&[u32]], ram_code: &[u32], vector: &[u32]) -> Self {
        let ram_mem = Arc::new(GuestMemoryManager::empty(MemoryLayout::vmapple_arm64()).unwrap());
        let ram_len = 0x10_0000usize;
        let backing = Arc::new(AlignedBacking::allocate(ram_len).unwrap());
        ram_mem
            .map_region_slice(
                Gpa(RAM_BASE),
                backing,
                0,
                ram_len as u64,
                AddressRangeKind::Ram,
                MemoryProt::RWX,
                true,
            )
            .unwrap();
        if !ram_code.is_empty() {
            write_words(&ram_mem, RAM_CODE, ram_code);
        }
        if !vector.is_empty() {
            write_words(&ram_mem, RAM_VECTOR + 0x200, vector);
        }
        let ram = ram_mem.acquire_lease(Gpa(RAM_BASE), ram_len).unwrap();
        let (fw_mems, fw_leases): (Vec<_>, Vec<_>) =
            banks.iter().map(|w| map_rx_fw(fw_len, w)).unzip();
        if fw_leases.len() >= 2 {
            assert_ne!(fw_leases[0].host_ptr(), fw_leases[1].host_ptr());
        }
        Self {
            ram_mem,
            ram,
            fw_mems,
            fw_leases,
            bank: Arc::new(AtomicUsize::new(0)),
            fw_calls: Arc::new(AtomicUsize::new(0)),
            flip_at: Arc::new(AtomicUsize::new(0)),
        }
    }
    fn rom_words(&self, count: usize) -> Vec<u32> {
        let mut buf = vec![0u8; count * 4];
        self.fw_mems[0].read_gpa(Gpa(FW_BASE), &mut buf).unwrap();
        let (chunks, _) = buf.as_chunks::<4>();
        chunks.iter().copied().map(u32::from_le_bytes).collect()
    }
}

impl Platform for RomBankPlatform {
    fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        if in_lease(&self.fw_leases[0], gpa, bytes.len()) {
            self.fw_mems[self.bank.load(Ordering::Acquire)].read_gpa(gpa, bytes)?;
        } else {
            self.ram_mem.read_gpa(gpa, bytes)?;
        }
        Ok(BusAccessResult::Handled)
    }
    fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError> {
        if in_lease(&self.fw_leases[0], gpa, bytes.len()) {
            return Ok(BusAccessResult::Fault);
        }
        self.ram_mem.write_gpa(gpa, bytes)?;
        Ok(BusAccessResult::Handled)
    }
    fn is_ram_pa(&self, pa: Gpa, len: usize) -> bool {
        in_lease(&self.ram, pa, len) || in_lease(&self.fw_leases[0], pa, len)
    }
}

impl JitPlatform for RomBankPlatform {
    fn ram(&self) -> Option<Ram<'_>> {
        Some(Ram::Lease(&self.ram))
    }
    fn firmware_ram(&self) -> Option<Ram<'_>> {
        let n = self.fw_calls.fetch_add(1, Ordering::AcqRel) + 1;
        let target = self.flip_at.load(Ordering::Acquire);
        if target != 0 && n == target {
            self.bank.store(1, Ordering::Release);
        }
        Some(Ram::Lease(
            &self.fw_leases[self.bank.load(Ordering::Acquire)],
        ))
    }
}

/// Test 3: Read-only firmware ROM write protection + RWX VMApple `.data` vs SMC coherence.
#[test]
fn firmware_rom_write_protection_and_vmapple_data_coherence() {
    let mut h = Asm::new();
    h.add_imm(19, 19, 1);
    h.mrs(20, 0xc201);
    h.add_imm(20, 20, 4);
    h.msr(0xc201, 20);
    h.eret();
    let vec_words = h.finish();

    let mut rh = Asm::new();
    rh.mov_imm(11, FW_BASE + 0x100);
    rh.mov_imm32(12, 0xdead_beef);
    rh.str32(12, 11, 0);
    rh.add_imm(0, 0, 5);
    rh.ret();
    let ram_words = rh.finish();

    let mut fw = Asm::new();
    fw.mov_imm(0, 1);
    fw.mov_imm(19, 0);
    fw.mov_imm(1, RAM_BUF);
    fw.str32(0, 1, 0);
    fw.mov_imm(9, FW_BASE + 0x100);
    fw.emit(BLR_X9);
    fw.mov_imm32(12, 0xbad0_c0de);
    fw.str32(12, 9, 0);
    fw.mov_imm(10, RAM_CODE);
    fw.mov_reg(9, 10);
    fw.emit(BLR_X9);
    fw.mov_imm(9, FW_BASE + 0x100);
    fw.emit(BLR_X9);
    fw.hvc(3);
    let mut fw_words = fw.finish();
    fw_words.resize(0x100 / 4, 0xd503_201f);
    fw_words.extend([0x9100_0c00, RET]);

    let mut cpu = CpuState {
        pc: FW_BASE,
        ..Default::default()
    };
    cpu.sys.vbar_el1 = RAM_VECTOR;
    (cpu.pstate.el, cpu.pstate.spsel) = (1, true);

    let p_vm = RomBankPlatform::new(0x10_0000, &[&fw_words], &ram_words, &vec_words);
    let mut vm =
        Interpreter::new(default_macos_config(), TranslationMode::SoftTlb, p_vm, 0).unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    let vm_out = vm.run(10_000).unwrap();
    assert_eq!(
        (vm_out.reason, vm.state().x[0], vm.state().x[19]),
        (ExitReason::Hvc(3), 12, 2)
    );

    let p_jit = RomBankPlatform::new(0x10_0000, &[&fw_words], &ram_words, &vec_words);
    let mut jit = new_jit(p_jit, cpu);
    assert_eq!(jit.run(10_000).unwrap(), vm_out);
    assert_eq!(jit.state(), vm.state());
    assert_eq!(jit.platform().rom_words(fw_words.len()), fw_words);
    assert_eq!(
        (jit.stats().cache_flushes, jit.stats().arena_resets),
        (0, 0)
    );

    // 3b) RWX VMApple `.data` keeps cache hot; SMC on compiled firmware invalidates cleanly.
    let mut rwx = Asm::new();
    rwx.mov_imm(0, 0);
    rwx.mov_imm(1, FW_DATA);
    rwx.mov_imm(2, 0x42);
    rwx.str32(2, 1, 0);
    rwx.ldr32(3, 1, 0);
    rwx.mov_imm(9, FW_BASE + 0x100);
    rwx.emit(BLR_X9);
    rwx.hvc(4);
    rwx.mov_imm32(4, ADD_X0_X0_7);
    rwx.str32(4, 9, 0);
    for op in [IC_IALLU, DSB_ISH, ISB, BLR_X9] {
        rwx.emit(op);
    }
    rwx.hvc(5);
    let mut rwx_words = rwx.finish();
    rwx_words.resize(0x100 / 4, 0xd503_201f);
    rwx_words.extend([ADD_X0_X0_1, RET]);

    let (m_i, m_j) = (vmapple(&rwx_words), vmapple(&rwx_words));
    let s0 = m_i.initial_cpu_state();
    let mut vm2 =
        Interpreter::new(default_macos_config(), TranslationMode::SoftTlb, m_i, 0).unwrap();
    vm2.replace_state(s0.clone()).unwrap();
    let mut jit2 = new_jit(m_j.vcpu_platform(0).unwrap(), s0);
    assert_eq!(vm2.run(10_000).unwrap().reason, ExitReason::Hvc(4));
    assert_eq!(jit2.run(10_000).unwrap().reason, ExitReason::Hvc(4));
    assert_eq!(jit2.state(), vm2.state());
    assert_eq!((jit2.state().x[3], jit2.stats().cache_flushes), (0x42, 0));
    assert_eq!(vm2.run(10_000).unwrap().reason, ExitReason::Hvc(5));
    assert_eq!(jit2.run(10_000).unwrap().reason, ExitReason::Hvc(5));
    assert_eq!((jit2.state(), jit2.state().x[0]), (vm2.state(), 8));
    assert!(jit2.stats().cache_flushes >= 1, "{:?}", jit2.stats());
}

/// Test 4: `IC IALLU` and `IC IVAU` invalidation when RAM code called from firmware is patched.
#[test]
fn ic_iallu_and_ic_ivau_invalidate_patched_ram_code_called_from_firmware() {
    for (label, ic_word) in [("IC IALLU", IC_IALLU), ("IC IVAU", IC_IVAU_X9)] {
        let mut fw = Asm::new();
        fw.mov_imm(0, 0);
        fw.mov_imm(9, RAM_CODE);
        fw.mov_imm(3, 8);
        fw.label("pre");
        fw.emit(BLR_X9);
        fw.sub_imm(3, 3, 1);
        fw.cbnz(3, "pre", true);
        fw.mov_imm32(4, ADD_X0_X0_7);
        fw.str32(4, 9, 0);
        for op in [ic_word, DSB_ISH, ISB] {
            fw.emit(op);
        }
        fw.mov_imm(3, 8);
        fw.label("post");
        fw.emit(BLR_X9);
        fw.sub_imm(3, 3, 1);
        fw.cbnz(3, "post", true);
        fw.hvc(6);
        let fw_words = fw.finish();

        let (m_i, m_j) = (vmapple(&fw_words), vmapple(&fw_words));
        write_words(m_i.memory(), RAM_CODE, &[ADD_X0_X0_1, RET]);
        write_words(m_j.memory(), RAM_CODE, &[ADD_X0_X0_1, RET]);
        let cpu = m_i.initial_cpu_state();
        let (vm, vm_out) = crate::common::run_interpreter(m_i, cpu.clone(), 50_000);
        let mut jit = new_jit(m_j.vcpu_platform(0).unwrap(), cpu);
        assert_eq!(jit.run(50_000).unwrap(), vm_out, "{label}");
        assert_eq!((vm_out.reason, jit.state().x[0]), (ExitReason::Hvc(6), 64));
        assert_eq!(jit.state(), vm.state(), "{label}");
        assert!(jit.stats().cache_flushes >= 1 && jit.stats().arena_resets == 0);
    }
}

/// Test 5 (Critic B1): Swapping `firmware_ram()` backing pointer with identical `(base, len, prot)`
/// resets the code cache across dispatches AND bails out safely on final-borrow switch.
#[test]
fn firmware_backing_pointer_switch_resets_code_cache_and_bails_on_final_borrow() {
    let (b0, b1) = ([ADD_X0_X0_1, B_NEG4], [ADD_X0_X0_7, B_NEG4]);
    let cpu = CpuState {
        pc: FW_BASE,
        ..Default::default()
    };
    let mk = || {
        let p = RomBankPlatform::new(0x1000, &[&b0, &b1], &[], &[]);
        let (b, c, f) = (p.bank.clone(), p.fw_calls.clone(), p.flip_at.clone());
        let mut j = new_jit(p, cpu.clone());
        assert_eq!(j.run(2).unwrap().retired, 2);
        assert_eq!((j.state().x[0], j.state().pc), (1, FW_BASE));
        assert_eq!(j.stats().cache_flushes, 0);
        (j, b, c, f)
    };
    // 5a) Dispatch-boundary swap: ADD #1 then ADD #7 -> x0 == 8, cache_flushes > 0.
    let (mut j1, bank, _, _) = mk();
    bank.store(1, Ordering::Release);
    assert_eq!(j1.run(2).unwrap().retired, 2);
    assert_eq!((j1.state().x[0], j1.state().pc), (8, FW_BASE));
    assert!(j1.stats().cache_flushes > 0);
    // 5b) Final-borrow swap inside dispatch: bail out, never execute stale Bank 0 entry.
    let (mut j2, _, calls2, flip2) = mk();
    calls2.store(0, Ordering::Release);
    flip2.store(1, Ordering::Release);
    assert_eq!(j2.run(2).unwrap().retired, 2);
    assert_eq!((j2.state().x[0], j2.state().pc), (8, FW_BASE));
    assert!(j2.stats().cache_flushes > 0);
    // 5c) Final-borrow swap inside XMM probe: bail out with Err and leave x0 unchanged.
    let (mut j3, _, calls3, flip3) = mk();
    calls3.store(0, Ordering::Release);
    flip3.store(2, Ordering::Release);
    let err = j3.run_one_block_checking_xmm(1).unwrap_err();
    assert!(matches!(err, VmmError::InvalidConfig(m) if m.contains("window changed")));
    assert_eq!(j3.state().x[0], 1);
    assert!(j3.stats().cache_flushes > 0);
}
