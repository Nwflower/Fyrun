// SPDX-License-Identifier: GPL-3.0-only
// FyRun Rootstock Monitor host wiring (adapted from local lab commit
// be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc; lab prototype referenced
// qemu-reims-vgpu accel/rootstock commit c1e550be190bddbf69fcaed5217f54ed2223f513,
// original SPDX: GPL-2.0-or-later; no QEMU source copied).

//! Host PA probing, monitor low-memory installation, identity page tables, and vCPU setup.

#![allow(non_upper_case_globals)]

use crate::abi::{
    self, AT_BOOT, AT_HEAP, AT_IMAGE, AT_SHARED, AT_TABLES, Boot, MAX_LOW_MEMORY, MIN_LOW_MEMORY,
    Span, shared,
};
use crate::whp::{Low, Partition, reg, segment};
use fyrun_machine_arm64::platform::{Arm64Machine, RAM_BASE, vmapple_misc};
use fyrun_types::VmmError;
use windows_sys::Win32::System::Hypervisor::*;

const MIB: u64 = 1 << 20;

/// Computes the usable guest PA bit width (`1 << bits == low_base`) from host CPUID 0x8000_0008.
pub(crate) fn host_pa_bits() -> Result<u32, VmmError> {
    let bits = (std::arch::x86_64::__cpuid(0x8000_0008).eax & 0xff)
        .saturating_sub(1)
        .min(40);
    if bits < 32 {
        return Err(VmmError::InvalidConfig(format!(
            "host physical address width is too narrow for monitor ({bits} usable bits)"
        )));
    }
    Ok(bits)
}

pub(crate) fn validate_low_memory(bytes: u64) -> Result<u64, VmmError> {
    if !(MIN_LOW_MEMORY..=MAX_LOW_MEMORY).contains(&bytes) || !bytes.is_multiple_of(4096) {
        return Err(VmmError::InvalidConfig(format!(
            "monitor low memory {bytes:#x} must be page-aligned within {MIN_LOW_MEMORY:#x}..={MAX_LOW_MEMORY:#x}"
        )));
    }
    Ok(bytes)
}

pub(crate) fn firmware_span(machine: &Arm64Machine) -> Span {
    if machine.vmapple().is_some() {
        Span {
            at: vmapple_misc::FW_BASE,
            len: vmapple_misc::FW_SIZE,
        }
    } else {
        Span::default()
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_boot_block(
    machine: &Arm64Machine,
    image_memory: u64,
    low_size: u64,
    pa_bits: u32,
    tsc_hz: u64,
    apic_hz: u64,
    entry_pc: u64,
    x0: u64,
    wide: bool,
) -> Boot {
    let cfg = machine.config();
    let map = cfg.address_map();
    let low_base = 1u64 << pa_bits;
    let cache = (low_size / 2 + AT_HEAP).next_multiple_of(2 * MIB);
    Boot {
        magic: abi::MAGIC,
        version: abi::VERSION,
        cpus: u32::from(cfg.vcpu_count),
        image: Span {
            at: AT_IMAGE,
            len: image_memory,
        },
        heap: Span {
            at: AT_HEAP,
            len: cache - AT_HEAP,
        },
        cache: Span {
            at: cache,
            len: low_size - cache,
        },
        shared: Span {
            at: AT_SHARED,
            len: shared::SIZE,
        },
        ram: Span {
            at: RAM_BASE,
            len: cfg.platform.ram_size,
        },
        low_base,
        arm_entry: entry_pc,
        arm_x0: x0,
        counter_hz: cfg.cntfrq_hz,
        tsc_hz,
        pa_bits,
        // FyRun's highest SPI INTID stays below 1020.
        spis: 960,
        gicd: map.gicd,
        gicr: map.gicr,
        firmware: firmware_span(machine),
        mwait_leaves: 1,
        wide: if wide { abi::WIDE } else { abi::MAY_WIDEN },
        apic_hz,
        ..Default::default()
    }
}

/// Installs the monitor image, 4 GiB 2 MiB identity page tables, and `Boot` block into `low`.
pub(crate) fn install(low: &Low, image: &[u8], boot: &Boot) -> Result<(), VmmError> {
    let mut tables = vec![0u64; 6 * 512];
    tables[0] = (AT_TABLES + 0x1000) | 3;
    for i in 0..4 {
        tables[512 + i] = (AT_TABLES + 0x2000 + i as u64 * 0x1000) | 3;
    }
    for i in 0..4 * 512 {
        tables[1024 + i] = (i as u64 * 2 * MIB) | 0x83;
    }
    let tables_bytes = tables.len() * size_of::<u64>();
    let image_end = (AT_IMAGE as usize)
        .checked_add(image.len())
        .ok_or_else(|| VmmError::MemoryMap("monitor image offset overflow".into()))?;
    let tables_end = (AT_TABLES as usize) + tables_bytes;
    let boot_end = (AT_BOOT as usize) + size_of::<Boot>();
    if image_end > low.len() || tables_end > AT_BOOT as usize || boot_end > AT_SHARED as usize {
        return Err(VmmError::MemoryMap(
            "monitor low-memory layout bounds exceeded".into(),
        ));
    }
    // SAFETY: `low` is exclusively owned prior to mapping into WHP; all three destinations are
    // non-overlapping, properly aligned (`AT_BOOT` is 4 KiB-aligned), and verified within `low.len()`.
    unsafe {
        low.ptr()
            .add(AT_IMAGE as usize)
            .copy_from_nonoverlapping(image.as_ptr(), image.len());
        low.ptr()
            .add(AT_TABLES as usize)
            .copy_from_nonoverlapping(tables.as_ptr().cast(), tables_bytes);
        low.ptr().add(AT_BOOT as usize).cast::<Boot>().write(*boot);
    }
    Ok(())
}

/// Creates and initializes all `0..cpus` x86-64 vCPUs before any worker thread starts.
pub(crate) fn init_vcpus(partition: &Partition, cpus: u32) -> Result<(), VmmError> {
    let data = segment(0x10, 0xc093, !0);
    for index in 0..cpus {
        partition.create_vcpu(index)?;
        partition.set(
            index,
            [
                (WHvX64RegisterCs, segment(8, 0xa09b, !0)),
                (WHvX64RegisterDs, data),
                (WHvX64RegisterEs, data),
                (WHvX64RegisterFs, data),
                (WHvX64RegisterGs, data),
                (WHvX64RegisterSs, data),
                (WHvX64RegisterLdtr, segment(0, 0x82, 0)),
                (WHvX64RegisterTr, segment(0, 0x8b, 0x67)),
                (WHvX64RegisterCr0, reg(0x8000_0033)),
                (WHvX64RegisterCr3, reg(AT_TABLES)),
                (WHvX64RegisterCr4, reg(0x620)),
                (WHvX64RegisterEfer, reg(0xd00)),
                (WHvX64RegisterRip, reg(AT_IMAGE)),
                (WHvX64RegisterRdi, reg(AT_BOOT)),
                (WHvX64RegisterRsi, reg(u64::from(index))),
                (WHvX64RegisterRflags, reg(2)),
                // Start all vCPUs active; secondary vCPUs otherwise wait for SIPI.
                (WHvRegisterInternalActivityState, reg(0)),
            ],
        )?;
    }
    Ok(())
}
