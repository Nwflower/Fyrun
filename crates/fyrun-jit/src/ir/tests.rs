use super::*;
use crate::{
    abi::{CTX, FAST, slot},
    compile::{Source, lower},
    emit_x64::{Alu, Encoder, Reg::R8},
    tlb::Layout,
};
use fyrun_arm64::PauthPolicy;
use fyrun_types::VmmError;

fn build_ir(pc: u64, words: &[u32], page: Option<&[u32]>, guard: StoreGuard) -> Ir {
    let mut ir = Ir::default();
    ir.build(pc, words, page, guard);
    ir
}

fn emit(ir: &Ir, words: &[u32], guard: StoreGuard) -> Result<crate::compile::Block, VmmError> {
    let layout = Layout::new(&fyrun_arm64::CpuState::default(), 1024);
    let (sys, _) = crate::lower::sys::SysMode::new(
        &fyrun_arm64::CpuState::default(),
        crate::CntvctFastPath::Slow,
        guard == StoreGuard::None,
        (false, false, false, false),
    );
    let mut block = crate::compile::Block::default();
    lower(
        &mut block,
        ir,
        Source {
            pc: 0,
            words,
            page: None,
            tracing: false,
            watched: None,
        },
        crate::compile::CompileConfig {
            layout,
            chain_shift: 12,
            policy: PauthPolicy::NullCompat,
            simd: Default::default(),
            sys,
            physical_page: u64::MAX,
        },
        guard,
    )?;
    assert_eq!(block.lowered_insns as usize, words.len());
    Ok(block)
}

#[test]
fn store_guard_cleanup_is_path_specific() -> Result<(), VmmError> {
    use crate::abi::EXCL_ACTIVE;
    let words = [0xf900_03e0]; // STR X0,[SP]
    let mut clear = Encoder::default();
    clear.mem(false, &[0xc7], 0, CTX, EXCL_ACTIVE, false);
    clear.bytes.extend([0; 4]);
    let mut check = Encoder::default();
    check.memory_imm32(Alu::Cmp, CTX, EXCL_ACTIVE, 0);
    let mut unlock = Encoder::default();
    unlock.unlock_line();
    for guard in [StoreGuard::Up, StoreGuard::None, StoreGuard::Smp] {
        let block = emit(&build_ir(0, &words, None, guard), &words, guard)?;
        let (hot, cold) = block.code.bytes.split_at(block.hot_len);
        let count = |bytes: &[u8], op: &Encoder| {
            bytes
                .windows(op.bytes.len())
                .filter(|w| *w == op.bytes)
                .count()
        };
        assert_eq!(count(hot, &clear), 0);
        assert_eq!(count(hot, &check), usize::from(guard == StoreGuard::Up));
        let smp = usize::from(guard == StoreGuard::Smp);
        assert_eq!((count(hot, &unlock), count(cold, &unlock)), (smp, smp));
    }
    Ok(())
}

#[test]
fn group_permission_and_width_limits() {
    let build = |words: &[u32]| build_ir(0, words, None, StoreGuard::Up);
    let ldr = 0xf940_0260; // LDR X0,[X19]
    let str = 0xf900_0260;
    let nop = 0xd503_201f;
    let ir = build(&[ldr, str, str, ldr]);
    assert_eq!(ir.spans.len(), 3);
    assert_eq!((ir.spans[1].first, ir.spans[1].last), (1, 2));
    for (base, limit) in [(ldr, 256), (0xf940_03e0, 512)] {
        let at = |bytes: u32| base | ((bytes / 8) << 10);
        assert_eq!(build(&[base, at(4088)]).spans.len(), 1);
        assert_eq!(build(&[base, at(4096)]).spans.len(), 2);
        let ir = build(&[base, nop, at(limit - 8), at(limit)]);
        assert_eq!(ir.spans.len(), 2);
        assert_eq!(ir.spans[0].last, 2);
        assert!(!ir.spans[0].adjacent);
        assert_eq!(build(&[at(limit), nop, base]).spans.len(), 2);
        assert_eq!(build(&[base, at(3000), nop, base]).spans.len(), 2);
    }
    assert_eq!(
        build(&[ldr, ldr, 0x9100_0422, 0x9100_0464, 0x9100_04a6]).next_use[0][19],
        u16::MAX
    );
    assert_eq!(
        build(&[str, str | 19, 0x9100_0422, 0x9100_0464, 0x9100_04a6]).next_use[0][19],
        1
    );
}

#[test]
fn adjacent_zero_pairs_keep_ax_without_alignment_fallback() -> Result<(), VmmError> {
    use crate::emit::x64::Reg::{Ax, Dx, R9, R13, Sp};
    let words = [0, 16, 32, 48].map(|off| 0xa900_7c1f | (off << 12)); // STP XZR,XZR,[X0,#off]
    let guard = StoreGuard::Up;
    let ir = build_ir(0, &words, None, guard);
    assert_eq!(ir.spans.len(), 1);
    let mut layout = Layout::new(&fyrun_arm64::CpuState::default(), 1024);
    layout.check_alignment = false;
    for horizon in [[u16::MAX; 31], [4; 31]] {
        let mut code = Encoder::default();
        code.regs.next_use = Some(horizon);
        for n in &ir.nodes {
            let a = n.access.ok_or(VmmError::Unsupported("expected STP"))?;
            code.grouped_memory(n, a, &ir.spans[0], layout, guard)?;
            code.prefix += 1;
        }
        let contains = |op: Encoder| code.bytes.windows(op.bytes.len()).any(|w| w == op.bytes);
        let mut pin = Encoder::default();
        pin.mov(R13, Ax, true);
        let mut spill = Encoder::default();
        spill.lea(Sp, Sp, -256);
        let mut align = Encoder::default();
        align.immediate(Alu::And, Dx, 7);
        assert!(!contains(pin) && !contains(spill) && !contains(align));
        for off in (0..64).step_by(8) {
            let mut store = Encoder::default();
            store.store(Ax, off, R9, 8);
            assert!(contains(store));
        }
    }
    Ok(())
}

#[test]
fn micro_ir_emitted_lookups_and_bytes() -> Result<(), VmmError> {
    // X19 and SP reads overlap X20 writes. No adjacent accesses share a base.
    let words = [
        0xf940_0260,
        0x9100_0401,
        0xf900_0282,
        0xf940_03e3,
        0xca02_0024,
        0xf940_0661,
        0xaa03_0085,
        0xf940_0be5,
        0xd37f_f8a6,
        0xf900_0e86,
        0xf940_13e7,
        0xf940_1268,
        0xf900_1289,
    ];
    let mut probe = Encoder::default();
    probe.alu_mem(Alu::Add, R8, CTX, FAST, true);
    let metrics = |block: crate::compile::Block| {
        let bytes = block.code.bytes;
        let count = bytes
            .windows(probe.bytes.len())
            .filter(|w| *w == probe.bytes)
            .count();
        (count, block.hot_len, bytes.len())
    };
    for (mode, guard, expected) in [
        ("UP", StoreGuard::Up, 3),
        ("lockfree", StoreGuard::None, 3),
        ("reserved", StoreGuard::Smp, 5),
    ] {
        let mut ir = build_ir(0, &words, None, guard);
        let grouped = metrics(emit(&ir, &words, guard)?);
        for n in &mut ir.nodes {
            n.group = None;
        }
        ir.spans.clear();
        ir.analyze();
        let scalar = metrics(emit(&ir, &words, guard)?);
        println!("{mode} (lookups, hot, total) scalar={scalar:?} grouped={grouped:?}");
        assert_eq!((scalar.0, grouped.0), (9, expected));
        assert!(grouped.1 < scalar.1);
        assert!(grouped.2 < scalar.2);
    }
    Ok(())
}

#[test]
fn micro_ir_dirty_hot_base_survives_dead_temporaries() -> Result<(), VmmError> {
    let mut words = Vec::new();
    for _ in 0..3 {
        words.push(0x9101_0273); // ADD X19,X19,#64
        words.extend((0..9).map(|r| 0xd280_0000 | ((r + 1) << 5) | r));
    }
    let guard = StoreGuard::Up;
    let mut ir = build_ir(0, &words, None, guard);
    let traffic = |bytes: Vec<u8>| {
        let mut counts = [0; 2];
        for host in crate::regalloc::HOST {
            let mut load = Encoder::default();
            let mut store = Encoder::default();
            load.load(host, CTX, slot(19), 8, false);
            store.store(CTX, slot(19), host, 8);
            for (idx, op) in [load, store].iter().enumerate() {
                counts[idx] += bytes
                    .windows(op.bytes.len())
                    .filter(|w| *w == op.bytes)
                    .count();
            }
        }
        counts
    };
    let guided = traffic(emit(&ir, &words, guard)?.code.bytes);
    ir.next_use.clear();
    let lru = traffic(emit(&ir, &words, guard)?.code.bytes);
    println!("X19 [loads, stores] LRU={lru:?} guided={guided:?}");
    assert_eq!(guided, [1, 1]);
    assert_eq!(lru, [3, 3]);
    Ok(())
}

#[test]
fn micro_ir_boundaries_and_inline_flag_liveness() {
    let build = |words: &[u32]| build_ir(0, words, None, StoreGuard::Up);
    let ldr = 0xf940_0260;
    for split in [
        0x9101_0273,
        0xd503_3bbf,
        0xf840_8661,
        0xf940_0273,
        0xd503_3f5f,
    ] {
        let ir = build(&[ldr, split, ldr]);
        assert_ne!(ir.nodes[0].group, ir.nodes[2].group);
    }
    let subs = 0xf100_0400;
    let add = 0x9100_0401;
    let adc = 0x9a1f_03ee;
    assert!(build(&[subs, add, subs]).flags_dead(0));
    for observe in [ldr, adc, 0xd503_3bbf, 0xd400_0001] {
        assert!(!build(&[subs, observe, subs]).flags_dead(0));
    }
    let mut page = [0u32; 1024];
    page[..7].copy_from_slice(&[subs, 0x9400_0003, subs, 0x1400_0000, add, add, 0xd65f_03c0]);
    let ir = build_ir(0, &page[..64], Some(&page), StoreGuard::Up);
    assert_eq!(
        ir.nodes.iter().map(|n| n.pc).collect::<Vec<_>>(),
        [0, 4, 16, 20, 24, 8, 12]
    );
    assert!(ir.next_use.is_empty());
    // Distinct X1..X6 in the leaf push the path over the pressure threshold.
    page[4..6].copy_from_slice(&[0x8b03_0022, 0x8b06_0085]);
    let ir = build_ir(0, &page[..64], Some(&page), StoreGuard::Up);
    assert_eq!(
        (ir.next_use[0][0], ir.next_use[0][30], ir.next_use[1][30]),
        (u16::MAX, u16::MAX, 4)
    );
    assert!(ir.flags_dead(0));
    assert!(!ir.flags_dead(5));
}
