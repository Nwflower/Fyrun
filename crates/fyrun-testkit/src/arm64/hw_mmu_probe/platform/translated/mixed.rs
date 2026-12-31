//! Live WHP differential with a real allocator and page tables in guest RAM.
use super::*;
use fyrun_arm64::{CpuState, Interpreter, StepOutcome, TranslationMode, default_macos_config};
use fyrun_jit::hardware::{FLAGS_OFFSET, lower_mixed, register_offset};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{GuestMemory, MemoryLayout};

const CONTEXT: usize = 0xc000;
const TEXT: usize = 0x38000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reject {
    UnknownSite,
    Unaligned,
    CrossPage,
    Device,
    BadTable,
}

struct Case {
    size: usize,
    bits: u32,
    root: usize,
    va: usize,
    a: usize,
    b: usize,
    words: Vec<u32>,
    split: usize,
    readonly: bool,
}

impl Case {
    fn new(size: usize, depth: usize, readonly: bool, sub: usize) -> Self {
        let bits = match (depth, size) {
            (2, 4096) => 30,
            (2, _) => 36,
            (3, _) => 39,
            _ => 48,
        };
        let root = 0x40000 + (depth - 2) * 0x10000;
        let va = WINDOW + 0x200000 * (depth - 2) + size * 5;
        let a = 0x100000 + depth * 0x10000;
        let b = 0x300000 - depth * 0x10000;
        // ADDS X8,X8,#1 wraps to zero. A retried load must not repeat it.
        let mut words = vec![0xb1000508];
        let load = |rd: usize, offset: usize| {
            0xf9400000 | ((offset as u32 / 8) << 10) | (9 << 5) | rd as u32
        };
        for i in 0..size / 4096 {
            words.push(load(12 + i, i * 4096 + 8));
        }
        // ADD X10,X10,#1; STR X10,[X9,#16]
        words.extend([0x9100054a, 0xf900092a]);
        let split = words.len();
        // SUBS X20,X20,#1 overflows, prior flags are replaced.
        words.push(0xf1000694);
        for i in 0..size / 4096 {
            words.push(load(16 + i, i * 4096 + 8));
        }
        // STR X10,[X9,#sub+24]; ADD X21,X21,#1; LDR X22,[X9,#sub+24]
        // The first subpage uses STR X10,[X9,#24]! to check that
        // permission faults suppress base writeback as well as the store.
        let store = if sub == 0 {
            0xf8018d2a
        } else {
            0xf9000000 | (((sub + 24) as u32 / 8) << 10) | (9 << 5) | 10
        };
        words.extend([
            store,
            0x910006b5,
            load(22, if sub == 0 { 0 } else { sub + 24 }),
        ]);
        Self {
            size,
            bits,
            root,
            va,
            a,
            b,
            words,
            split,
            readonly,
        }
    }

    fn run(
        &self,
        image: &[u8],
        ram: &Ram,
        cpu: &mut VcpuHandle,
        reject: Option<Reject>,
    ) -> Result<Option<RefillProof>, VmmError> {
        let Self {
            size,
            bits,
            root,
            va,
            a,
            b,
            split,
            readonly,
            ..
        } = *self;
        let pc = (va + 2 * size) as u64;
        let block = lower_mixed(
            pc,
            &self.words,
            split,
            CONTEXT as u32,
            WINDOW as i32..(2 * WINDOW) as i32,
        )?;
        let mut sites: Vec<_> = block
            .sites
            .iter()
            .map(|s| {
                [
                    s.site.offset as u64,
                    s.site.pc,
                    u64::from(s.site.write),
                    s.abort as u64,
                ]
            })
            .collect();
        if reject == Some(Reject::UnknownSite) {
            // A valid sorted table with no entry for the first faulting MOV.
            sites.remove(0);
        }
        let boot = [
            abi::MAGIC,
            abi::VERSION,
            RAM as u64,
            image.len() as u64,
            block.code.len() as u64,
            size as u64,
            a as u64,
            b as u64,
            u64::from(readonly),
            (USER + block.resume) as u64,
            root as u64,
            bits as u64,
            va as u64,
            sites.len() as u64,
        ];
        install_image(ram, image, boot, &sites)?;
        ram.write(USER, &block.code)?;
        let mem = GuestMemoryManager::new_ram(MemoryLayout::linux_default(), RAM as u64)?;
        let put = |p: usize, v: u64| {
            ram.write(p, &v.to_le_bytes())?;
            mem.write_gpa(Gpa(p as u64), &v.to_le_bytes())
        };
        let shift = size.trailing_zeros();
        let levels = (bits - shift).div_ceil(shift - 3);
        let mut table = root;
        for i in (1..levels).rev() {
            let idx = (va >> (shift + i * (shift - 3))) % (size / 8);
            let next = table + 0x4000;
            put(table + idx * 8, next as u64 | 3)?;
            table = next;
        }
        let leaf = table + ((va >> shift) % (size / 8)) * 8;
        put(leaf, (a | USER_RW) as u64)?;
        put(leaf + 16, (TEXT | USER_RW | RO) as u64)?;
        for (i, word) in self.words.iter().enumerate() {
            mem.write_gpa(Gpa((TEXT + i * 4) as u64), &word.to_le_bytes())?;
        }
        for offset in (0..size).step_by(4096) {
            put(a + offset + 8, FIRST_VALUE + offset as u64)?;
            put(b + offset + 8, SECOND_VALUE + offset as u64)?;
        }
        let mut state = CpuState {
            pc,
            ..Default::default()
        };
        state.pstate.el = 0;
        state.pstate.spsel = false;
        state.sys.sctlr_el1 = 1;
        state.sys.ttbr0_el1 = root as u64;
        state.sys.tcr_el1 = u64::from(64 - bits) | if size == 16384 { 2 << 14 } else { 0 };
        state.sys.mair_el1 = 0xff;
        state.x = std::array::from_fn(|i| 0x100 + i as u64);
        state.x[8] = u64::MAX;
        state.x[9] = va as u64;
        state.x[20] = 1 << 63;
        match reject {
            Some(Reject::Unaligned) => state.x[9] += 1,
            Some(Reject::CrossPage) => state.x[9] += (size - 12) as u64,
            Some(Reject::Device) => put(leaf, (a | USER_RW | 4) as u64)?,
            Some(Reject::BadTable) => put(root, (abi::IMAGE | 3) as u64)?,
            _ => (),
        }
        for (i, v) in state.x.iter().enumerate() {
            ram.write(CONTEXT + register_offset(i as u8), &v.to_le_bytes())?;
        }
        let mut regs = long_mode(cpu.vcpu.get_x86_sregs()?);
        regs.efer |= 1 << 11;
        cpu.vcpu.set_x86_sregs(&regs)?;
        cpu.vcpu.set_x86_regs(&X86CoreRegs {
            rip: (abi::IMAGE + abi::ENTRY) as u64,
            rsp: 0xc000,
            rflags: 2,
            rdi: va as u64,
            ..Default::default()
        })?;
        let exits = Exits {
            seen: AtomicU64::new(0),
            expected_io: 0,
        };
        let result = timed_run(cpu, &exits);
        let count = ram.read(PF_COUNT)?;
        let host = exits.seen.load(Ordering::Relaxed);
        if let Some(reason) = reject {
            let expected_faults = u64::from(matches!(reason, Reject::Device | Reject::BadTable));
            if !matches!(&result, Err(VmmError::Device(msg)) if msg.contains("unexpected exit"))
                || host != 1
                || ram.read(abi::STATUS)? != abi::FAILED
                || count != expected_faults
                || ram.read(abi::SLOW)? != u64::from(reason != Reject::UnknownSite)
                || ram.read(PF_COUNT + 8)? != 0
                || ram.read(a + 16)? != 0
                || ram.read(LEAVES + (va - WINDOW) / 512)? != 0
            {
                return Err(VmmError::Device(format!(
                    "unexpected {reason:?} outcome, faults={count}, exits={host}, run={result:?}"
                )));
            }
            return Ok(None);
        }
        if ram.read(abi::STATUS)? != abi::COMPLETE
            || host != 1
            || count != 2 + u64::from(readonly)
            || ram.read(DENIED)? != u64::from(readonly)
            || ram.read(abi::SLOW)? != 0
            || ram.read(PF_COUNT + 8)? != 1
        {
            return Err(VmmError::Device(format!(
                "mixed WHP count={count}, host={host}, pc={:#x}, far={:#x}, run={result:?}",
                ram.read(LAST_PC)?,
                ram.read(FAR)?
            )));
        }
        result?;
        // Without a terminal abort the last #PF must be the first LDR after
        // the remap and SUBS, even when several subpages are touched.
        if !readonly
            && (ram.read(LAST_PC)? != pc + 4 * (split as u64 + 1)
                || ram.read(FAR)? != va as u64 + 8
                || ram.read(ESR)? != 0)
        {
            return Err(VmmError::Device("incorrect mixed refill site".into()));
        }
        let mut vm = Interpreter::new(default_macos_config(), TranslationMode::Uncached, &mem, 0)?;
        vm.replace_state(state)?;
        let mut abort = false;
        for i in 0..self.words.len() {
            if i == split {
                let d = (b | USER_RW | if readonly { RO } else { 0 }) as u64;
                mem.write_gpa(Gpa(leaf as u64), &d.to_le_bytes())?;
                if ram.read(leaf)? != d {
                    return Err(VmmError::Device("wrong remap descriptor".into()));
                }
            }
            match vm.step()? {
                StepOutcome::Retired => (),
                StepOutcome::Exception if readonly && i == self.words.len() - 3 => {
                    let sys = &vm.state().sys;
                    if (sys.elr_el1, sys.esr_el1, sys.far_el1)
                        != (ram.read(LAST_PC)?, ram.read(ESR)?, ram.read(FAR)?)
                    {
                        return Err(VmmError::Device("mixed abort mismatch".into()));
                    }
                    abort = true;
                    break;
                }
                other => {
                    return Err(VmmError::Device(format!(
                        "reference instruction {i}: {other:?}"
                    )));
                }
            }
        }
        let flags = if abort {
            ((vm.state().sys.spsr_el1 >> 28) & 15) as u8
        } else {
            vm.state().pstate.nzcv
        };
        let packed = ram.read(CONTEXT + FLAGS_OFFSET)?;
        let expected = (0..4).fold(0u64, |v, i| v | (u64::from((flags >> i) & 1) << (8 * i)));
        if abort != readonly || packed & 0xffff_ffff != expected {
            return Err(VmmError::Device(format!(
                "mixed flags {packed:#x} expected {expected:#x}"
            )));
        }
        for (i, v) in vm.state().x.iter().enumerate() {
            let actual = ram.read(CONTEXT + register_offset(i as u8))?;
            if *v != actual {
                return Err(VmmError::Device(format!(
                    "X{i}: {actual:#x} expected {v:#x}"
                )));
            }
        }
        for frame in [a, b] {
            let mut bytes = vec![0; size];
            mem.read_gpa(Gpa(frame as u64), &mut bytes)?;
            for (i, expected) in bytes.as_chunks::<8>().0.iter().enumerate() {
                if ram.read(frame + i * 8)?.to_le_bytes() != *expected {
                    return Err(VmmError::Device(format!(
                        "mixed RAM mismatch at {:#x}",
                        frame + i * 8
                    )));
                }
            }
        }
        for offset in (0..size).step_by(4096) {
            let pte = ram.read(LEAVES + (va - WINDOW + offset) / 512)?;
            if pte & !0x60 != (1 << 63) | (b + offset) as u64 | if readonly { 5 } else { 7 } {
                return Err(VmmError::Device(format!("stale shadow entry {pte:#x}")));
            }
        }
        Ok(Some(RefillProof {
            pf_count: count,
            checksum: vm.state().x[16],
            host_vm_exits: host,
        }))
    }
}

pub fn verify_mixed(
    image: &[u8],
    size: usize,
    depth: usize,
    readonly: bool,
    sub: usize,
) -> Result<RefillProof, VmmError> {
    if !matches!(size, 4096 | 16384)
        || !(2..=4).contains(&depth)
        || sub >= size
        || !sub.is_multiple_of(4096)
    {
        return Err(VmmError::InvalidConfig("invalid mixed probe layout".into()));
    }
    let case = Case::new(size, depth, readonly, sub);
    with_vm(|ram, cpu| case.run(image, ram, cpu, None))?
        .ok_or_else(|| VmmError::Device("missing mixed result".into()))
}

pub fn verify_rejections(image: &[u8], size: usize) -> Result<(), VmmError> {
    if !matches!(size, 4096 | 16384) {
        return Err(VmmError::InvalidConfig(
            "invalid rejection probe granule".into(),
        ));
    }
    let case = Case::new(size, 3, false, 0);
    for reason in [
        Reject::UnknownSite,
        Reject::Unaligned,
        Reject::CrossPage,
        Reject::Device,
        Reject::BadTable,
    ] {
        with_vm(|ram, cpu| case.run(image, ram, cpu, Some(reason)))?;
    }
    Ok(())
}
