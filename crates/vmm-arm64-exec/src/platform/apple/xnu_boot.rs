//! Direct ARM64 kernel handoff.
use crate::CpuState;
use crate::platform::xnu_payloads::{PayloadData, XnuBootInfo, XnuPayloads};
use crate::platform::{Arm64Machine, Arm64MachineProfile, adt, apple::xnu_image};
use vmm_contracts::{Gpa, GuestMemory, VmmError};

pub(in crate::platform) const BLOCK: u64 = 32 << 20;

/// Reserve the descending 64 KiB stacks, top gap and one guard slot.
pub fn usable_ram_end(end: u64, count: u16) -> Result<u64, VmmError> {
    end.checked_sub(0x1000 + (u64::from(count) + 1) * 0x1_0000)
        .ok_or_else(|| invalid("stack reservation underflow"))
}

pub(in crate::platform) const PAGE: u64 = 0x4000;
/// Legacy LinuxVirt handoff with a 608-byte command line.
pub const BOOT_ARGS_SIZE: usize = 736;
pub const VMAPPLE_BOOT_ARGS_SIZE: usize = 1152;

pub(in crate::platform) fn invalid(msg: &str) -> VmmError {
    VmmError::InvalidConfig(format!("XNU boot: {msg}"))
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct BootVideo {
    pub base: u64,
    pub display: u64,
    pub stride: u64,
    pub width: u64,
    pub height: u64,
    pub depth: u64,
}

impl BootVideo {
    // Ambrosia's headless Boot_Video. XNU positions the progress image even
    // with serial output, so it needs real pixels and a writable RAM backing.
    const HEADLESS: Self = Self {
        base: 0,
        display: 1,
        stride: 640 * 4,
        width: 640,
        height: 1136,
        depth: 32 | (1 << 16), // 2x scale, neither rotation set
    };

    fn size(self) -> Result<u64, VmmError> {
        if self == Self::default() {
            return Ok(0);
        }
        let bits = self.depth & 0xff;
        if bits == 0
            || self.width == 0
            || self.height == 0
            || self
                .width
                .checked_mul(bits)
                .is_none_or(|n| n.div_ceil(8) > self.stride)
        {
            return Err(invalid("invalid framebuffer dimensions"));
        }
        self.stride
            .checked_mul(self.height)
            .ok_or_else(|| invalid("framebuffer overflow"))
    }
}

#[derive(Clone, Copy)]
pub enum XnuImage<'a> {
    Raw {
        data: &'a [u8],
        load_gpa: u64,
        entry_gpa: u64,
    },
    MachO(&'a [u8]),
}

/// Set both GPAs to zero for compact BootArgs and ADT placement after the kernel.
/// Load on a stopped machine. Supply fresh entropy on every cold boot.
#[derive(Clone, Copy)]
pub struct XnuBootSpec<'a> {
    pub image: XnuImage<'a>,
    pub virt_base: u64,
    pub adt_gpa: u64,
    pub boot_args_gpa: u64,
    pub command_line: &'a str,
    pub random_seed: [u8; 64],
    pub ecid: u64,
    pub machine_type: u32,
    pub boot_flags: u64,
    pub video: BootVideo,
}

/// LP64 wire image. Explicit offsets avoid exposing native padding or unaligned references.
pub struct BootArgs<const N: usize = BOOT_ARGS_SIZE>([u8; N]);

impl<const N: usize> BootArgs<N> {
    pub fn as_bytes(&self) -> &[u8; N] {
        &self.0
    }

    fn encode(
        spec: &XnuBootSpec<'_>,
        cfg: &crate::platform::Arm64MachineConfig,
        mem_size: u64,
        virt: u64,
        top: u64,
        len: u32,
    ) -> Self {
        let ram = cfg.platform.ram_base.0;
        let size = cfg.platform.ram_size;
        let mut buf = [0; N];
        let flags = N - 16;
        let video = spec.video;
        let revision = if N == VMAPPLE_BOOT_ARGS_SIZE { 3u16 } else { 2 };
        buf[..2].copy_from_slice(&revision.to_le_bytes());
        buf[2..4].copy_from_slice(&2u16.to_le_bytes());
        for (offset, value) in [
            (8, virt),
            (16, ram),
            (24, mem_size),
            (32, top),
            (40, video.base),
            (48, video.display),
            (56, video.stride),
            (64, video.width),
            (72, video.height),
            (80, video.depth),
            (96, virt + (spec.adt_gpa - ram)),
            (flags, spec.boot_flags),
            (flags + 8, size),
        ] {
            buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        buf[88..92].copy_from_slice(&spec.machine_type.to_le_bytes());
        buf[104..108].copy_from_slice(&len.to_le_bytes());
        buf[108..108 + spec.command_line.len()].copy_from_slice(spec.command_line.as_bytes());
        Self(buf)
    }
}

pub(in crate::platform) struct Handoff {
    pub entry: u64,
    pub args_gpa: u64,
    args: Box<[u8]>,
    video: BootVideo,
    adt_gpa: u64,
    tree: Vec<u8>,
    payloads: PayloadData,
    headless: Option<std::ops::Range<u64>>,
}

impl Handoff {
    pub fn install(&self, memory: &dyn GuestMemory) -> Result<(), VmmError> {
        if let Some(vram) = &self.headless {
            for page in vram.clone().step_by(PAGE as usize) {
                memory.write_gpa(Gpa(page), &[0; PAGE as usize])?;
            }
        }
        self.payloads.install(memory)?;
        memory.write_gpa(Gpa(self.adt_gpa), &self.tree)?;
        memory.write_gpa(Gpa(self.args_gpa), &self.args)
    }
}

impl Arm64Machine {
    /// Geometry installed at handoff, independent of later guest writes to BootArgs.
    pub fn boot_video(&self) -> Result<crate::platform::boot_video::BootVideoDescriptor, VmmError> {
        self.xnu
            .as_ref()
            .ok_or_else(|| invalid("missing handoff"))?
            .video
            .try_into()
    }

    /// Reserved guest RAM for the installed headless XNU framebuffer.
    /// Its start is the exclusive BootArgs.physBase + memSize ceiling.
    pub fn xnu_headless_vram(&self) -> Option<std::ops::Range<u64>> {
        self.xnu.as_ref()?.headless.clone()
    }

    /// Replaces the Linux FDT handoff. Call before starting vCPUs or compiling guest code.
    /// A rejected layout leaves RAM and the previous handoff untouched.
    pub fn load_xnu_boot(&mut self, spec: &XnuBootSpec<'_>) -> Result<CpuState, VmmError> {
        self.load_xnu_boot_with_payloads(spec, XnuPayloads::default())
    }

    pub fn xnu_boot_info(&self) -> Option<XnuBootInfo> {
        Some(self.xnu.as_ref()?.payloads.info)
    }

    pub fn load_xnu_boot_with_payloads(
        &mut self,
        spec: &XnuBootSpec<'_>,
        payloads: XnuPayloads,
    ) -> Result<CpuState, VmmError> {
        match self.config().profile {
            Arm64MachineProfile::LinuxVirt => self.load_with_args::<BOOT_ARGS_SIZE>(spec, payloads),
            Arm64MachineProfile::Vmapple => {
                self.load_with_args::<VMAPPLE_BOOT_ARGS_SIZE>(spec, payloads)
            }
        }
    }

    fn load_with_args<const N: usize>(
        &mut self,
        spec: &XnuBootSpec<'_>,
        payloads: XnuPayloads,
    ) -> Result<CpuState, VmmError> {
        let cfg = self.config();
        let platform = &cfg.platform;
        let ram = platform.ram_base.0;
        let size = platform.ram_size;
        let end = ram
            .checked_add(size)
            .ok_or_else(|| invalid("RAM overflow"))?;
        // 108 prefix bytes, four bytes of LP64 padding, then two trailing u64s.
        if !spec.virt_base.is_multiple_of(PAGE)
            || spec.command_line.len() >= N - 128
            || spec.command_line.contains('\0')
        {
            return Err(invalid("invalid virtual mapping or command line"));
        }
        let mut placed = *spec;
        let mut limit = usable_ram_end(end, cfg.vcpu_count)?;
        let mut mem_size = size;
        let mut headless = None;
        if cfg.profile == Arm64MachineProfile::Vmapple && spec.video == BootVideo::default() {
            let vram_end = limit & !(PAGE - 1);
            let reserve = BootVideo::HEADLESS.size()?.next_multiple_of(PAGE);
            limit = vram_end
                .checked_sub(reserve)
                .filter(|&base| base >= ram)
                .ok_or_else(|| invalid("insufficient RAM for headless framebuffer"))?;
            placed.video = BootVideo {
                base: limit,
                ..BootVideo::HEADLESS
            };
            headless = Some(limit..vram_end);
            mem_size = limit - ram;
        }
        let kernel = xnu_image::parse(
            spec.image,
            spec.virt_base,
            ram,
            limit,
            cfg.profile == Arm64MachineProfile::Vmapple,
        )?;
        if spec.boot_args_gpa == 0 && spec.adt_gpa == 0 {
            placed.boot_args_gpa = kernel
                .end
                .checked_next_multiple_of(PAGE)
                .ok_or_else(|| invalid("BootArgs alignment overflow"))?;
            placed.adt_gpa = placed
                .boot_args_gpa
                .checked_add(PAGE)
                .ok_or_else(|| invalid("ADT address overflow"))?;
        }
        let spec = &placed;
        if kernel.virt_base.checked_add(size - 1).is_none() {
            return Err(invalid("virtual RAM mapping overflow"));
        }
        let video_size = spec.video.size()?;
        let mut payloads = payloads.prepare(ram, kernel.base)?;
        // Preserve the single-page raw VMApple handoff. Both ADT passes must
        // use the same bank, including when RAMDisk placement changes.
        let bank_size = if self.vmapple().is_some() && matches!(spec.image, XnuImage::Raw { .. }) {
            4096
        } else {
            adt::BANK_SIZE
        };
        let bank = match self.vmapple() {
            Some(board) => board.aux_nvram(bank_size)?,
            None => None,
        }
        .unwrap_or_else(|| adt::nvram_bank(bank_size));
        let encode_tree = |info: &XnuBootInfo| {
            adt::boot_tree(self, spec, &kernel, video_size, N as u64, info, &bank)
        };
        let mut tree = encode_tree(&payloads.info)?;
        let len = u32::try_from(tree.len()).map_err(|_| invalid("ADT too large"))?;
        let mut spans = vec![
            (kernel.base, kernel.end - kernel.base),
            (spec.adt_gpa, u64::from(len)),
            (spec.boot_args_gpa, N as u64),
        ];
        if let Some(cache) = payloads.info.trustcache {
            spans.push(cache);
        }
        // A top carveout is outside memSize and must not inflate topOfKernelData.
        if video_size != 0 && headless.is_none() {
            spans.push((spec.video.base, video_size));
        }
        spans.sort_unstable();
        let mut top = ram;
        for (base, length) in spans {
            if !base.is_multiple_of(PAGE) || base < top {
                return Err(invalid("misaligned, below RAM or overlapping boot range"));
            }
            top = base
                .checked_add(length)
                .and_then(|n| n.checked_next_multiple_of(PAGE))
                .filter(|&n| n <= limit)
                .ok_or_else(|| invalid("boot range exceeds usable RAM"))?;
        }
        if let Some((pa, length)) = &mut payloads.info.ramdisk {
            *pa = top;
            top = top
                .checked_add(*length)
                .and_then(|n| n.checked_next_multiple_of(PAGE))
                .filter(|&n| n <= limit)
                .ok_or_else(|| invalid("RAMDisk exceeds usable RAM"))?;
            tree = encode_tree(&payloads.info)?;
            if tree.len() != len as usize {
                return Err(invalid("RAMDisk fixup changed ADT size"));
            }
        }
        payloads.info.top_of_kernel_data = top;
        if kernel.block_map {
            // 26B131 start.s subtracts the image displacement before LSR #25.
            let blocks = (mem_size - (kernel.base - ram)) / BLOCK;
            if blocks == 0 || top - ram > blocks * BLOCK {
                return Err(invalid("bootstrap blocks do not cover kernel data"));
            }
        }
        let args = BootArgs::<N>::encode(spec, cfg, mem_size, kernel.virt_base, top, len);
        let handoff = Handoff {
            entry: kernel.entry,
            args_gpa: spec.boot_args_gpa,
            args: Box::new(args.0),
            video: spec.video,
            adt_gpa: spec.adt_gpa,
            tree,
            payloads,
            headless,
        };
        let zero = [0; PAGE as usize];
        for segment in kernel.segments {
            if !segment.data.is_empty() {
                self.memory().write_gpa(Gpa(segment.base), segment.data)?;
            }
            let mut off = segment.data.len() as u64;
            while off < segment.size {
                let n = (segment.size - off).min(PAGE);
                self.memory()
                    .write_gpa(Gpa(segment.base + off), &zero[..n as usize])?;
                off += n;
            }
        }
        handoff.install(self.memory().as_ref())?;
        self.psci().set_pac_ecid(spec.ecid)?;
        self.xnu = Some(handoff);
        Ok(self.initial_cpu_state())
    }
}
