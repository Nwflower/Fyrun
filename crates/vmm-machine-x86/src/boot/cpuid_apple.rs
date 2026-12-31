//! Q35 Apple CPU model. WHP/KVM retain ownership of dynamic CR4 and APIC fields.
use crate::{Result, invalid};
use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};
use vmm_contracts::{CpuidEntry as Leaf, CpuidExit, ExitCompletion, VmConfig};

#[cfg(target_arch = "x86_64")]
fn host(leaf: u32) -> Leaf {
    let r = std::arch::x86_64::__cpuid_count(leaf, 0);
    Leaf {
        leaf,
        subleaf: 0,
        eax: r.eax,
        ebx: r.ebx,
        ecx: r.ecx,
        edx: r.edx,
    }
}
#[cfg(not(target_arch = "x86_64"))]
fn host(leaf: u32) -> Leaf {
    Leaf {
        leaf,
        ..Default::default()
    }
}

#[cfg(target_arch = "x86_64")]
fn calibrate() -> Result<u32> {
    if host(1).edx & (1 << 4) == 0 {
        return Err(invalid("TSC unavailable"));
    }
    let sample = || {
        // SAFETY: CPUID.1:EDX.TSC checked above, SSE2 is baseline on x86-64.
        unsafe {
            std::arch::x86_64::_mm_lfence();
            std::arch::x86_64::_rdtsc()
        }
    };
    let mut samples = [0; 3];
    for khz in &mut samples {
        let start = Instant::now();
        let first = sample();
        std::thread::sleep(Duration::from_millis(15));
        let ticks = sample()
            .checked_sub(first)
            .ok_or_else(|| invalid("TSC regressed"))?;
        let ns = start.elapsed().as_nanos();
        *khz = u32::try_from((u128::from(ticks) * 1_000_000).checked_div(ns).unwrap_or(0))
            .map_err(|_| invalid("TSC frequency overflow"))?;
    }
    samples.sort_unstable();
    if samples[1] < 100_000 {
        return Err(invalid("invalid TSC calibration"));
    }
    Ok(samples[1])
}
#[cfg(not(target_arch = "x86_64"))]
fn calibrate() -> Result<u32> {
    Err(invalid("Apple CPU needs x86-64 TSC"))
}

fn intel() -> bool {
    let vendor = host(0);
    (vendor.ebx, vendor.edx, vendor.ecx) == (0x756e6547, 0x49656e69, 0x6c65746e)
}

fn signature(eax: u32) -> u32 {
    let model = ((eax >> 12) & 0xf0) | ((eax >> 4) & 0xf);
    if intel()
        && (eax >> 8) & 15 == 6
        && matches!(model, 0x4e | 0x5e | 0x8e | 0x9e | 0x55 | 0x7e | 0xa5 | 0xa6)
    {
        eax
    } else {
        0x0005_06e3
    }
}

pub(crate) fn configure(config: &mut VmConfig, deadline: bool) -> Result<()> {
    config.intercept_msr_gp |= !intel();
    config.cpuid_policy = policy(config.vcpu_count, deadline, &config.cpuid_policy)?;
    Ok(())
}

pub(crate) fn policy(count: u16, deadline: bool, defaults: &[Leaf]) -> Result<Vec<Leaf>> {
    if !(1..=64).contains(&count) {
        return Err(invalid("Apple CPUID supports 1..64 cores"));
    }
    static KHZ: OnceLock<Result<u32>> = OnceLock::new();
    let khz = KHZ.get_or_init(calibrate).clone()?;
    let mhz = (khz + 500) / 1000;
    let n = u32::from(count);
    let capacity = n.next_power_of_two();
    let source = |leaf| {
        defaults
            .iter()
            .find(|e| e.leaf == leaf && e.subleaf == 0)
            .copied()
            .unwrap_or_else(|| host(leaf))
    };
    let mut entries = crate::boot::cpuid::build_cpuid_policy(&[source(1), source(7)], count);
    entries.retain(|e| e.leaf != 0xb);
    for e in &mut entries {
        match e.leaf {
            1 => {
                e.eax = signature(e.eax);
                e.ebx = (e.ebx & 0xffff) | (capacity << 16);
                e.ecx |= u32::from(deadline) << 24;
            }
            7 => {
                e.eax = 0;
                e.ebx &= !0xdc23_0000;
                e.ecx &= !0x0000_5842;
                e.edx &= !0x0080_010c;
            }
            0x4000_0000 => e.eax = 0x4000_0010,
            _ => {}
        }
    }
    let mut add = |leaf, subleaf, eax, ebx, ecx, edx| {
        entries.push(Leaf {
            leaf,
            subleaf,
            eax,
            ebx,
            ecx,
            edx,
        })
    };
    add(0, 0, 0x16, 0x756e6547, 0x6c65746e, 0x49656e69);
    for (idx, kind, level, ways, sets, sharing) in [
        (0, 1, 1, 8, 64, 1),
        (1, 2, 1, 8, 64, 1),
        (2, 3, 2, 4, 1024, 1),
        (3, 3, 3, 16, 8192, n),
    ] {
        add(
            4,
            idx,
            kind | (level << 5) | (1 << 8) | ((sharing - 1) << 14) | ((n - 1) << 26),
            ((ways - 1) << 22) | 63,
            sets - 1,
            0,
        );
    }
    add(4, 4, 0, 0, 0, 0);
    add(0xb, 0, 0, 1, 0x100, 0);
    add(0xb, 1, capacity.ilog2(), n, 0x201, 0);
    add(0xb, 2, 0, 0, 2, 0);
    add(0x15, 0, 24_000, khz, 24_000_000, 0);
    add(0x16, 0, mhz, mhz, 100, 0);
    add(0x4000_0010, 0, khz, 100_000, 0, 0);
    let ext = source(0x8000_0001);
    add(0x8000_0000, 0, 0x8000_0008, 0, 0, 0);
    add(0x8000_0001, 0, 0, 0, ext.ecx & 0x121, ext.edx & 0x2c10_0800);
    add(0x8000_0007, 0, 0, 0, 0, 1 << 8);
    Ok(entries)
}

// Injected backends (notably MockHV) can forward raw exits without a static table.
pub(crate) fn answer(entries: &[Leaf], id: u32, q: CpuidExit) -> ExitCompletion {
    let indexed = matches!(q.leaf, 4 | 7 | 0xb | 0x1f);
    let entry = entries
        .iter()
        .find(|e| e.leaf == q.leaf && (!indexed || e.subleaf == q.subleaf));
    if entry.is_none() && !indexed {
        return ExitCompletion::Continue;
    }
    let mut r = entry.copied().unwrap_or_default();
    match q.leaf {
        1 => r.ebx |= id << 24,
        0xb | 0x1f => {
            r.edx = id;
            if entry.is_none() {
                r.ecx = q.subleaf & 255;
            }
        }
        _ => {}
    }
    ExitCompletion::CpuidResult {
        eax: r.eax,
        ebx: r.ebx,
        ecx: r.ecx,
        edx: r.edx,
    }
}
