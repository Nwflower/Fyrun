//! Bounded ARM64 Image, DTB and initrd placement.
use super::args::Arm64Args;
use fyrun_machine_arm64::platform::{
    Arm64MachineConfig, ENTRY_DEFAULT_OFFSET, FDT_DEFAULT_OFFSET, FdtChosen, RAM_BASE,
    build_vmapple_fdt_with_chosen, linux_image::LinuxImage,
};
use fyrun_types::{Gpa, GuestMemory, VmmError};
use std::fs;
use std::io::Read;
use std::path::Path;
pub(crate) struct Placement {
    pub(crate) cfg: Arm64MachineConfig,
    pub(crate) chosen: FdtChosen,
    pub(crate) load_addr: u64,
    pub(crate) kernel: std::ops::Range<u64>,
    pub(crate) image: Vec<u8>,
    pub(crate) initrd: Option<(u64, Vec<u8>)>,
    pub(crate) fdt_len: usize,
}

pub(crate) fn is_macho(image: &[u8]) -> bool {
    image.starts_with(&0xfeed_facfu32.to_le_bytes())
}

fn read_bounded_file(path: &Path, label: &str, max_bytes: u64) -> Result<Vec<u8>, VmmError> {
    let dev = |msg: String| VmmError::Device(msg);
    let meta = fs::metadata(path).map_err(|e| dev(format!("{label}: {e}")))?;
    if !meta.is_file() {
        return Err(dev(format!("{label} must be a regular file")));
    }
    if meta.len() > max_bytes {
        return Err(dev(format!(
            "{label} size {} exceeds RAM limit {max_bytes}",
            meta.len()
        )));
    }
    let io = |e: std::io::Error| dev(format!("{label}: {e}"));
    let mut file = fs::File::open(path).map_err(io)?;
    let len = usize::try_from(meta.len()).map_err(|_| dev(format!("{label} too large")))?;
    let mut data = Vec::new();
    data.try_reserve_exact(len)
        .map_err(|e| dev(format!("{label}: {e}")))?;
    data.resize(len, 0);
    file.read_exact(&mut data).map_err(io)?;
    if file.read(&mut [0]).map_err(io)? != 0 {
        return Err(dev(format!("{label} grew during read")));
    }
    Ok(data)
}

pub(crate) fn plan_placement(a: &Arm64Args<'_>, page: u64) -> Result<Placement, VmmError> {
    let dev = |msg: &str| VmmError::Device(msg.to_owned());
    use fyrun_machine_arm64::platform::Arm64MachineProfile;
    let mut cfg = match a.board {
        Arm64MachineProfile::LinuxVirt => Arm64MachineConfig::new(RAM_BASE, a.ram_size),
        Arm64MachineProfile::Vmapple => Arm64MachineConfig::vmapple(a.ram_size),
    }
    .with_vcpus(a.cpus);
    cfg.exec_config.pauth_policy = a.pauth;
    if let Some(serial) = a.boot.serial {
        cfg = cfg.with_serial(serial);
    }
    let Some(path) = a.image else {
        return Ok(Placement {
            load_addr: cfg.entry_pc,
            kernel: 0..0,
            cfg,
            image: Vec::new(),
            chosen: FdtChosen::default(),
            initrd: None,
            fdt_len: 0,
        });
    };
    let image = read_bounded_file(path, "--image", a.ram_size)?;
    if image.is_empty() {
        return Err(dev("--image file is empty"));
    }
    if a.xnu {
        let load_addr = a.load_addr.unwrap_or(RAM_BASE + 0x80000);
        // Only LinuxVirt constructs a temporary FDT. VMApple starts without one.
        if a.board == Arm64MachineProfile::LinuxVirt {
            cfg.fdt_pa = if load_addr >= RAM_BASE + 0x80000 {
                RAM_BASE
            } else {
                RAM_BASE + 0x80000
            };
        }
        cfg.entry_pc = load_addr;
        return Ok(Placement {
            cfg,
            image,
            load_addr,
            // XNU's installed BootArgs carry the actual end, including Mach-O BSS.
            kernel: 0..0,
            chosen: FdtChosen::default(),
            initrd: None,
            fdt_len: 0,
        });
    }
    let initrd_data = a
        .initrd
        .map(|p| read_bounded_file(p, "--initrd", a.ram_size))
        .transpose()?;
    let ram_end = RAM_BASE
        .checked_add(a.ram_size)
        .ok_or_else(|| dev("RAM overflow"))?;
    let usable_end = usable_end(ram_end, a.cpus)?;
    if a.board == Arm64MachineProfile::Vmapple {
        let load_addr = a.load_addr.unwrap_or(RAM_BASE + ENTRY_DEFAULT_OFFSET);
        cfg.entry_pc = a.entry_pc.unwrap_or(load_addr);
        if load_addr
            .checked_add(image.len() as u64)
            .is_none_or(|end| end > usable_end)
            || cfg.entry_pc >= usable_end
        {
            return Err(dev("vmapple image or entry outside usable RAM"));
        }
        return Ok(Placement {
            cfg,
            kernel: load_addr..load_addr + image.len() as u64,
            image,
            load_addr,
            chosen: FdtChosen::default(),
            initrd: None,
            fdt_len: 0,
        });
    }
    let linux = LinuxImage::detect(&image, RAM_BASE, a.load_addr)?;
    let (load_addr, image_end) = if let Some(kernel) = &linux {
        (kernel.load, kernel.end)
    } else {
        let addr = a.load_addr.unwrap_or(RAM_BASE + ENTRY_DEFAULT_OFFSET);
        (
            addr,
            addr.checked_add(image.len() as u64)
                .ok_or_else(|| dev("image overflow"))?,
        )
    };
    let entry_pc = a.entry_pc.unwrap_or(load_addr);
    if linux.is_some() && entry_pc != load_addr {
        return Err(dev("ARM64 Image must enter at its load address"));
    }
    if load_addr < RAM_BASE
        || image_end > usable_end
        || entry_pc < RAM_BASE
        || entry_pc >= usable_end
    {
        return Err(dev("image or entry outside usable RAM"));
    }
    cfg.entry_pc = entry_pc;
    cfg.fdt_pa = if linux.is_some() {
        image_end
            .checked_next_multiple_of(16384)
            .ok_or_else(|| dev("FDT alignment overflow"))?
    } else {
        RAM_BASE + FDT_DEFAULT_OFFSET
    };
    let cmdline = a.cmdline.map(str::to_owned);
    let probe = FdtChosen {
        cmdline: cmdline.clone(),
        initrd_range: initrd_data.as_ref().map(|_| (RAM_BASE, RAM_BASE)),
    };
    let probe_fdt = build_vmapple_fdt_with_chosen(&cfg.platform, cfg.vcpu_count, &probe)?;
    let fdt_end = cfg
        .fdt_pa
        .checked_add(probe_fdt.len() as u64)
        .ok_or_else(|| dev("FDT overflow"))?;
    if cfg.fdt_pa < RAM_BASE || fdt_end > usable_end {
        return Err(dev("FDT exceeds usable RAM"));
    }
    if load_addr < fdt_end && cfg.fdt_pa < image_end {
        return Err(dev(&format!("image overlaps FDT at {:#x}", cfg.fdt_pa)));
    }
    let (initrd, initrd_range) = match initrd_data {
        Some(bytes) => {
            let start = image_end
                .max(fdt_end)
                .checked_next_multiple_of(page)
                .ok_or_else(|| dev("align overflow"))?;
            let end = start
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| dev("initrd overflow"))?;
            if linux.is_some() && end - (load_addr & !((1 << 30) - 1)) > (32 << 30) {
                return Err(dev("Image and initrd exceed 32 GiB boot window"));
            }
            if end > usable_end {
                return Err(dev("initrd exceeds usable RAM"));
            }
            (Some((start, bytes)), Some((start, end)))
        }
        None => (None, None),
    };
    Ok(Placement {
        load_addr,
        kernel: load_addr..image_end,
        cfg,
        chosen: FdtChosen {
            cmdline,
            initrd_range,
        },
        image,
        initrd,
        fdt_len: probe_fdt.len(),
    })
}

pub(crate) fn install_xnu(
    machine: &mut fyrun_machine_arm64::platform::Arm64Machine,
    a: &Arm64Args<'_>,
    data: &[u8],
    load_gpa: u64,
) -> Result<std::ops::Range<u64>, VmmError> {
    use fyrun_devices::virtio::RngBackend;
    use fyrun_machine_arm64::platform::{XnuBootSpec, XnuImage};

    let (image, virt_base) = if is_macho(data) {
        (XnuImage::MachO(data), 0xffff_ff80_0000_0000)
    } else {
        (
            XnuImage::Raw {
                data,
                load_gpa,
                entry_gpa: a.entry_pc.unwrap_or(load_gpa),
            },
            RAM_BASE,
        )
    };
    if !machine.fdt().is_empty() {
        machine
            .memory()
            .write_gpa(Gpa(machine.fdt_pa()), &vec![0; machine.fdt().len()])?;
    }
    let mut random_seed = [0; 64];
    fyrun_host::adapters::HostRngBackend.fill(&mut random_seed)?;
    let mut remaining = a.ram_size;
    let mut read = |path: &Path, label: &str| {
        let bytes = read_bounded_file(path, label, remaining)?;
        remaining -= bytes.len() as u64;
        Ok::<_, VmmError>(bytes)
    };
    let payloads = fyrun_machine_arm64::platform::XnuPayloads {
        ramdisk: a
            .boot
            .ramdisk
            .map(|p| read(p, "--xnu-ramdisk"))
            .transpose()?,
        trustcaches: a
            .boot
            .trustcaches
            .iter()
            .map(|p| read(p, "--xnu-trustcache"))
            .collect::<Result<_, _>>()?,
    };
    machine.load_xnu_boot_with_payloads(
        &XnuBootSpec {
            image,
            virt_base,
            boot_args_gpa: 0,
            adt_gpa: 0,
            command_line: a.cmdline.unwrap_or_default(),
            random_seed,
            ecid: a.boot.ecid.unwrap_or(1),
            machine_type: 0,
            boot_flags: 0,
            video: Default::default(),
        },
        payloads,
    )?;
    // Blob exclusion includes pre-kernel TrustCache, BSS, ADT and padded RAMDisk.
    let info = machine
        .xnu_boot_info()
        .ok_or_else(|| VmmError::Device("missing XNU handoff".into()))?;
    Ok(RAM_BASE..info.top_of_kernel_data)
}

fn usable_end(ram_end: u64, cpus: u16) -> Result<u64, VmmError> {
    let limit = fyrun_machine_arm64::platform::xnu_boot::usable_ram_end(ram_end, cpus)?;
    if limit <= RAM_BASE {
        return Err(VmmError::Device("RAM too small".into()));
    }
    Ok(limit)
}

/// Install in ascending GPA order before any vCPU runs. Keep the same ranges
/// for sparse restore so a page saved as zero cannot retain cold boot bytes.
pub(crate) fn install_blobs(
    machine: &fyrun_machine_arm64::platform::Arm64Machine,
    a: &Arm64Args<'_>,
    kernel: std::ops::Range<u64>,
    initrd: Option<(u64, u64)>,
    zeros: &mut Vec<(u64, usize)>,
) -> Result<(), VmmError> {
    if a.boot.blobs.is_empty() {
        return Ok(());
    }
    let limit = usable_end(RAM_BASE + a.ram_size, a.cpus)?;
    // The headless framebuffer sits above topOfKernelData but below the stacks.
    let limit = machine
        .xnu_headless_vram()
        .map_or(limit, |vram| limit.min(vram.start));
    let mut floor = RAM_BASE;
    let mut buf = vec![0; 64 << 10];
    let fdt = machine.fdt_pa()..machine.fdt_pa() + machine.fdt().len() as u64;

    for &(start, path) in &a.boot.blobs {
        let error = |msg: &str| {
            VmmError::Device(format!("--load-blob {}@{start:#x}: {msg}", path.display()))
        };
        let io = |e: std::io::Error| error(&e.to_string());
        if !fs::metadata(path).map_err(io)?.is_file() {
            return Err(error("expected a regular file"));
        }
        let mut file = fs::File::open(path).map_err(io)?;
        let meta = file.metadata().map_err(io)?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(error("expected a nonempty regular file"));
        }
        let end = start
            .checked_add(meta.len())
            .filter(|&end| start >= RAM_BASE && end <= limit)
            .ok_or_else(|| error("outside usable RAM"))?;
        let overlaps = |r: &std::ops::Range<u64>| !r.is_empty() && start < r.end && r.start < end;
        if start < floor
            || overlaps(&kernel)
            || (!a.xnu && overlaps(&fdt))
            || initrd.is_some_and(|(lo, hi)| overlaps(&(lo..hi)))
        {
            return Err(error("overlaps boot data or another blob"));
        }
        let mut at = start;
        while at < end {
            let n = buf.len().min((end - at) as usize);
            file.read_exact(&mut buf[..n]).map_err(io)?;
            machine.memory().write_gpa(Gpa(at), &buf[..n])?;
            at += n as u64;
        }
        if file.read(&mut buf[..1]).map_err(io)? != 0 {
            return Err(error("file grew during read"));
        }
        zeros.push((start, meta.len() as usize));
        floor = end;
    }
    Ok(())
}
