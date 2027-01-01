//! Bounded same-page control flow. Record the actual path before lowering.
use super::ir::IrNode;
use super::ram::Ram;
use fyrun_arm64::{Branch, ExtOp, Instruction};
use fyrun_types::VmmError;

pub(super) struct Fetch {
    pub words: Vec<u32>,
    entry: usize,
    whole: bool,
}

impl Fetch {
    pub fn new(
        ram: &Ram<'_>,
        fw: Option<&Ram<'_>>,
        pa: u64,
        inline: bool,
        mut words: Vec<u32>,
    ) -> Result<Self, VmmError> {
        let entry = (pa as usize & 4095) / 4;
        words.clear();
        ram.fetch_words(fw, pa, (1024 - entry).min(64), &mut words)?;
        // Most blocks never leave the original fetch. Avoid reading 1024 words
        // on every translation. A short RAM/firmware window is never spliced.
        if inline
            && words.iter().enumerate().any(|(i, &w)| {
                if w & 0x7c00_0000 != 0x1400_0000 {
                    return false;
                }
                let target = (entry + i) as i32 + ((w << 6) as i32 >> 6);
                (0..1024).contains(&target) && !(entry..=entry + i).contains(&(target as usize))
            })
        {
            let start = words.len();
            ram.fetch_words(fw, pa & !4095, 1024, &mut words)?;
            if words.len() == start + 1024 {
                return Ok(Self {
                    words,
                    entry: start + entry,
                    whole: true,
                });
            }
            words.truncate(start);
        }
        Ok(Self {
            words,
            entry: 0,
            whole: false,
        })
    }
    pub fn tail(&self) -> &[u32] {
        &self.words[self.entry..]
    }
    pub fn page(&self) -> Option<&[u32]> {
        self.whole.then(|| &self.words[self.words.len() - 1024..])
    }
}

// Inspect already decoded callee instructions as we append them. A failed
// leaf prediction keeps the inlined prefix and ends at the actual branch.
fn leaf_body(node: &IrNode) -> bool {
    if node.defs & (1 << 30) != 0 {
        return false;
    }
    match node.insn {
        Ok(Instruction::Nop | Instruction::Integer { .. } | Instruction::Pauth { .. }) => true,
        Ok(Instruction::IntExt(i)) => !matches!(i.op, ExtOp::Crc { .. }),
        _ => node
            .access
            .is_some_and(|a| a.transfer.rt != 30 && a.transfer.second != Some(30)),
    }
}

pub(super) fn flatten<'a>(
    nodes: &mut Vec<IrNode>,
    mut pc: u64,
    mut words: &'a [u32],
    page: Option<&'a [u32]>,
) -> (u32, usize) {
    let mut touched_gprs = 0;
    let mut fixed_mem_count = 0;
    let mut visited = [false; 1024];
    let mut hops = 0;
    let mut resume = None;
    while nodes.len() < 64 && !words.is_empty() {
        let index = (pc as usize & 4095) / 4;
        if page.is_some() && visited[index] {
            break;
        }
        visited[index] = true;
        let mut node = IrNode::decode(pc, words[0]);
        touched_gprs |= node.uses | node.defs;
        fixed_mem_count += usize::from(node.access.and_then(|a| a.fixed()).is_some());
        words = &words[1..];
        let next = pc.wrapping_add(4);
        if let Ok(Instruction::Branch { kind, offset }) = node.insn {
            let target = pc.wrapping_add(offset);
            let dest = match (page, kind, resume.take()) {
                (Some(_), _, Some((addr, start)))
                    if node.word == 0xd65f_03c0
                        && nodes.len() > start
                        && nodes.len() - start <= 16 =>
                {
                    Some(addr)
                }
                (Some(_), Branch::Direct { link }, _)
                    if hops < 8
                        && nodes.len() < 63
                        && target >> 12 == pc >> 12
                        && !visited[(target as usize & 4095) / 4] =>
                {
                    hops += 1;
                    if link && next >> 12 == pc >> 12 {
                        resume = Some((next, nodes.len() + 1));
                    }
                    Some(target)
                }
                _ => None,
            };
            node.redirect = dest;
            if dest.is_some() && matches!(kind, Branch::Direct { link: false }) {
                node.is_barrier_or_call = false;
            }
            nodes.push(node);
            let (Some(page), Some(addr)) = (page, dest) else {
                break;
            };
            pc = addr;
            words = &page[(pc as usize & 4095) / 4..];
        } else {
            if resume.is_some() && !leaf_body(&node) {
                resume = None;
            }
            let stop = node.insn.is_err()
                || matches!(
                    node.insn,
                    Ok(Instruction::Eret
                        | Instruction::Svc(_)
                        | Instruction::Smc(_)
                        | Instruction::Hvc(1..)
                        | Instruction::Wfi)
                );
            nodes.push(node);
            if stop {
                break;
            }
            pc = next;
        }
    }
    (touched_gprs & 0x7fff_fffe, fixed_mem_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::x64::Encoder;
    use crate::{Tier1JitEngine, abi, compile::compile, lower::sys::SysMode, tlb::Layout};
    use fyrun_arm64::{CpuState, El0Trace, Interpreter, TranslationMode};
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, platform::RAM_BASE};
    use fyrun_types::{Gpa, GuestMemory};
    use std::sync::Arc;

    const ADD: u32 = 0x9100_0400;
    const RET: u32 = 0xd65f_03c0;
    const CALL: u32 = 0x9400_0004;
    const LOOP: [u32; 6] = [CALL, 0xf100_0421, 0x54ff_ffc1, 0x1400_0000, ADD, RET];

    fn run(
        words: &[u32],
        budget: u64,
        trace: Option<Arc<El0Trace>>,
    ) -> Result<Tier1JitEngine<fyrun_machine_arm64::platform::machine::Arm64VcpuPlatform>, VmmError>
    {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let mut cpu = m.initial_cpu_state();
        cpu.pc = RAM_BASE;
        cpu.sys.vbar_el1 = RAM_BASE;
        m.memory()
            .write_gpa(Gpa(RAM_BASE + 0x200), &0xd400_0022u32.to_le_bytes())?;
        cpu.x[0] = 0;
        cpu.x[1] = 32;
        cpu.x[2] = 1 << 52;
        let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        m.memory().write_gpa(Gpa(cpu.pc), &bytes)?;
        let cfg = m.config().exec_config;
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
        let mut jit = Tier1JitEngine::new(cfg, m.vcpu_platform(0)?, 0)?;
        vm.replace_state(cpu.clone())?;
        jit.replace_state(cpu)?;
        jit.set_el0_trace(trace);
        assert_eq!(vm.run(budget)?, jit.run(budget)?);
        assert_eq!(vm.state(), jit.state());
        Ok(jit)
    }

    #[test]
    fn leaf_loop_and_unconditional_cycle_fit_one_block() -> Result<(), VmmError> {
        let jit = run(&LOOP, 160, None)?;
        assert_eq!(
            (jit.stats().compiled_blocks, jit.stats().chained_transitions),
            (1, 31)
        );
        assert_eq!(jit.state().x[0], 32);
        let cycle = [0x1400_0002, 0, ADD, 0x17ff_fffd];
        let jit = run(&cycle, 96, None)?;
        assert_eq!((jit.stats().compiled_blocks, jit.state().x[0]), (1, 32));
        for budget in 63..=69 {
            run(&LOOP, budget, None)?;
        }
        Ok(())
    }

    #[test]
    fn leaf_abort_preserves_link_prefix_and_fault_pc() -> Result<(), VmmError> {
        let code = [CALL, 0x1400_0000, 0, 0, ADD, 0xf940_0043, RET];
        let jit = run(&code, 64, None)?;
        assert_eq!(
            (jit.state().x[30], jit.state().sys.elr_el1),
            (RAM_BASE + 4, RAM_BASE + 20)
        );
        assert_eq!(
            (jit.state().sys.esr_el1 >> 26, jit.stats().fast_misses),
            (0x25, 1)
        );
        assert_eq!(jit.stats().native_retired, 2);
        Ok(())
    }

    #[test]
    fn reject_lr_writers_watches_and_overlong_calls() -> Result<(), VmmError> {
        let scan_leaf_callee = |body: &[u32]| {
            let mut page = vec![0; 1024];
            page[0] = CALL;
            page[4..4 + body.len()].copy_from_slice(body);
            let mut nodes = Vec::new();
            flatten(&mut nodes, 0, &page, Some(&page));
            nodes
                .iter()
                .position(|n| n.word == RET && n.redirect == Some(4))
        };
        for op in [0x9100_041e, 0xa940_7800, 0xf840_87c0, CALL] {
            assert_eq!(scan_leaf_callee(&[op, RET]), None);
        }
        let mut long = [ADD; 18];
        long[17] = RET;
        assert_eq!(scan_leaf_callee(&long), None);
        long[16] = RET;
        assert_eq!(scan_leaf_callee(&long), Some(17));
        let t = Arc::new(El0Trace::with_watch_pcs(8, vec![RAM_BASE + 16])?);
        let jit = run(&LOOP, 160, Some(t.clone()))?;
        assert_eq!((t.pc_snapshot()[0].hits, jit.stats().slow_steps), (32, 32));
        Ok(())
    }

    #[test]
    fn poll_modes_cover_guard_and_unrolled_backedge() -> Result<(), VmmError> {
        for (daif, irq, tlbi) in [
            (3, true, false),
            (1, true, true),
            (2, true, false),
            (0, false, true),
        ] {
            let mut cpu = CpuState::default();
            cpu.pstate.daif = daif;
            let (mode, _) = SysMode::new(
                &cpu,
                crate::CntvctFastPath::Slow,
                false,
                (irq, tlbi, false, false),
            );
            let block = compile(
                0,
                &[ADD, 0x17ff_ffff],
                Layout::new(&cpu, 16),
                fyrun_arm64::PauthPolicy::NullCompat,
                false,
                (Default::default(), mode),
            )?;
            let loads = |offset| {
                let mut enc = Encoder::default();
                enc.load(
                    super::super::emit::x64::Reg::R11,
                    abi::CTX,
                    offset,
                    8,
                    false,
                );
                block
                    .code
                    .bytes
                    .windows(enc.bytes.len())
                    .filter(|w| *w == enc.bytes)
                    .count()
            };
            assert_eq!(loads(abi::IRQ_PENDING), 2 * usize::from(irq));
            assert_eq!(loads(abi::TLBI_EPOCH_PTR), 2 * usize::from(tlbi));
        }
        Ok(())
    }

    #[test]
    fn bp_pinned_budget_boundaries_retired_cntvct_self_loop_and_xmm_probe() -> Result<(), VmmError>
    {
        use crate::{CntvctFastPath, JitPlatform, Ram};
        use fyrun_arm64::Platform;
        use fyrun_types::BusAccessResult;
        // 1. Exact budget boundaries 0, 1, 2, 3, 63, 64, 65 across straight-line & self-loop.
        let mut seq = vec![ADD; 65];
        seq.push(0x1400_0000);
        for b in [0, 1, 2, 3, 63, 64, 65] {
            let j = run(&seq, b, None)?;
            assert_eq!(j.state().x[0], b);
        }
        // 2. Self-loop unrolled budget accounting across batch boundaries.
        let self_loop = [ADD, 0xf100_0421, 0x54ff_ffc1, 0x9100_0800];
        for b in [1, 2, 3, 4, 15, 35, 36, 37, 63, 64, 65, 96, 97] {
            run(&self_loop, b, None)?;
        }
        // 3. CNTVCT Retired mode mid-block reads RETIRED_BASE - BP + prefix.
        struct RetiredPlat<P>(P);
        impl<P: Platform> Platform for RetiredPlat<P> {
            fn read(&mut self, g: Gpa, b: &mut [u8]) -> Result<BusAccessResult, VmmError> {
                self.0.read(g, b)
            }
            fn write(&mut self, g: Gpa, b: &[u8]) -> Result<BusAccessResult, VmmError> {
                self.0.write(g, b)
            }
            fn cntvct_fast_path(&self) -> CntvctFastPath {
                CntvctFastPath::Retired
            }
        }
        impl<P: JitPlatform> JitPlatform for RetiredPlat<P> {
            fn ram(&self) -> Option<Ram<'_>> {
                self.0.ram()
            }
        }
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let (mut cpu, cfg) = (m.initial_cpu_state(), m.config().exec_config);
        cpu.pc = RAM_BASE;
        // MRS X0,CNTVCT; ADD; MRS X1,CNTVCT; ADD; ADD; MRS X2,CNTVCT; B back (loops 3x)
        let code = [
            0xd53b_e040u32,
            ADD,
            0xd53b_e041,
            ADD,
            ADD,
            0xd53b_e042,
            0xf100_0421,
            0x54ff_ff21,
        ];
        cpu.x[1] = 4;
        m.memory()
            .write_gpa(Gpa(cpu.pc), code.map(u32::to_le_bytes).as_flattened())?;
        let mut vm = Interpreter::new(
            cfg,
            TranslationMode::SoftTlb,
            RetiredPlat(m.vcpu_platform(0)?),
            0,
        )?;
        let mut jit = Tier1JitEngine::new(cfg, RetiredPlat(m.vcpu_platform(0)?), 0)?;
        vm.replace_state(cpu.clone())?;
        jit.replace_state(cpu.clone())?;
        assert_eq!(vm.run(28)?, jit.run(28)?);
        assert_eq!(vm.state(), jit.state());
        assert_eq!(jit.stats().slow_steps, 0);
        // 4. run_one_block_checking_xmm preserves all 8 GPRs (incl. BP) + 10 XMMs.
        let mut probe_jit = Tier1JitEngine::new(cfg, m.vcpu_platform(0)?, 0)?;
        m.memory()
            .write_gpa(Gpa(cpu.pc), [ADD; 8].map(u32::to_le_bytes).as_flattened())?;
        probe_jit.replace_state(cpu)?;
        let (ret, ok) = probe_jit.run_one_block_checking_xmm(8)?;
        assert_eq!((ret, ok), (8, true));
        Ok(())
    }

    #[test]
    fn same_page_non_leaf_bl_fuses_frames_and_preserves_mid_chain_abort() -> Result<(), VmmError> {
        let mut words: Vec<u32> = Vec::new();
        // 16-deep non-leaf chain: each frame is 5 words:
        // stp x29,x30,[sp,#-16]!; add x8,x8,#1; bl next(+3 words); ldp x29,x30,[sp],#16; ret
        for depth in 0..16 {
            words.push(0xa9bf_7bfd); // STP X29, X30, [SP, #-16]!
            words.push(0x9100_0508); // ADD X8, X8, #1
            words.push(if depth < 15 { 0x9400_0003 } else { 0xd503_201f }); // BL +3 or NOP
            words.push(0xa8c1_7bfd); // LDP X29, X30, [SP], #16
            words.push(0xd65f_03c0); // RET
        }
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let mut cpu = m.initial_cpu_state();
        (cpu.pc, cpu.sp_el1, cpu.x[30]) = (RAM_BASE, RAM_BASE + 0x1_0000, RAM_BASE + 0x800);
        m.memory().write_gpa(
            Gpa(cpu.pc),
            words
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>()
                .as_slice(),
        )?;
        m.memory()
            .write_gpa(Gpa(cpu.x[30]), &0x1400_0000u32.to_le_bytes())?;
        let cfg = m.config().exec_config;
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
        let mut jit = Tier1JitEngine::new(cfg, m.vcpu_platform(0)?, 0)?;
        vm.replace_state(cpu.clone())?;
        jit.replace_state(cpu.clone())?;
        assert_eq!(vm.run(150)?, jit.run(150)?);
        assert_eq!(vm.state(), jit.state());
        assert_eq!(
            (jit.state().x[8], jit.state().sp_el1),
            (16, RAM_BASE + 0x1_0000)
        );
        // 16-frame descent fuses into 2 superblocks (9 + 7 frames) + 1 cold stack miss + 15 returns + halt = 19.
        assert!(
            jit.stats().compiled_blocks <= 19,
            "expected fused non-leaf BL superblocks, got {}",
            jit.stats().compiled_blocks
        );

        // Mid-chain Data Abort in frame 5 (after 5 inlined non-leaf BL hops!).
        let fault_word = 5 * 5 + 1;
        words[fault_word] = 0xf940_0043; // LDR X3, [X2] (X2 = 1<<52 -> Data Abort)
        m.memory().write_gpa(
            Gpa(RAM_BASE),
            &words
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>(),
        )?;
        m.memory()
            .write_gpa(Gpa(RAM_BASE + 0x200), &0xd400_0022u32.to_le_bytes())?;
        cpu.sys.vbar_el1 = RAM_BASE;
        cpu.x[2] = 1 << 52;
        vm.replace_state(cpu.clone())?;
        jit.replace_state(cpu)?;
        let st0 = jit.stats();
        let (v_out, j_out) = (vm.run(128)?, jit.run(128)?);
        assert_eq!((v_out, vm.state()), (j_out, jit.state()));
        let st1 = jit.stats();
        // Cold stack miss at +0, one fused 5-BL superblock at +4 (15 native insns, 0 chains),
        // then HVC at VBAR+0x200 after the mid-superblock Data Abort in frame 5.
        assert_eq!(
            (
                st1.compiled_blocks - st0.compiled_blocks,
                st1.chained_transitions - st0.chained_transitions,
                st1.native_retired - st0.native_retired,
            ),
            (3, 0, 15)
        );
        assert_eq!(jit.state().sys.elr_el1, RAM_BASE + 4 * fault_word as u64);
        assert_eq!(jit.state().x[30], RAM_BASE + 4 * (4 * 5 + 3));
        assert_eq!(jit.state().sp_el1, RAM_BASE + 0x1_0000 - 6 * 16);
        assert_eq!(jit.state().sys.esr_el1 >> 26, 0x25);
        Ok(())
    }
}
