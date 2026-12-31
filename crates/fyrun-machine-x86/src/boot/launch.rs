//! Q35 boot policy shared by direct boot, interactive runs and non-CLI callers.
use crate::{Boot, Machine, PlatformOptions, Topology, X86GuestProfile};
use fyrun_devices::{PciSlot, pc::routing::slot_gsi};
use fyrun_storage::{MemoryImageBackend, Qcow2Backend, RawImageBackend, inspect_image};
use fyrun_types::{BlockBackend, DiskFormat, GuestArch, VmConfig, VmmError};
use std::{path::Path, sync::Arc};

/// Direct boot media. Ownership keeps the firmware and Linux paths disjoint.
pub enum BootMedia {
    Firmware {
        code: Vec<u8>,
        vars: Vec<u8>,
    },
    Linux {
        kernel: Vec<u8>,
        initrd: Vec<u8>,
        cmdline: String,
    },
}

impl BootMedia {
    pub fn firmware(code: Vec<u8>, vars: Option<Vec<u8>>) -> Self {
        let vars = vars.unwrap_or_else(|| synthesize_ovmf_vars(code.len()));
        Self::Firmware { code, vars }
    }

    pub fn linux(
        kernel: Vec<u8>,
        initrd: Vec<u8>,
        cmdline: String,
        config: Option<&str>,
    ) -> Result<Self, String> {
        let (initrd, cmdline) = match config {
            None => (initrd, cmdline),
            Some(text) => (
                super::bootconfig::append_bootconfig(&initrd, text)?,
                super::bootconfig::ensure_cmdline_bootconfig(&cmdline),
            ),
        };
        Ok(Self::Linux {
            kernel,
            initrd,
            cmdline,
        })
    }

    pub fn boot(&self) -> Boot<'_> {
        match self {
            Self::Firmware { code, vars } => Boot::Ovmf { code, vars },
            Self::Linux {
                kernel,
                initrd,
                cmdline,
            } => Boot::Linux {
                bzimage: kernel,
                initrd,
                cmdline,
            },
        }
    }
}

fn synthesize_ovmf_vars(code_len: usize) -> Vec<u8> {
    let span: usize = if code_len < 2 << 20 { 2 << 20 } else { 4 << 20 };
    vec![0xFF; span.saturating_sub(code_len).max(4096)]
}

pub struct BootDisk<'a> {
    pub path: &'a Path,
    pub read_only: bool,
}

const BLK_SLOTS: [PciSlot; 4] = [
    PciSlot::VirtioBlk,
    PciSlot::VirtioBlk2,
    PciSlot::VirtioBlk3,
    PciSlot::VirtioBlk4,
];

fn open_blk_disk(path: &Path, read_only: bool) -> Result<Arc<dyn BlockBackend>, VmmError> {
    let info = inspect_image(path)?;
    let backend: Arc<dyn BlockBackend> = match (info.format, read_only) {
        (DiskFormat::RawSparse, true) => Arc::new(RawImageBackend::open_read_only(path, 512)?),
        (DiskFormat::RawSparse, false) => Arc::new(RawImageBackend::open_read_write(path, 512)?),
        (DiskFormat::Qcow2V3, true) => Arc::new(Qcow2Backend::open_read_only(path)?),
        (DiskFormat::Qcow2V3, false) => Arc::new(Qcow2Backend::open_read_write(path)?),
    };
    Ok(backend)
}

fn disk_id(prefix: &str, index: usize) -> [u8; 20] {
    let label = format!("{prefix}-{:06}", index + 1);
    let mut id = [b' '; 20];
    let n = label.len().min(id.len());
    id[..n].copy_from_slice(&label.as_bytes()[..n]);
    id
}

impl Topology {
    pub fn for_profile(
        profile: X86GuestProfile,
        cpus: u16,
        ram: u64,
        pool: Option<u64>,
    ) -> crate::Result<Self> {
        let topology = Self::new(profile.blueprint(cpus)?, ram, None)?;
        match pool {
            Some(bytes) => topology.with_pool_size(bytes),
            None => Ok(topology),
        }
    }
}

impl Machine {
    /// Assemble a Q35 machine on the host's supported hypervisor with the default CPU policy.
    pub fn boot_native(
        topology: Topology,
        media: &BootMedia,
        options: PlatformOptions,
    ) -> crate::Result<Self> {
        let vm_cfg = VmConfig {
            arch: GuestArch::X86_64,
            vcpu_count: topology.blueprint.vcpu_count,
            enable_x2apic: false,
            intercept_msr_gp: matches!(media, BootMedia::Firmware { .. }),
            cpuid_policy: Vec::new(),
        };

        #[cfg(windows)]
        {
            Self::whp_with_platform(topology, vm_cfg, media.boot(), options)
        }
        #[cfg(target_os = "linux")]
        {
            Self::kvm_with_platform(topology, vm_cfg, media.boot(), options)
        }
    }

    /// Populate boot slots once, in the order used by guest firmware and saved device state.
    /// The caller owns the new machine and discards it if attachment fails.
    pub fn attach_boot_storage(
        &mut self,
        disks: &[BootDisk<'_>],
        cloud_init_iso: Option<Vec<u8>>,
        nvme: Option<&Path>,
    ) -> crate::Result<()> {
        if disks.len() + usize::from(cloud_init_iso.is_some()) > BLK_SLOTS.len() {
            return Err(crate::invalid("too many virtio-blk attachments"));
        }
        for (idx, disk) in disks.iter().enumerate() {
            let backend = open_blk_disk(disk.path, disk.read_only)?;
            self.attach_virtio_blk_at(BLK_SLOTS[idx], backend, disk_id("FyRun-disk", idx))?;
        }
        if let Some(iso) = cloud_init_iso {
            let slot_idx = disks.len();
            let backend = Arc::new(MemoryImageBackend::new(iso)?);
            self.attach_virtio_blk_at(
                BLK_SLOTS[slot_idx],
                backend,
                disk_id("FyRun-cidata", slot_idx),
            )?;
        }
        if let Some(nvme_path) = nvme {
            let info = inspect_image(nvme_path)?;
            let slot = PciSlot::NvmeSystem;
            let gsi = slot_gsi(slot, 0)?;
            self.attach_image(slot, nvme_path, info.format, gsi)?;
        }

        Ok(())
    }

    pub fn prefault_ram(&self, mut bytes: u64) -> Result<(), fyrun_types::VmmError> {
        use fyrun_types::{AddressRangeKind, Gpa};
        // Walk actual RAM windows, skipping the PCI hole, flash and shared pools.
        // A read faults in backing pages without dirtying a restored guest.
        for range in &self.topology().plan().ranges {
            if range.kind == AddressRangeKind::Ram {
                let len = bytes.min(range.size);
                for offset in (0..len).step_by(fyrun_host::HOST_PAGE_SIZE) {
                    self.memory()
                        .read_gpa(Gpa(range.start + offset), &mut [0])?;
                }
                bytes -= len;
                if bytes == 0 {
                    break;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn firmware_supplies_erased_variables_only_when_missing() {
        for (size, remaining) in [(0x1f0000, 0x10000), (0x200000, 0x200000), (0x400000, 4096)] {
            let media = BootMedia::firmware(vec![0; size], None);
            let Boot::Ovmf { code, vars } = media.boot() else {
                unreachable!()
            };
            assert_eq!(code.len(), size);
            assert_eq!(vars.len(), remaining);
            assert!(vars.iter().all(|b| *b == 0xff));
        }
        let media = BootMedia::firmware(vec![1], Some(vec![2]));
        assert!(matches!(
            media.boot(),
            Boot::Ovmf {
                code: [1],
                vars: [2]
            }
        ));
    }
    #[test]
    fn disk_ids_use_stable_one_based_slots() {
        assert_eq!(&disk_id("FyRun-disk", 0), b"FyRun-disk-000001   ");
        assert_eq!(&disk_id("FyRun-cidata", 3), b"FyRun-cidata-000004 ");
    }
}
