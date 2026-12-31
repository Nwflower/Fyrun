use super::{PlatformConfig, invalid};
use vmm_contracts::{AddressRange, AddressRangeKind as Kind, MemoryLayout, VmmError};

pub(crate) const FOUR_GIB: u64 = 1 << 32;
pub(crate) const IOAPIC: u64 = 0xfec0_0000;
pub(crate) const LAPIC: u64 = 0xfee0_0000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub e820: Vec<AddressRange>,
    pub code_start: u64,
    pub vars_start: u64,
    /// Exclusive, GiB-aligned OVMF aperture floor. Zero omits the fw_cfg file.
    pub reserved_end: u64,
}
impl Layout {
    pub fn e820_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.e820.len() * 20);
        for span in &self.e820 {
            bytes.extend(span.start.to_le_bytes());
            bytes.extend(span.size.to_le_bytes());
            bytes.extend(if span.kind == Kind::Ram { 1u32 } else { 2 }.to_le_bytes());
        }
        bytes
    }
}

pub fn build(c: &PlatformConfig) -> Result<Layout, VmmError> {
    c.cpu.count()?;
    c.pm.validate()?;
    let m = c.memory;
    m.validate()?;
    if m.low_ram_limit == 0
        || m.high_ram_base < FOUR_GIB
        || c.ram_bytes == 0
        || !c.ram_bytes.is_multiple_of(MemoryLayout::MIB)
        || !m.pcie_ecam_size.is_multiple_of(MemoryLayout::MIB)
        || m.pcie_ecam_size > 256 * MemoryLayout::MIB
        || !m.pcie_ecam_base.is_multiple_of(MemoryLayout::MIB)
        || [c.vars_len, c.code_len]
            .iter()
            .any(|&n| n == 0 || !n.is_multiple_of(4096))
    {
        return Err(invalid("invalid Q35 memory, ECAM or pflash size"));
    }
    let code_start = FOUR_GIB
        .checked_sub(c.code_len)
        .ok_or_else(|| invalid("code exceeds 4 GiB"))?;
    let vars_start = code_start
        .checked_sub(c.vars_len)
        .ok_or_else(|| invalid("pflash exceeds 4 GiB"))?;
    let mut plan = m.to_plan();
    for r in &plan.ranges {
        if r.end()? > FOUR_GIB {
            return Err(invalid("32-bit window above 4 GiB"));
        }
    }
    let low = c.ram_bytes.min(m.low_ram_limit);
    let high = c.ram_bytes - low;
    let ram_end = if high > 0 {
        let span = AddressRange {
            kind: Kind::Ram,
            start: m.high_ram_base,
            size: high,
        };
        plan.ranges.push(span);
        span.end()?
    } else {
        FOUR_GIB
    };
    for (kind, start, size) in [
        (Kind::Firmware, vars_start, FOUR_GIB - vars_start),
        (Kind::Reserved, IOAPIC, 4096),
        (Kind::Reserved, LAPIC, 4096),
    ] {
        plan.ranges.push(AddressRange { kind, start, size });
    }
    if let Some(h) = c.hpet {
        if !h.base.is_multiple_of(4096) {
            return Err(invalid("unaligned HPET"));
        }
        plan.ranges.push(AddressRange {
            kind: Kind::Reserved,
            start: h.base,
            size: 4096,
        });
    }
    let mut reserved_end = c.reserved_end;
    for (kind, window) in [
        (Kind::PciMmio64, c.mmio64),
        (Kind::SharedPool, c.shared_pool),
    ] {
        if let Some(w) = window {
            if !w.base.is_multiple_of(4096)
                || !w.size.is_multiple_of(4096)
                || (kind == Kind::PciMmio64 && w.base < FOUR_GIB)
            {
                return Err(invalid("invalid PCI64 or shared pool range"));
            }
            let span = AddressRange {
                kind,
                start: w.base,
                size: w.size,
            };
            if kind == Kind::SharedPool {
                reserved_end = reserved_end.max(span.end()?);
            }
            plan.ranges.push(span);
        }
    }
    plan.validate()?;
    // OVMF uses this optional value as the floor for 64-bit PCI allocation.
    if reserved_end != 0 {
        reserved_end = reserved_end
            .max(ram_end)
            .checked_next_multiple_of(MemoryLayout::GIB)
            .ok_or_else(|| invalid("reserved memory alignment overflow"))?;
    }
    // OVMF installs APIC, HPET and flash mappings itself. Type 2 HOBs would
    // preempt its MMIO registrations, so keep these ranges in validation only.
    let mut e820 = plan.ranges;
    e820.retain(|r| matches!(r.kind, Kind::Ram | Kind::PcieEcam | Kind::SharedPool));
    for span in &mut e820 {
        if span.start == 0 && span.kind == Kind::Ram {
            span.size = low;
        }
    }
    e820.sort_by_key(|r| r.start);
    Ok(Layout {
        e820,
        code_start,
        vars_start,
        reserved_end,
    })
}
