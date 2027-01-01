use crate::{Interrupts, Machine, Result, Topology, cpu_state, lock, pci::Pci, vcpu_loop::Cpu};
use fyrun_core::vmstate::VmStateManager;
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{
    AddressRangeKind, ContractVersion, DiskBinding, Gpa, GuestArch, GuestMemory, VMSTATE_MAGIC,
    VMSTATE_SCHEMA_V1, VmStateCodec, VmStateHeader, VmStateSection, VmmError,
};
use std::io::{Read, Seek, Write};
use std::sync::Arc;

pub(crate) fn state(e: impl ToString) -> VmmError {
    VmmError::VmState(e.to_string())
}
pub(crate) fn bytes<const N: usize>(r: &mut dyn Read) -> Result<[u8; N]> {
    let mut buf = [0; N];
    r.read_exact(&mut buf).map_err(state)?;
    Ok(buf)
}
struct Platform {
    cpus: Vec<Arc<Cpu>>,
    mem: Arc<GuestMemoryManager>,
    irq: Arc<Interrupts>,
    pci: Arc<Pci>,
    topology: Topology,
    staging: bool,
}
impl Platform {
    fn layout(&self) -> Result<Vec<u8>> {
        let mut shape = self.topology.blueprint.to_json()?.into_bytes();
        for range in &self.topology.plan.ranges {
            shape.extend(range.start.to_le_bytes());
            shape.extend(range.size.to_le_bytes());
            shape.push(match range.kind {
                AddressRangeKind::Ram => 1,
                AddressRangeKind::Firmware => 2,
                AddressRangeKind::SharedPool => 3,
                _ => 0,
            });
        }
        Ok(shape)
    }
    fn chunks(&self, mut f: impl FnMut(Gpa, &mut [u8], bool) -> Result<()>) -> Result<()> {
        let mut buf = vec![0; 65536];
        let maps = self.mem.host_mappings()?;
        for range in &self.topology.plan.ranges {
            if !matches!(
                range.kind,
                AddressRangeKind::Ram | AddressRangeKind::Firmware
            ) {
                continue;
            }
            let code = range.kind == AddressRangeKind::Firmware && range.end()? == 1 << 32;
            if !maps.iter().any(|(_, g, m)| {
                g.0 == range.start
                    && m.byte_len == range.size
                    && m.prot.read
                    && m.prot.write != code
                    && (!code || m.prot.execute)
            }) {
                return Err(state("RAM or firmware mapping mismatch"));
            }
            for i in (0..range.size).step_by(buf.len()) {
                let n = (range.size - i).min(buf.len() as u64) as usize;
                f(Gpa(range.start + i), &mut buf[..n], code)?;
            }
        }
        Ok(())
    }
}
impl VmStateCodec for Platform {
    fn device_kind(&self) -> &'static str {
        "q35"
    }
    fn instance_id(&self) -> String {
        "system".into()
    }
    fn state_version(&self) -> u32 {
        if self.cpus.first().is_some_and(|cpu| cpu.apple.is_some()) {
            3
        } else {
            2
        }
    }
    fn quiesce(&self) -> Result<()> {
        if self.staging {
            return Ok(());
        }
        for cpu in &self.cpus {
            lock(&cpu.vcpu)?.quiesce_pending_exit()?
        }
        Ok(())
    }
    fn resume(&self) -> Result<()> {
        Ok(())
    } // Only explicit Machine::resume launches workers.
    fn save_to(&self, w: &mut dyn Write) -> Result<()> {
        w.write_all(&self.layout()?).map_err(state)?;
        w.write_all(&self.pci.state(None)?).map_err(state)?;
        self.irq.save(w)?;
        for cpu in &self.cpus {
            cpu_state::save(cpu, w)?
        }
        self.chunks(|gpa, data, _| {
            self.mem.read_gpa(gpa, data)?;
            w.write_all(data).map_err(state)
        })
    }
    fn load_from(&self, version: u32, r: &mut dyn Read) -> Result<()> {
        if version != self.state_version() {
            return Err(state(format!(
                "unsupported Q35 section v{version}, expected v{} (v1 lacks complete CPU/MSR state)",
                self.state_version()
            )));
        }
        let shape = self.layout()?;
        let mut got = vec![0; shape.len()];
        r.read_exact(&mut got).map_err(state)?;
        if got != shape {
            return Err(state("incompatible Q35 layout"));
        }
        let pci = bytes(r)?;
        self.pci.validate_state(pci)?;
        if !self.staging {
            self.pci.state(Some(pci))?;
        }
        self.irq.load(r)?;
        for (id, cpu) in self.cpus.iter().enumerate() {
            cpu_state::load(cpu, r, !self.staging).map_err(|e| state(format!("vCPU {id}: {e}")))?;
        }
        self.chunks(|gpa, data, code| {
            r.read_exact(data).map_err(state)?;
            if code {
                let mut current = vec![0; data.len()];
                self.mem.read_gpa(gpa, &mut current)?;
                if current != data {
                    return Err(state("firmware CODE mismatch"));
                }
                Ok(())
            } else if self.staging {
                Ok(())
            } else {
                self.mem.write_gpa(gpa, data)
            }
        })
    }
}

impl Machine {
    fn capture_disk_bindings(&self, flush: bool) -> Result<Vec<DiskBinding>> {
        let mut out = Vec::with_capacity(self.writable_disks.len());
        for (slot, backend) in &self.writable_disks {
            let caps = backend.caps();
            if caps.read_only {
                continue;
            }
            if flush && caps.supports_flush {
                backend.flush()?;
            }
            let layers = backend.snapshot_binding()?.ok_or_else(|| {
                state(format!(
                    "writable disk {slot} does not support reliable snapshot binding (physical drives and custom backends without layer identity are rejected)"
                ))
            })?;
            if layers.is_empty() {
                return Err(state(format!(
                    "writable disk {slot} returned empty snapshot binding layers"
                )));
            }
            out.push(DiskBinding {
                slot: slot.clone(),
                capacity_bytes: caps.capacity_bytes,
                sector_size: caps.sector_size,
                layers,
            });
        }
        Ok(out)
    }
    fn empty_manager(&self, disk_bindings: Option<Vec<DiskBinding>>) -> Result<VmStateManager> {
        VmStateManager::new(VmStateHeader {
            magic: VMSTATE_MAGIC,
            schema_version: VMSTATE_SCHEMA_V1,
            contract_version: ContractVersion::CURRENT,
            guest_arch: GuestArch::X86_64,
            vcpu_count: self.topology.blueprint.vcpu_count,
            ram_bytes: self.topology.ram,
            arm64_pauth_policy: None,
            disk_bindings,
        })
    }
    fn system(&self, irq: Arc<Interrupts>, staging: bool) -> Arc<Platform> {
        Arc::new(Platform {
            cpus: self.cpus.clone(),
            mem: self.memory.mem.clone(),
            irq,
            staging,
            pci: self.pci.clone(),
            topology: self.topology.clone(),
        })
    }
    fn manager(&self, disk_bindings: Option<Vec<DiskBinding>>) -> Result<VmStateManager> {
        self.idle()?;
        let mut m = self.empty_manager(disk_bindings)?;
        m.register(self.system(self.irq.clone(), false))?;
        m.register(self.intx.clone())?;
        self.platform.register(&mut m)?;
        self.pci.register(&mut m)?;
        if let Some(gpu) = &self.gpu {
            m.register(gpu.clone())?
        }
        if let Some(plugin) = &self.endpoints.plugin {
            m.register(plugin.codec(false)?)?;
        }
        Ok(m)
    }
    pub fn save<W: Write + Seek>(&mut self, w: &mut W) -> Result<Vec<VmStateSection>> {
        self.pause()?;
        let _wireless = self
            .wireless
            .as_ref()
            .map(|work| work.pause())
            .transpose()?;
        // Check device readiness and quiesce before flushing/capturing disks so
        // an in-progress NVMe shutdown rejects immediately instead of blocking.
        self.manager(None)?.save_with_prepare(w, |base| {
            let bindings = self.capture_disk_bindings(true)?;
            Ok((
                VmStateHeader {
                    disk_bindings: Some(bindings),
                    ..base.clone()
                },
                (),
            ))
        })
    }
    pub fn restore<R: Read + Seek>(&mut self, r: &mut R) -> Result<Vec<VmStateSection>> {
        self.pause()?;
        self.idle()?;
        let _wireless = self
            .wireless
            .as_ref()
            .map(|work| work.pause())
            .transpose()?;
        self.rejected_load = true;
        let bindings = self.capture_disk_bindings(false)?;
        let mut tx = crate::transaction::Transaction::new(
            self.empty_manager(Some(bindings.clone()))?,
            &self.topology,
        );
        // External codecs run before built-ins, independent of stream ordering.
        if let Some(plugin) = &self.endpoints.plugin {
            tx.add(plugin.codec(false)?, plugin.codec(true)?)?;
        }
        self.pci.stage_devices(&mut tx)?;
        if let Some(gpu) = &self.gpu {
            tx.gpu(
                gpu.clone(),
                self.gpu_rom_size
                    | if gpu.config_read(0x20, 4)? & 4 != 0 {
                        2
                    } else {
                        u32::from(gpu.config_read(0x24, 4)? != 0)
                    },
            )?;
        }
        let irq = self.irq.staging();
        let shadow = self.platform.staging(self.dma_memory(), &irq)?;
        for (live, probe) in self.platform.devices.iter().zip(&shadow.devices) {
            tx.add(live.clone(), probe.clone())?;
        }
        let intx = crate::irq::intx::Intx::new(&irq);
        tx.add(self.intx.clone(), intx.clone())?;
        tx.add(
            self.system(self.irq.clone(), false),
            self.system(irq.clone(), true),
        )?;
        let sections = tx.prepare(r)?;
        intx.validate_pending()?;
        if irq.com1_level()? != shadow.isa.asserted()? {
            return Err(state("IOAPIC and COM1 disagree"));
        }
        if irq.sci_level()? != shadow.pm.sci_asserted()? {
            return Err(state("IOAPIC and SCI disagree"));
        }
        // Re-verify writable disk bindings right before commit. A caller holding
        // the same backend handle in-process and concurrently writing after
        // this check violates the API contract and is outside this guarantee.
        let precommit = self.capture_disk_bindings(false)?;
        if precommit != bindings {
            return Err(state(
                "snapshot disk binding changed during restore before commit",
            ));
        }
        tx.commit(&self.pci, &mut self.failed_load, self.wireless.as_ref())?;
        // Native snapshot_load announces the load itself. Signal elapsed host
        // time only on the next actual VM run, never during staging or rollback.
        self.notify_on_resume = true;
        self.rejected_load = false;
        Ok(sections)
    }
}
