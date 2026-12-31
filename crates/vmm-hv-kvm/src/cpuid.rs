use crate::{
    ffi::{Cpuid, Cpuids},
    ioctl as k,
};
use std::fs::File;
use vmm_contracts::{VmConfig, VmmError};

pub fn install(system: &File, fd: &File, id: u32, cfg: &VmConfig) -> Result<(), VmmError> {
    let mut entries = supported(|t| k::supported_cpuid(system, t))?;
    apply_policy(&mut entries, &cfg.cpuid_policy)?;
    for e in &mut entries {
        match e.function {
            1 => {
                e.ebx = (e.ebx & 0x00ff_ffff) | (id << 24);
                if !cfg.enable_x2apic {
                    e.ecx &= !(1 << 21);
                }
            }
            0xb | 0x1f => e.edx = id,
            0x8000_001e => e.eax = id,
            _ => {}
        }
    }
    let mut table = Cpuids::new(entries.len())?;
    table.entries().copy_from_slice(&entries);
    k::set_cpuid(fd, &mut table)?;
    Ok(())
}

// Keep index matching consistent with the WHP policy lookup, including subleaf zero.
const INDEXED_LEAVES: [u32; 18] = [
    0x4,
    0x7,
    0xB,
    0xD,
    0xF,
    0x10,
    0x12,
    0x14,
    0x17,
    0x18,
    0x1D,
    0x1E,
    0x1F,
    0x20,
    0x23,
    0x24,
    0x8000_001D,
    0x8000_0026,
];

pub(crate) fn apply_policy(
    entries: &mut Vec<Cpuid>,
    policy: &[vmm_contracts::CpuidEntry],
) -> Result<(), VmmError> {
    // A listed leaf is authoritative. Never inherit additional host subleaves.
    entries.retain(|e| {
        !policy.iter().any(|p| p.leaf == e.function)
            || policy
                .iter()
                .any(|p| (p.leaf, p.subleaf) == (e.function, e.index))
    });
    entries
        .try_reserve(policy.len())
        .map_err(|e| k::error("CPUID policy", e))?;
    for p in policy {
        let index = match entries
            .iter()
            .position(|e| e.function == p.leaf && e.index == p.subleaf)
        {
            Some(i) => i,
            None => {
                entries.push(Cpuid {
                    function: p.leaf,
                    index: p.subleaf,
                    ..Default::default()
                });
                entries.len() - 1
            }
        };
        let e = &mut entries[index];
        if p.subleaf != 0 || INDEXED_LEAVES.contains(&p.leaf) {
            e.flags |= 1; // Require an exact subleaf match.
        }
        (e.eax, e.ebx, e.ecx, e.edx) = (p.eax, p.ebx, p.ecx, p.edx);
    }
    Ok(())
}

fn supported(
    mut get: impl FnMut(&mut Cpuids) -> std::io::Result<()>,
) -> Result<Vec<Cpuid>, VmmError> {
    const E2BIG: i32 = 7;
    let mut capacity = 128;
    loop {
        let mut table = Cpuids::new(capacity)?;
        match get(&mut table) {
            Err(e) if e.raw_os_error() == Some(E2BIG) => {
                capacity = (capacity * 2).max(table.count());
            }
            Err(e) => return Err(k::error("KVM_GET_SUPPORTED_CPUID", e)),
            Ok(()) => {
                let count = table.count();
                return table
                    .entries()
                    .get(..count)
                    .map(<[_]>::to_vec)
                    .ok_or_else(|| k::error("KVM_GET_SUPPORTED_CPUID", "invalid nent"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn e2big_grows_past_256_and_keeps_last_entry() {
        let entries = supported(|t| {
            if t.count() < 513 {
                return Err(std::io::Error::from_raw_os_error(7));
            }
            // SAFETY: emulate the kernel updating nent in the allocated header.
            unsafe {
                (*t.as_mut_ptr()).count = 513;
            }
            t.entries()[512].function = 0x8000_0021;
            Ok(())
        })
        .unwrap();
        assert_eq!(entries.len(), 513);
        assert_eq!(entries[512].function, 0x8000_0021);
    }

    #[test]
    fn apple_leaf_seven_hides_host_subleaves_beyond_zero() {
        let mut entries = vec![
            Cpuid {
                function: 7,
                eax: 1,
                ..Default::default()
            },
            Cpuid {
                function: 7,
                index: 1,
                eax: u32::MAX,
                ..Default::default()
            },
            Cpuid {
                function: 0xd,
                index: 1,
                eax: 17,
                ..Default::default()
            },
        ];
        apply_policy(
            &mut entries,
            &[vmm_contracts::CpuidEntry {
                leaf: 7,
                subleaf: 0,
                eax: 0,
                ebx: 42,
                ..Default::default()
            }],
        )
        .unwrap();
        assert_eq!(entries.len(), 2);
        let e = entries[0];
        assert_eq!(
            (e.function, e.index, e.eax, e.ebx, e.flags & 1),
            (7, 0, 0, 42, 1)
        );
        assert_eq!(
            (entries[1].function, entries[1].index, entries[1].eax),
            (0xd, 1, 17)
        );
    }

    #[test]
    fn explicitly_listed_indices_survive_and_missing_ones_are_added() {
        let mut entries = vec![Cpuid {
            function: 7,
            index: 1,
            ..Default::default()
        }];
        let policy = [0, 1].map(|subleaf| vmm_contracts::CpuidEntry {
            leaf: 7,
            subleaf,
            eax: 1 + subleaf,
            ..Default::default()
        });
        apply_policy(&mut entries, &policy).unwrap();
        assert_eq!(entries.len(), 2);
        for p in policy {
            let e = entries.iter().find(|e| e.index == p.subleaf).unwrap();
            assert_eq!((e.function, e.eax, e.flags & 1), (7, p.eax, 1));
        }
    }
}
