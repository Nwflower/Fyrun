//! Opt-in single-vCPU WHP engine. The interpreter owns architectural state,
//! system instructions, IRQ delivery and MMIO. A hardware failure is fatal.
mod partition;
mod watch;
use super::{JitStats, WhpStats};
use crate::{
    CpuState, ExitReason, Interpreter, RunOutcome, StepOutcome,
    platform::machine::Arm64VcpuPlatform,
};
use fyrun_jit::{
    JitPlatform,
    hardware::{FLAGS_OFFSET, lower_runtime, register_offset},
};
use fyrun_types::VmmError;
use partition::{APERTURE, CONTEXT, Partition};

pub(super) struct Executor {
    partition: Partition,
    pub vm: Interpreter<Arm64VcpuPlatform>,
    pub stats: WhpStats,
    pub jit: JitStats,
    words: Vec<u32>,
    time_compilation: bool,
}

fn encode(cpu: &CpuState, buf: &mut [u8; 512]) {
    for i in 0..32 {
        let start = register_offset(i);
        buf[start..start + 8].copy_from_slice(&cpu.reg(i, true).to_le_bytes());
    }
    for i in 0..4 {
        buf[FLAGS_OFFSET + i] = (cpu.pstate.nzcv >> i) & 1;
    }
}

fn decode_context(cpu: &mut CpuState, buf: &[u8; 512]) {
    let mut word = [0; 8];
    for i in 0..32 {
        let start = register_offset(i);
        word.copy_from_slice(&buf[start..start + 8]);
        cpu.put(i, true, u64::from_le_bytes(word));
    }
    cpu.pstate.nzcv = (0..4).fold(0, |v, i| v | ((buf[FLAGS_OFFSET + i] & 1) << i));
}

impl Executor {
    pub fn new(
        vm: Interpreter<Arm64VcpuPlatform>,
        time_compilation: bool,
    ) -> Result<Self, VmmError> {
        let p = vm.platform();
        let pin = p
            .memory
            .acquire_lease(p.ram_lease.gpa(), p.ram_lease.len())?;
        Ok(Self {
            partition: Partition::new(pin)?,
            vm,
            stats: WhpStats::default(),
            jit: JitStats::default(),
            words: Vec::with_capacity(16),
            time_compilation,
        })
    }

    fn dispatch(&mut self, limit: u64) -> Result<u64, VmmError> {
        let pc = self.vm.state().pc;
        if pc & 3 != 0 {
            self.stats.slow_fetch += 1;
            return Ok(0);
        }
        let Some(pa) = self.vm.translate_fetch(pc)? else {
            self.stats.slow_fetch += 1;
            return Ok(0);
        };
        let n = limit.min(16).min((4096 - (pc & 4095)) / 4) as usize;
        // Only the reference step records watchpoints. End the span before
        // the first watched instruction, including a watch at the entry PC.
        let n = self
            .vm
            .trace_sink()
            .filter(|t| t.has_watch_pcs())
            .and_then(|t| (0..n).find(|&i| t.is_watched_pc(pc + 4 * i as u64)))
            .unwrap_or(n);
        if n == 0 {
            self.stats.slow_fetch += 1;
            return Ok(0);
        }
        self.words.clear();
        if let Some(ram) = self.vm.platform().ram() {
            ram.fetch_words(None, pa, n, &mut self.words)?;
        }
        if self.words.is_empty() {
            self.stats.slow_fetch += 1;
            return Ok(0);
        }
        let start = self.time_compilation.then(std::time::Instant::now);
        let block = lower_runtime(self.vm.state(), &self.words, CONTEXT, APERTURE);
        if let Some(start) = start {
            self.jit.compile_ns += start.elapsed().as_nanos() as u64;
        }
        let Some(block) = block else {
            self.stats.slow_instruction += 1;
            return Ok(0);
        };
        self.jit.compiled_blocks += 1;
        self.jit.emitted_code_bytes += block.code.len() as u64;
        let mut data = None;
        let mut write = false;
        if let Some(access) = &block.access {
            write = access.site.write;
            let Some(addr) = self.vm.native_data_pa(access.va, write)? else {
                self.stats.slow_memory += 1;
                return Ok(0);
            };
            let ram = &self.vm.platform().ram_lease;
            if addr.wrapping_sub(ram.gpa().0) >= ram.len() as u64 {
                self.stats.slow_memory += 1;
                return Ok(0);
            }
            data = Some(addr);
        }
        let entry = self.vm.native_entry();
        let mut execute = || self.partition.execute(&block, data, entry.cpu);
        if let Some(addr) = data
            && write
        {
            entry.platform.monitor.with_store(addr, 8, execute)??;
            self.stats.stores += 1;
        } else {
            execute()?;
            self.stats.loads += u64::from(data.is_some());
        }
        self.stats.refills += u64::from(data.is_some());
        let retired = block.count as u64;
        entry.cpu.pc = pc.wrapping_add(retired * 4);
        entry.stats.retired = entry.stats.retired.wrapping_add(retired);
        self.jit.native_entries += 1;
        self.jit.native_retired += retired;
        Ok(retired)
    }

    pub fn run(&mut self, budget: u64) -> Result<RunOutcome, VmmError> {
        let before = self.vm.stats().retired;
        let mut steps = 0;
        let mut reason = ExitReason::Budget;
        while steps < budget {
            self.vm.sync_remote_tlbi();
            if self.vm.take_irq()? {
                self.stats.interrupts += 1;
                steps += 1;
                continue;
            }
            let count = self.dispatch(budget - steps)?;
            if count != 0 {
                steps += count;
            } else {
                steps += 1;
                self.jit.slow_steps += 1;
                if let StepOutcome::Exit(exit) = self.vm.step()? {
                    reason = exit;
                    break;
                }
            }
        }
        Ok(RunOutcome {
            reason,
            steps,
            retired: self.vm.stats().retired.wrapping_sub(before),
        })
    }
}
