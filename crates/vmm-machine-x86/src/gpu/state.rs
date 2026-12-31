//! Read-only preflight for the public reims-graphics-pci v1 wire format.
//! The backend-specific tail is opaque. Its loader runs under the undo journal.
use crate::{
    Result,
    vmstate::{bytes, state},
};
use std::io::{Seek, SeekFrom};
use vmm_contracts::ReimsGpuBarLayout as Layout;
use vmm_reims_gpu::{BAR2_REGION_SIZE, BAR5_SIZE};

pub fn validate(r: &mut std::fs::File, topology: u32, bars: &crate::BarPreflight) -> Result<()> {
    let rom_size = u64::from(topology & !3);
    let wide = topology & 2 != 0;
    let connected = topology & 1 != 0;
    let mut words = [0; 10];
    for word in &mut words {
        *word = u32::from_le_bytes(bytes(r)?);
    }
    let [
        display,
        command,
        control,
        probe,
        bar0,
        unused,
        lo,
        hi,
        bar4,
        bar5,
    ] = words;
    let mut word = || Ok::<_, vmm_contracts::VmmError>(u32::from_le_bytes(bytes(r)?));
    let rom = if rom_size != 0 { word()? } else { 0 };
    let [_, _, _, masked, pending] = [word()?, word()?, word()?, word()?, word()?];
    if display != topology
        || command & !6 != 0
        || control & !0xc000 != 0
        || probe >> (6 + u32::from(rom_size != 0)) != 0
        || unused != 0
        || (!connected && !wide && bar5 != 0)
        || masked > 1
        || pending > 1
        || (pending == 1
            && (control & 0x8000 == 0
                || (command & 4 != 0 && control & 0x4000 == 0 && masked == 0)))
    {
        return Err(state("invalid GPU PCI or MSI-X state"));
    }

    for (index, base, len) in [
        (0, u64::from(bar0), Layout::BAR0_REGISTERS_SIZE),
        (2, u64::from(hi) << 32 | u64::from(lo), BAR2_REGION_SIZE),
        (
            4,
            u64::from(bar4) | if wide { u64::from(bar5) << 32 } else { 0 },
            Layout::BAR4_DOORBELLS_SIZE,
        ),
        (5, if connected { u64::from(bar5) } else { 0 }, BAR5_SIZE),
        (6, u64::from(rom & !1), rom_size),
    ] {
        if len == 0 {
            continue;
        }
        if !base.is_multiple_of(len) {
            return Err(state("misaligned GPU BAR"));
        }
        if command & 2 == 0 || base == 0 || (index == 6 && rom & 1 == 0) {
            continue;
        }
        bars.reserve(&format!("ReimsGraphics BAR{index}"), base, len)?;
    }
    const CHUNK: u64 = 65536;
    const COUNT: u64 = BAR2_REGION_SIZE / CHUNK;
    let mut minimum = 0;
    loop {
        let index = u64::from(u32::from_le_bytes(bytes(r)?));
        if index == COUNT {
            return Ok(());
        }
        if index < minimum || index > COUNT {
            return Err(state("invalid GPU sparse index"));
        }
        minimum = index + 1;
        r.seek(SeekFrom::Current(CHUNK as i64)).map_err(state)?;
    }
}
