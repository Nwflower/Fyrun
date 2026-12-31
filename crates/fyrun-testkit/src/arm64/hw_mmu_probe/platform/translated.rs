//! One EL0-style data leaf, two backing frames. Ring 3 runs only translated
//! scalar memory operations and the fixture's two control interrupts.
//! Ring 0 checks every fault before changing the shadow table. The fixture uses
//! a 39-bit TTBR0 regime, three levels, Normal memory and no block mappings.
use super::*;
#[path = "../../../../monitor/abi.rs"]
mod abi;
mod mixed;
use fyrun_jit::emit_x64::{Alu, Cc, Encoder, Reg::*, Rel32, Shift};
use fyrun_jit::hardware::{FaultSite, lower_memory};
pub use mixed::{verify_mixed, verify_rejections};

const USER: usize = CODE + 4096;
const HANDLER: usize = CODE + 0x500;
const REMAP: usize = CODE + 0xc00;
const ROOT: usize = 0x20000;
const _: () = assert!(
    abi::SHADOW == LEAVES
        && abi::RESULT == PF_COUNT
        && abi::USER == USER
        && abi::RAM == RAM
        && abi::WINDOW == WINDOW
);
const MIDDLE: usize = 0x24000;
const FINAL: usize = 0x28000;
const LAST_PC: usize = PF_COUNT + 16;
const DENIED: usize = PF_COUNT + 24;
const SECOND: usize = DATA + 0x4000;
const USER_RW: usize = 0x443; // page, AP=01, AF; fixture MAIR[0] is Normal
const RO: usize = 0x80;
const ARM_PC: u64 = WINDOW as u64 + 0x8000;
const WORDS: [u32; 6] = [
    0xf9400420, 0xf9000822, 0xf9400823, 0xf9400424, 0xf9000c20, 0xf9400c25,
];
const FAR: usize = PF_COUNT + 32;
const ESR: usize = PF_COUNT + 40;
const FIRST_VALUE: u64 = 0x1234_5678_90ab_cdef;
const SECOND_VALUE: u64 = 0x2345_6789_abcd_0123;
const SOURCE: u64 = 0x8877_6655_4433_2211;

struct Monitor {
    code: Encoder,
    reject: Vec<Rel32>,
}

impl Monitor {
    fn new() -> Self {
        let mut code = Encoder::default();
        code.imm(Bp, PF_COUNT as u64);
        Self {
            code,
            reject: Vec::new(),
        }
    }

    fn require(&mut self, reg: fyrun_jit::emit_x64::Reg, value: usize) {
        self.code.immediate(Alu::Cmp, reg, value as i32);
        self.reject.push(self.code.jump(Some(Cc::NotEqual)));
    }

    fn finish(mut self, ram: &Ram, addr: usize, limit: usize) -> Result<(), VmmError> {
        let bad = self.code.label();
        self.code.bytes.extend([0xe6, 0xef, 0x0f, 0x0b]); // unexpected exit, UD2
        for fix in self.reject {
            self.code.patch(fix, bad)?;
        }
        if self.code.bytes.len() > limit - addr {
            return Err(VmmError::Device("monitor handler overlap".into()));
        }
        ram.write(addr, &self.code.bytes)
    }

    fn invalidate(&mut self, offset: usize) {
        self.code.imm(Ax, (WINDOW + offset) as u64);
        self.code.bytes.extend([0x0f, 0x01, 0x38]); // invlpg [rax]
    }

    fn fault(&mut self, index: usize, base: usize, site: &FaultSite, va: usize, present: bool) {
        let error = 4 | (usize::from(site.write) << 1) | usize::from(present);
        self.code.load(Ax, Bp, 0, 8, false);
        self.require(Ax, index);
        self.code.load(Ax, Sp, 0, 8, false);
        self.require(Ax, error);
        self.code.load(Ax, Sp, 8, 8, false);
        self.require(Ax, base + site.offset);
        self.code.load(Ax, Sp, 16, 2, false);
        self.require(Ax, 0x23);
        self.code.bytes.extend([0x0f, 0x20, 0xd0]); // mov rax,cr2
        self.require(Ax, va + site.displacement as usize);
        self.code.store(Bp, (FAR - PF_COUNT) as i32, Ax, 8);
        self.code.imm(Ax, site.pc);
        self.code.store(Bp, (LAST_PC - PF_COUNT) as i32, Ax, 8);
        self.code.memory_imm(Alu::Add, Bp, 0, 1);
    }

    fn refill(&mut self, size: usize, frame: usize) {
        // Walk the same guest RAM as the remap handler. CR2 selects each
        // descriptor. Validate every table address before dereferencing it.
        let shift = size.trailing_zeros() as u8;
        self.code.imm(Dx, ROOT as u64);
        for (level, table) in [(2, Some(MIDDLE)), (1, Some(FINAL)), (0, None)] {
            self.code.bytes.extend([0x0f, 0x20, 0xd0]); // mov rax,cr2
            self.code
                .shift(Shift::Shr, Ax, shift + level * (shift - 3), true);
            self.code.immediate(Alu::And, Ax, (size / 8 - 1) as i32);
            self.code.shift(Shift::Shl, Ax, 3, true);
            self.code.alu(Alu::Add, Ax, Dx, true);
            self.code.load(Dx, Ax, 0, 8, false);
            if let Some(table) = table {
                self.require(Dx, table | 3);
                self.code.immediate(Alu::And, Dx, -(size as i32));
            }
        }
        // Accept only the designated frame with AF and EL0 access. AP[2]
        // controls the shadow write bit independently of the test expectation.
        self.code.mov(Ax, Dx, true);
        self.code.immediate(Alu::And, Ax, !(RO as i32));
        self.require(Ax, frame | USER_RW);
        self.code.mov(Ax, Dx, true);
        self.code.immediate(Alu::And, Ax, RO as i32);
        self.code.shift(Shift::Shr, Ax, 6, true);
        self.code.immediate(Alu::And, Dx, -(size as i32));
        self.code.immediate(Alu::Or, Dx, 7);
        self.code.alu(Alu::Xor, Dx, Ax, true);
        self.code.imm(Ax, 1 << 63); // NX for guest data
        self.code.alu(Alu::Or, Dx, Ax, true);
        self.code.imm(Cx, LEAVES as u64);
        for offset in (0..size).step_by(4096) {
            self.code.store(Cx, (offset / 512) as i32, Dx, 8);
            self.invalidate(offset);
            self.code.immediate(Alu::Add, Dx, 4096);
        }
        self.code.immediate(Alu::Add, Sp, 8); // discard #PF error, retry saved RIP
        self.code.bytes.extend([0x48, 0xcf]);
    }
}

fn install_image(
    ram: &Ram,
    image: &[u8],
    boot: [u64; abi::WORDS],
    sites: &[[u64; abi::SITE]],
) -> Result<(), VmmError> {
    if !abi::valid_sites(&boot, sites)
        || image.get(..8) != Some(&abi::MAGIC.to_le_bytes())
        || image.get(8..16) != Some(&abi::VERSION.to_le_bytes())
        || image.get(16..abi::ENTRY) != Some(&boot[3].to_le_bytes())
    {
        return Err(VmmError::InvalidConfig(
            "incompatible monitor image or layout".into(),
        ));
    }
    // Remove the old entry and handlers even though this path never calls them.
    ram.write(CODE, &[0; 4096])?;
    ram.write(abi::IMAGE, image)?;
    for (index, value) in boot.iter().enumerate() {
        ram.write(abi::BOOT + index * 8, &value.to_le_bytes())?;
    }
    for (i, word) in sites.iter().flatten().enumerate() {
        ram.write(abi::BOOT + (abi::WORDS + i) * 8, &word.to_le_bytes())?;
    }
    for addr in (abi::IMAGE..abi::IMAGE + abi::LIMIT)
        .step_by(4096)
        .chain([abi::BOOT])
    {
        ram.write(0x5000 + addr / 512, &(addr as u64 | 1).to_le_bytes())?;
    }
    for (vector, offset, flags) in [
        (14, 0x40, 0x8e00u64),
        (0x81, 0x80, 0xee00),
        (0x80, 0xc0, 0xee00),
        (0x82, 0x100, 0xee00),
    ] {
        let addr = (abi::IMAGE + offset) as u64;
        let gate = (addr & 0xffff) | (8 << 16) | (flags << 32) | ((addr >> 16) << 48);
        ram.write(0x8000 + vector * 16, &gate.to_le_bytes())?;
    }

    restrict_identity_alias(ram)
}

fn install(
    ram: &Ram,
    size: usize,
    va: usize,
    readonly: bool,
    image: Option<&[u8]>,
) -> Result<(), VmmError> {
    // LDR X0,[X1,#8]; STR X2,[X1,#16]; LDR X3,[X1,#16]
    let first = lower_memory(ARM_PC, &WORDS[..3])?;
    // LDR X4,[X1,#8]; STR X0,[X1,#24]; LDR X5,[X1,#24]
    let next = lower_memory(ARM_PC + 12, &WORDS[3..])?;
    let resume = USER + first.code.len() + 2;
    ram.write(USER, &first.code)?;
    ram.write(resume - 2, &[0xcd, 0x81])?;
    ram.write(resume, &next.code)?;
    ram.write(resume + next.code.len(), &[0xcd, 0x80, 0x0f, 0x0b])?;
    let shift = size.trailing_zeros();
    let stride = shift - 3;
    let slot = |base, level: u32| base + ((va >> (shift + stride * level)) & (size / 8 - 1)) * 8;
    ram.write(slot(ROOT, 2), &((MIDDLE | 3) as u64).to_le_bytes())?;
    ram.write(slot(MIDDLE, 1), &((FINAL | 3) as u64).to_le_bytes())?;
    let leaf = slot(FINAL, 0);
    ram.write(leaf, &((DATA | USER_RW) as u64).to_le_bytes())?;
    let updated = SECOND | USER_RW | if readonly { RO } else { 0 };

    if let Some(image) = image {
        let block_end = resume + next.code.len() + 4;
        let boot = [
            abi::MAGIC,
            abi::VERSION,
            RAM as u64,
            image.len() as u64,
            (block_end - USER) as u64,
            size as u64,
            DATA as u64,
            SECOND as u64,
            u64::from(readonly),
            resume as u64,
            ROOT as u64,
            39,
            va as u64,
            WORDS.len() as u64,
        ];
        let mut sites = Vec::new();
        for (base, block) in [(USER, &first), (resume, &next)] {
            for site in &block.sites {
                sites.push([
                    (base - USER + site.offset) as u64,
                    site.pc,
                    u64::from(site.write),
                    (block_end - USER - 4) as u64,
                ]);
            }
        }
        return install_image(ram, image, boot, &sites);
    } else {
        let mut pf = Monitor::new();
        pf.code.memory_imm(Alu::Cmp, Bp, 0, 0);
        let after = pf.code.jump(Some(Cc::NotEqual));
        pf.fault(0, USER, &first.sites[0], va, false);
        pf.refill(size, DATA);
        pf.code.patch(after, pf.code.label())?;
        pf.code.memory_imm(Alu::Cmp, Bp, 0, 1);
        let protection = pf.code.jump(Some(Cc::NotEqual));
        pf.fault(1, resume, &next.sites[0], va, false);
        pf.refill(size, SECOND);
        pf.code.patch(protection, pf.code.label())?;
        {
            pf.fault(2, resume, &next.sites[1], va, true);
            // Data Abort from lower EL, 32-bit instruction, write, L3 permission.
            pf.code.imm(Ax, (0x24 << 26) | (1 << 25) | (1 << 6) | 15);
            pf.code.store(Bp, (ESR - PF_COUNT) as i32, Ax, 8);
            pf.code
                .memory_imm(Alu::Add, Bp, (DENIED - PF_COUNT) as i32, 1);
            pf.code.imm(Ax, (CODE + 0x400) as u64);
            pf.code.jmp_reg(Ax); // terminal protection fault, never retry the store
        }
        pf.finish(ram, HANDLER, REMAP)?;

        let mut change = Monitor::new();
        change.code.load(Ax, Sp, 0, 8, false);
        change.require(Ax, resume);
        change.code.imm(Ax, updated as u64);
        change.code.imm(Cx, leaf as u64);
        change.code.store(Cx, 0, Ax, 8);
        change.code.imm(Cx, LEAVES as u64);
        change.code.imm(Dx, 0);
        for offset in (0..size).step_by(4096) {
            change.code.store(Cx, (offset / 512) as i32, Dx, 8);
            change.invalidate(offset);
        }
        change.code.bytes.extend([0x48, 0xcf]);
        change.finish(ram, REMAP, USER)?;
        ram.write(
            0x8000 + 14 * 16,
            &(0x8e00_0008_0000u64 | HANDLER as u64).to_le_bytes(),
        )?;
        ram.write(0x8810, &(0xee00_0008_0000u64 | REMAP as u64).to_le_bytes())?;
    }
    restrict_identity_alias(ram)
}

// Ram::tables grants ring 3 access to the timing probe's original data
// pages. Only the shadow aperture should expose RAM in translated runs.
fn restrict_identity_alias(ram: &Ram) -> Result<(), VmmError> {
    for addr in (DATA..SECOND + 0x4000).step_by(4096) {
        ram.write(0x5000 + addr / 512, &(addr as u64 | 3).to_le_bytes())?;
    }
    Ok(())
}

// The independent ARM interpreter fetches all six words via TTBR0. Compare
// architectural effects, including the uncommitted load after a denied STR.
fn compare_reference(
    ram: &Ram,
    end: &X86CoreRegs,
    size: usize,
    readonly: bool,
) -> Result<(), VmmError> {
    use fyrun_arm64::{CpuState, Interpreter, StepOutcome, TranslationMode, default_macos_config};
    use fyrun_memory::GuestMemoryManager;
    use fyrun_types::{GuestMemory, MemoryLayout};

    let mem = GuestMemoryManager::new_ram(MemoryLayout::linux_default(), RAM as u64)?;
    let put = |addr: usize, value: u64| mem.write_gpa(Gpa(addr as u64), &value.to_le_bytes());
    let offset = size - 4096;
    let shift = size.trailing_zeros();
    let index = |va: usize, bits: u32| ((va >> bits) % (size / 8)) * 8;
    let leaf = FINAL + index(WINDOW, shift);
    put(ROOT, MIDDLE as u64 | 3)?;
    put(MIDDLE + index(WINDOW, shift * 2 - 3), FINAL as u64 | 3)?;
    put(leaf, (DATA | USER_RW) as u64)?;
    put(
        FINAL + index(ARM_PC as usize, shift),
        (0x30000 | USER_RW | RO) as u64,
    )?;
    for (i, word) in WORDS.iter().enumerate() {
        mem.write_gpa(Gpa(0x30000 + i as u64 * 4), &word.to_le_bytes())?;
    }
    put(DATA + offset + 8, FIRST_VALUE)?;
    put(SECOND + offset + 8, SECOND_VALUE)?;
    let mut state = CpuState {
        pc: ARM_PC,
        ..Default::default()
    };
    state.pstate.el = 0;
    state.pstate.spsel = false;
    state.sys.sctlr_el1 = 1;
    state.sys.ttbr0_el1 = ROOT as u64;
    state.sys.tcr_el1 = 25 | if size == 16384 { 2 << 14 } else { 0 };
    state.sys.mair_el1 = 0xff;
    state.x[1] = (WINDOW + offset) as u64;
    state.x[2] = SOURCE;
    state.x[5] = u64::MAX;
    let mut vm = Interpreter::new(default_macos_config(), TranslationMode::Uncached, &mem, 0)?;
    vm.replace_state(state)?;
    for i in 0..WORDS.len() {
        if i == 3 {
            put(
                leaf,
                (SECOND | USER_RW | if readonly { RO } else { 0 }) as u64,
            )?;
        }
        let step = vm.step()?;
        if readonly && i == 4 {
            let sys = &vm.state().sys;
            if step != StepOutcome::Exception
                || sys.far_el1 != ram.read(FAR)?
                || sys.esr_el1 != ram.read(ESR)?
                || sys.elr_el1 != ram.read(LAST_PC)?
            {
                return Err(VmmError::Device(format!(
                    "reference abort mismatch: {step:?} FAR={:#x} ESR={:#x} ELR={:#x}",
                    sys.far_el1, sys.esr_el1, sys.elr_el1
                )));
            }
            break;
        }
        if step != StepOutcome::Retired {
            return Err(VmmError::Device(format!("reference step {i}: {step:?}")));
        }
    }
    if vm.state().x[..6] != [end.r11, end.rdi, end.rsi, end.r12, end.r13, end.r14] {
        return Err(VmmError::Device("reference register mismatch".into()));
    }
    for base in [DATA, SECOND] {
        let mut bytes = vec![0; size];
        mem.read_gpa(Gpa(base as u64), &mut bytes)?;
        for (i, chunk) in bytes.as_chunks::<8>().0.iter().enumerate() {
            if ram.read(base + i * 8)?.to_le_bytes() != *chunk {
                return Err(VmmError::Device(format!(
                    "reference RAM mismatch at {:#x}",
                    base + i * 8
                )));
            }
        }
    }
    Ok(())
}

/// A successful result requires two different hardware refills for the same
/// linear address. Protection faults are terminal and separately accounted.
pub fn verify_translated_memory(size: usize, readonly: bool) -> Result<RefillProof, VmmError> {
    run_translated(size, readonly, None)
}

/// Run a locally built monitor image in the WHP partition. No software fallback.
pub fn verify_monitor_image(
    size: usize,
    readonly: bool,
    image: &[u8],
) -> Result<RefillProof, VmmError> {
    run_translated(size, readonly, Some(image))
}

fn run_translated(
    size: usize,
    readonly: bool,
    image: Option<&[u8]>,
) -> Result<RefillProof, VmmError> {
    if !matches!(size, 4096 | 16384) {
        return Err(VmmError::InvalidConfig("unsupported ARM granule".into()));
    }
    with_vm(|ram, cpu| {
        let offset = size - 4096;
        let va = WINDOW + offset;
        install(ram, size, va, readonly, image)?;
        ram.write(DATA + offset + 8, &FIRST_VALUE.to_le_bytes())?;
        ram.write(SECOND + offset + 8, &SECOND_VALUE.to_le_bytes())?;
        let mut regs = long_mode(cpu.vcpu.get_x86_sregs()?);
        regs.efer |= 1 << 11; // NXE
        cpu.vcpu.set_x86_sregs(&regs)?;
        cpu.vcpu.set_x86_regs(&X86CoreRegs {
            rip: if image.is_some() {
                (abi::IMAGE + abi::ENTRY) as u64
            } else {
                CODE as u64
            },
            rsp: 0xc000,
            rflags: 2,
            rdi: va as u64,
            rsi: SOURCE,
            r14: u64::MAX,
            ..Default::default()
        })?;
        let exits = Exits {
            seen: AtomicU64::new(0),
            expected_io: 0,
        };
        let result = timed_run(cpu, &exits);
        if image.is_some() {
            let status = ram.read(abi::STATUS)?;
            if status != abi::COMPLETE {
                let reason = match status {
                    abi::FAILED => "rejected state",
                    abi::READY => "interrupted",
                    _ => "invalid completion",
                };
                return Err(VmmError::Device(format!(
                    "monitor {reason}, status={status}, faults={}, run={result:?}",
                    ram.read(PF_COUNT)?
                )));
            }
        }
        result?;
        let end = cpu.vcpu.get_x86_regs()?;
        let pf_count = ram.read(PF_COUNT)?;
        let host_vm_exits = exits.seen.load(Ordering::Relaxed);
        if host_vm_exits != 1
            || pf_count != 2 + u64::from(readonly)
            || ram.read(DENIED)? != u64::from(readonly)
            || ram.read(LAST_PC)? != ARM_PC + if readonly { 16 } else { 12 }
            || end.r11 != FIRST_VALUE
            || end.r12 != SOURCE
            || end.r13 != SECOND_VALUE
            || end.r14 != if readonly { u64::MAX } else { FIRST_VALUE }
            || ram.read(DATA + offset + 16)? != SOURCE
            || ram.read(SECOND + offset + 24)? != if readonly { 0 } else { FIRST_VALUE }
        {
            return Err(VmmError::Device(format!(
                "bad translated execution: {end:?}, faults={pf_count}, exits={host_vm_exits}"
            )));
        }
        for sub in (0..size).step_by(4096) {
            let pte = ram.read(LEAVES + sub / 512)?;
            let expected = (1 << 63) | (SECOND + sub) as u64 | if readonly { 5 } else { 7 };
            if pte & !0x60 != expected {
                return Err(VmmError::Device(format!("bad shadow PTE {pte:#x}")));
            }
        }
        compare_reference(ram, &end, size, readonly)?;
        Ok(RefillProof {
            pf_count,
            checksum: end.r11 ^ end.r12 ^ end.r13 ^ end.r14,
            host_vm_exits,
        })
    })
}
