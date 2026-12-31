pub mod bootconfig;
pub mod cloud_init;
pub(crate) mod cpuid;
pub(crate) mod cpuid_apple;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub(crate) mod launch;

use crate::{Result, Topology, invalid};
use fyrun_hypervisor::HypervisorVcpu;
use fyrun_types::{Gpa, GuestMemory, X86CoreRegs, X86SegmentReg, X86TableReg, X86VcpuRunState};

pub enum Boot<'a> {
    Linux {
        bzimage: &'a [u8],
        initrd: &'a [u8],
        cmdline: &'a str,
    },
    Ovmf {
        code: &'a [u8],
        vars: &'a [u8],
    },
    /// Caller programs BSP registers and RAM before starting.
    Manual,
}

impl Boot<'_> {
    pub(crate) fn init(
        &self,
        cpu: &mut dyn HypervisorVcpu,
        mem: &dyn GuestMemory,
        topology: &Topology,
    ) -> Result<()> {
        if cpu.vcpu_id() != 0 {
            return cpu.set_run_state(X86VcpuRunState::WaitForSipi);
        }
        match self {
            Self::Manual => return Ok(()),
            Self::Ovmf { .. } => {
                let mut s = cpu.get_x86_sregs()?;
                s.cs = X86SegmentReg {
                    base: 0xffff_0000,
                    selector: 0xf000,
                    limit: 0xffff,
                    attributes: 0x9b,
                };
                let data = X86SegmentReg {
                    limit: 0xffff,
                    attributes: 0x93,
                    ..Default::default()
                };
                [s.ds, s.es, s.ss, s.fs, s.gs] = [data; 5];
                s.cr0 = 0x6000_0010;
                s.cr3 = 0;
                s.cr4 = 0;
                s.efer = 0;
                s.idtr = X86TableReg {
                    base: 0,
                    limit: 0xffff,
                };
                s.gdtr = s.idtr;
                cpu.set_x86_sregs(&s)?;
                cpu.set_x86_regs(&X86CoreRegs {
                    rip: 0xfff0,
                    rflags: 2,
                    ..Default::default()
                })?;
            }
            Self::Linux {
                bzimage,
                initrd,
                cmdline,
            } => {
                let base = load(topology, mem, bzimage, initrd, cmdline)?;
                long_mode(cpu, mem, base + 0x200)?;
            }
        }
        cpu.set_run_state(X86VcpuRunState::Runnable)
    }
}

const PARAMS: u64 = 0x7000;
const CMD: u64 = 0x20000;
const GDT: u64 = 0x8000;
const PML4: u64 = 0x9000;

fn load(
    t: &Topology,
    mem: &dyn GuestMemory,
    image: &[u8],
    initrd: &[u8],
    cmd: &str,
) -> Result<u64> {
    if image.len() < 0x268
        || image[0x1fe..0x200] != [0x55, 0xaa]
        || &image[0x202..0x206] != b"HdrS"
        || u16::from_le_bytes([image[0x206], image[0x207]]) < 0x20c
        || image[0x211] & 1 == 0
        || image[0x236] & 1 == 0
    {
        return Err(invalid("expected 64-bit bzImage protocol >= 2.12"));
    }
    let header_end = 0x202 + image[0x201] as usize;
    let sectors = match image[0x1f1] {
        0 => 4,
        n => n as usize,
    };
    let payload = image
        .get((sectors + 1) * 512..)
        .filter(|p| p.len() > 0x200)
        .ok_or_else(|| invalid("truncated kernel"))?;
    if header_end < 0x264 {
        return Err(invalid("short bzImage setup header"));
    }
    let mut p = [0u8; 4096];
    p[0x1f1..header_end].copy_from_slice(&image[0x1f1..header_end]);
    let field =
        |i: usize| u32::from_le_bytes([image[i], image[i + 1], image[i + 2], image[i + 3]]) as u64;
    let alignment = field(0x230);
    let base = if image[0x234] != 0 {
        if !alignment.is_power_of_two() {
            return Err(invalid("invalid kernel alignment"));
        }
        0x10_0000u64.next_multiple_of(alignment)
    } else {
        field(0x214)
    };
    let l = t.layout();
    let low = t.ram.min(l.low_ram_limit);
    // init_size covers the decompressor's entire workspace, which can
    // extend well beyond the compressed payload.
    let workspace_end = base + field(0x260).max(payload.len() as u64);
    if base < 0x10_0000
        || workspace_end > low
        || cmd.contains('\0')
        || cmd.len() as u64 > field(0x238)
        || cmd.len() >= 0x80000
    {
        return Err(invalid("kernel or command line exceeds boot area"));
    }
    let init = if initrd.is_empty() {
        0
    } else {
        let addr = low
            .min(field(0x22c) + 1)
            .saturating_sub(initrd.len() as u64)
            & !4095;
        if addr < workspace_end {
            return Err(invalid("initrd overlaps kernel workspace"));
        }
        mem.write_gpa(Gpa(addr), initrd)?;
        addr
    };
    p[0x70..0x78].copy_from_slice(&fyrun_devices::pc::DIRECT_RSDP.to_le_bytes());
    p[0x210] = 0xff;
    for (i, value) in [
        (0x214, base),
        (0x218, init),
        (0x21c, initrd.len() as u64),
        (0x228, CMD),
    ] {
        p[i..i + 4].copy_from_slice(&(value as u32).to_le_bytes());
    }
    for (addr, size, kind) in [
        (0, 0xa0000, 1u32),
        (0xa0000, 0x60000, 2),
        (0x100000, low - 0x100000, 1),
        (l.pcie_ecam_base, l.pcie_ecam_size, 2),
        (l.high_ram_base, t.ram - low, 1),
    ] {
        if size == 0 {
            continue;
        }
        let i = 0x2d0 + 20 * p[0x1e8] as usize;
        p[i..i + 8].copy_from_slice(&addr.to_le_bytes());
        p[i + 8..i + 16].copy_from_slice(&size.to_le_bytes());
        p[i + 16..i + 20].copy_from_slice(&kind.to_le_bytes());
        p[0x1e8] += 1;
    }
    mem.write_gpa(Gpa(base), payload)?;
    mem.write_gpa(Gpa(PARAMS), &p)?;
    mem.write_gpa(Gpa(CMD), cmd.as_bytes())?;
    mem.write_gpa(Gpa(CMD + cmd.len() as u64), &[0])?;
    Ok(base)
}

fn long_mode(cpu: &mut dyn HypervisorVcpu, mem: &dyn GuestMemory, rip: u64) -> Result<()> {
    let mut tables = vec![0; 6 * 4096];
    let mut put =
        |i: usize, value: u64| tables[i * 8..i * 8 + 8].copy_from_slice(&value.to_le_bytes());
    put(0, (PML4 + 4096) | 3);
    for i in 0..4 {
        put(512 + i, (PML4 + (2 + i as u64) * 4096) | 3);
    }
    for i in 0..2048 {
        put(1024 + i, ((i as u64) << 21) | 0x83);
    }
    mem.write_gpa(Gpa(PML4), &tables)?;
    for (i, desc) in [0u64, 0, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff]
        .iter()
        .enumerate()
    {
        mem.write_gpa(Gpa(GDT + i as u64 * 8), &desc.to_le_bytes())?;
    }
    let mut s = cpu.get_x86_sregs()?;
    s.gdtr = X86TableReg {
        base: GDT,
        limit: 31,
    };
    s.cs = X86SegmentReg {
        base: 0,
        limit: u32::MAX,
        selector: 0x10,
        attributes: 0xa09b,
    };
    let data = X86SegmentReg {
        selector: 0x18,
        attributes: 0xc093,
        ..s.cs
    };
    [s.ds, s.es, s.ss, s.fs, s.gs] = [data; 5];
    s.tr = X86SegmentReg {
        limit: 0xffff,
        attributes: 0x8b,
        ..Default::default()
    };
    s.cr0 = 0x8005_0033;
    s.cr3 = PML4;
    s.cr4 = 0x620;
    s.efer = 0x500;
    cpu.set_x86_sregs(&s)?;
    cpu.set_x86_regs(&X86CoreRegs {
        rip,
        rsi: PARAMS,
        rsp: 0x1fff0,
        rflags: 2,
        ..Default::default()
    })
}
