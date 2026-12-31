//! Fixed little-endian CPU records, independent of Rust ABI and padding.
use crate::{
    Result, lock,
    vcpu_loop::Cpu,
    vmstate::{bytes, state},
};
use fyrun_hypervisor::HypervisorVcpu;
use fyrun_types::{MsrEntry, VmmError, X86PendingEvent as Pending, X86VcpuRunState as State};
use std::io::{Read, Write};
use std::sync::atomic::Ordering;

const REQUIRED: &[u32] = &[
    0x10, 0x174, 0x175, 0x176, 0x277, 0xc0000081, 0xc0000082, 0xc0000083, 0xc0000084, 0xc0000102,
    0xc0000103, 0x250, 0x258, 0x259, 0x268, 0x269, 0x26a, 0x26b, 0x26c, 0x26d, 0x26e, 0x26f,
];
const TSC_DEADLINE: u32 = 0x6e0;
const MAX_BLOB: usize = 1 << 20;

fn read_one(cpu: &dyn HypervisorVcpu, index: u32) -> Result<u64> {
    match cpu.get_msrs(&[index])?.as_slice() {
        [m] if m.index == index => Ok(m.value),
        _ => Err(state(format!("MSR probe mismatch for {index:#x}"))),
    }
}

// contracts-v1.2 WHP reports a refused register as a named HypervisorOp.
// Match the exact index and measured refusal codes only. A failed partition
// or an unrelated read failure must abort the snapshot.
fn refused(error: &VmmError, index: u32) -> bool {
    match error {
        VmmError::Unsupported(_) => true,
        VmmError::HypervisorOp {
            op: "get MSR",
            detail,
        } => ["0x80370309", "0xc0350005"]
            .iter()
            .any(|hr| detail == &format!("MSR {index:#x}: HRESULT={hr}")),
        _ => false,
    }
}

fn indices(cpu: &dyn HypervisorVcpu) -> Result<Vec<u32>> {
    let count = (read_one(cpu, 0xfe)? & 0xff) as u32;
    if count > 16 {
        return Err(state("MTRRCAP exceeds the supported 16 variable ranges"));
    }
    let mut indices = REQUIRED.to_vec();
    indices.extend(0x200..0x200 + count * 2);
    indices.push(0x2ff);
    // Restore the deadline last, after the LAPIC and time base.
    for index in [0x3b, 0xda0, 0x48, TSC_DEADLINE] {
        match read_one(cpu, index) {
            Ok(_) => indices.push(index),
            Err(e) if refused(&e, index) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(indices)
}

fn put(w: &mut dyn Write, v: u64) -> Result<()> {
    w.write_all(&v.to_le_bytes()).map_err(state)
}
fn get(r: &mut dyn Read) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes(r)?))
}
fn blob(r: &mut dyn Read) -> Result<Vec<u8>> {
    let n = get(r)?;
    if n > MAX_BLOB as u64 {
        return Err(state("oversized CPU blob"));
    }
    let mut v = vec![0; n as usize];
    r.read_exact(&mut v).map_err(state)?;
    Ok(v)
}

pub fn save(slot: &Cpu, w: &mut dyn Write) -> Result<()> {
    let cpu = lock(&slot.vcpu)?;
    let g = cpu.get_x86_regs()?;
    let s = cpu.get_x86_sregs()?;
    for v in [
        g.rax,
        g.rbx,
        g.rcx,
        g.rdx,
        g.rsi,
        g.rdi,
        g.rbp,
        g.rsp,
        g.r8,
        g.r9,
        g.r10,
        g.r11,
        g.r12,
        g.r13,
        g.r14,
        g.r15,
        g.rip,
        g.rflags,
        s.cr0,
        s.cr2,
        s.cr3,
        s.cr4,
        s.cr8,
        s.efer,
        s.xcr0,
        s.apic_base,
    ] {
        put(w, v)?
    }
    for v in [s.cs, s.ds, s.es, s.fs, s.gs, s.ss, s.ldtr, s.tr] {
        put(w, v.base)?;
        put(
            w,
            u64::from(v.limit) | (u64::from(v.selector) << 32) | (u64::from(v.attributes) << 48),
        )?;
    }
    for t in [s.gdtr, s.idtr] {
        put(w, t.base)?;
        put(w, t.limit.into())?
    }
    put(
        w,
        match cpu.get_run_state()? {
            State::Runnable => 0,
            State::Halted => 1,
            State::WaitForSipi => 2,
            State::WaitForInit => 3,
        },
    )?;
    match cpu.get_pending_event()? {
        Pending::None => put(w, 0)?,
        Pending::Nmi => put(w, 1)?,
        Pending::Interrupt { vector } => {
            put(w, 2)?;
            put(w, vector.into())?
        }
        Pending::Exception {
            vector,
            error_code,
            payload,
        } => {
            put(w, 3)?;
            put(w, vector.into())?;
            put(w, error_code.map_or(1 << 32, u64::from))?;
            put(w, payload)?;
        }
    }
    let indices = indices(cpu.as_ref())?;
    let entries = cpu.get_msrs(&indices)?;
    if entries.iter().map(|e| e.index).ne(indices) {
        return Err(state("MSR set mismatch"));
    }
    put(w, slot.misc_enable.load(Ordering::Relaxed))?;
    if let Some(apple) = &slot.apple {
        for shadow in &apple.shadows {
            put(w, shadow.load(Ordering::Relaxed))?;
        }
    }
    put(w, entries.len() as u64)?;
    for m in entries {
        put(w, m.index.into())?;
        put(w, m.value)?
    }
    for data in [cpu.get_xsave()?, cpu.get_lapic_state()?] {
        if data.len() > MAX_BLOB {
            return Err(state("oversized CPU blob"));
        }
        put(w, data.len() as u64)?;
        w.write_all(&data).map_err(state)?;
    }
    Ok(())
}
pub fn load(slot: &Cpu, r: &mut dyn Read, apply: bool) -> Result<()> {
    let mut cpu = lock(&slot.vcpu)?;
    // Every field is serialized. Neither preflight nor rollback should
    // depend on reading a partially restored set of live registers.
    let mut g = fyrun_types::X86CoreRegs::default();
    let mut s = fyrun_types::X86SpecialRegs::default();
    for v in [
        &mut g.rax,
        &mut g.rbx,
        &mut g.rcx,
        &mut g.rdx,
        &mut g.rsi,
        &mut g.rdi,
        &mut g.rbp,
        &mut g.rsp,
        &mut g.r8,
        &mut g.r9,
        &mut g.r10,
        &mut g.r11,
        &mut g.r12,
        &mut g.r13,
        &mut g.r14,
        &mut g.r15,
        &mut g.rip,
        &mut g.rflags,
        &mut s.cr0,
        &mut s.cr2,
        &mut s.cr3,
        &mut s.cr4,
        &mut s.cr8,
        &mut s.efer,
        &mut s.xcr0,
        &mut s.apic_base,
    ] {
        *v = get(r)?
    }
    for v in [
        &mut s.cs,
        &mut s.ds,
        &mut s.es,
        &mut s.fs,
        &mut s.gs,
        &mut s.ss,
        &mut s.ldtr,
        &mut s.tr,
    ] {
        v.base = get(r)?;
        let n = get(r)?;
        v.limit = n as u32;
        v.selector = (n >> 32) as u16;
        v.attributes = (n >> 48) as u16;
    }
    for t in [&mut s.gdtr, &mut s.idtr] {
        t.base = get(r)?;
        t.limit = get(r)?.try_into().map_err(state)?
    }
    let run = match get(r)? {
        0 => State::Runnable,
        1 => State::Halted,
        2 => State::WaitForSipi,
        3 => State::WaitForInit,
        _ => return Err(state("invalid CPU state")),
    };
    let ev = match get(r)? {
        0 => Pending::None,
        1 => Pending::Nmi,
        2 => Pending::Interrupt {
            vector: get(r)?.try_into().map_err(state)?,
        },
        3 => {
            let vector = get(r)?.try_into().map_err(state)?;
            let code = get(r)?;
            let error_code = if code == 1 << 32 {
                None
            } else {
                Some(code.try_into().map_err(state)?)
            };
            Pending::Exception {
                vector,
                error_code,
                payload: get(r)?,
            }
        }
        _ => return Err(state("invalid pending event")),
    };
    let misc_enable = get(r)?;
    let apple = if let Some(apple) = &slot.apple {
        Some((apple, [get(r)?, get(r)?, get(r)?]))
    } else {
        None
    };
    let indices = indices(cpu.as_ref())?;
    if get(r)? != indices.len() as u64 {
        return Err(state("incompatible MSR count"));
    }
    let mut msrs = Vec::with_capacity(indices.len());
    for index in indices {
        if get(r)? != u64::from(index) {
            return Err(state("incompatible MSR index"));
        }
        msrs.push(MsrEntry {
            index,
            value: get(r)?,
        })
    }
    let xsave = blob(r)?;
    let lapic = blob(r)?;
    if !apply {
        return Ok(());
    }
    cpu.set_pending_event(Pending::None)?;
    cpu.set_x86_sregs(&s)?;
    cpu.set_x86_regs(&g)?;
    let split = msrs
        .iter()
        .position(|m| m.index == TSC_DEADLINE)
        .unwrap_or(msrs.len());
    cpu.set_msrs(&msrs[..split])?;
    cpu.set_xsave(&xsave)?;
    cpu.set_lapic_state(&lapic)?;
    if split < msrs.len() {
        cpu.set_msrs(&msrs[split..])?
    }
    slot.misc_enable.store(misc_enable, Ordering::Relaxed);
    if let Some((apple, values)) = apple {
        for (shadow, value) in apple.shadows.iter().zip(values) {
            shadow.store(value, Ordering::Relaxed);
        }
    }
    // P015 applies to APs too. Activity must follow LAPIC and its deadline
    // on both commit and undo. A pending interrupt can legitimately wake HLT.
    cpu.set_run_state(run)?;
    cpu.set_pending_event(ev)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_register_refusals_allow_omission() {
        let error = |hr: &str| VmmError::HypervisorOp {
            op: "get MSR",
            detail: format!("MSR 0x48: HRESULT={hr}"),
        };
        for hr in ["0xc0350005", "0x80370309"] {
            assert!(refused(&error(hr), 0x48));
            assert!(!refused(&error(hr), 0x3b));
        }
        assert!(!refused(&error("0x80004005"), 0x48));
    }
}
