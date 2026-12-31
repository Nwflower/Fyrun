//! GPU sections v1 and v2 (optional timeline). Streaming 64 KiB BAR2 chunks.
use super::{
    BAR2_REGION_SIZE, HostSpan, Live, ReimsGpu, lock, msix::Msix, pci::Pci, restore::Journal,
};
use std::io::{Read, Write};
use std::sync::atomic::Ordering;
use vmm_contracts::{VmStateCodec, VmmError, guest_mem_ops::guest_read_bytes};

pub(super) const CHUNK: usize = 64 * 1024;
const COUNT: u32 = (BAR2_REGION_SIZE as usize / CHUNK) as u32;

pub(super) fn state(e: impl ToString) -> VmmError {
    VmmError::VmState(e.to_string())
}
fn word(w: &mut dyn Write, v: u32) -> Result<(), VmmError> {
    w.write_all(&v.to_le_bytes()).map_err(state)
}
fn read(r: &mut dyn Read) -> Result<u32, VmmError> {
    let mut b = [0; 4];
    r.read_exact(&mut b).map_err(state)?;
    Ok(u32::from_le_bytes(b))
}

fn save_region(region: HostSpan, w: &mut dyn Write) -> Result<(), VmmError> {
    let mut buf = vec![0; CHUNK];
    let zero = vec![0; CHUNK];
    for index in 0..COUNT {
        // SAFETY: Live pins the validated 1 GiB BAR2 throughout serialization and
        // index < COUNT guarantees a complete chunk. No guest reference is formed.
        unsafe {
            guest_read_bytes(region.ptr.as_ptr().add(index as usize * CHUNK), &mut buf);
        }
        if buf != zero {
            word(w, index)?;
            w.write_all(&buf).map_err(state)?;
        }
    }
    word(w, COUNT)
}

pub(super) fn load_region(
    region: HostSpan,
    r: &mut dyn Read,
    undo: &mut Journal,
) -> Result<(), VmmError> {
    let mut buf = vec![0; CHUNK];
    let mut next = read(r)?;
    for index in 0..COUNT {
        if next < index || next > COUNT {
            return Err(state("invalid GPU sparse index"));
        }
        if next == index {
            r.read_exact(&mut buf).map_err(state)?;
            next = read(r)?;
        } else {
            // Restore may target an already-used device. Zero every omitted chunk.
            buf.fill(0);
        }
        undo.replace(region, index, &buf)?;
    }
    if next != COUNT {
        return Err(state("missing GPU sparse terminator"));
    }
    Ok(())
}

impl ReimsGpu {
    fn load_quiesced(
        &self,
        live: &mut Live,
        version: u32,
        r: &mut dyn Read,
    ) -> Result<(), VmmError> {
        if read(r)? != live.topology() {
            return Err(state("GPU PCI topology mismatch"));
        }
        let mut pci = Pci {
            command: read(r)?,
            control: read(r)?,
            probes: read(r)?,
            ..Pci::default()
        };
        for value in &mut pci.bars[..live.bar_words()] {
            *value = read(r)?;
        }
        pci.validate(live)?;
        pci.targets(live)?;
        let mut msix = Msix::default();
        for value in &mut msix.table {
            *value = read(r)?;
        }
        let pending = read(r)?;
        if msix.table[3] > 1 || pending > 1 || (pending == 1 && pci.control & 0x8000 == 0) {
            return Err(state("invalid GPU MSI-X state"));
        }
        msix.pending = pending == 1;
        if msix.configure(&pci).is_some() {
            return Err(state("unmasked pending GPU vector"));
        }
        self.restore_state(live, pci, msix, version, r)
    }

    fn resume_live(&self, live: &mut Live) -> Result<(), VmmError> {
        if !live.quiesced {
            return Ok(());
        }
        if live.restore_failed {
            return Err(state("GPU rollback failed, device fenced"));
        }
        lock(&self.host.bars)?.resume(&self.host)?;
        let resume = (|| {
            self.host.reopen()?;
            if let Some(timeline) = &self.timeline {
                timeline.start();
            }
            if live.restore_irq {
                self.host.interrupt()?;
                live.restore_irq = false;
            }
            if live.backend_quiesced {
                live.backend.unquiesce()?;
                live.backend_quiesced = false;
            }
            Ok(())
        })();
        if let Err(e) = resume {
            if let Some(timeline) = &self.timeline {
                timeline.stop();
            }
            self.host.paused.store(true, Ordering::Release);
            lock(&self.host.bars)?
                .suspend(&self.host)
                .map_err(|undo| state(format!("{e}, suspend: {undo}")))?;
            return Err(e);
        }
        live.quiesced = false;
        Ok(())
    }
}

impl VmStateCodec for ReimsGpu {
    fn device_kind(&self) -> &'static str {
        "reims-graphics-pci"
    }
    fn instance_id(&self) -> String {
        self.id.clone()
    }
    fn state_version(&self) -> u32 {
        if self.timeline.is_some() { 2 } else { 1 }
    }

    fn check_save_ready(&self) -> Result<(), VmmError> {
        self.access(|live| {
            self.host.healthy()?;
            live.backend.snapshot_check()
        })
        .map_err(state)
    }

    fn quiesce(&self) -> Result<(), VmmError> {
        self.exclusive(|live| {
            self.host.healthy()?;
            if live.quiesced {
                return Err(state("GPU already quiesced"));
            }
            // No callback lock across backend drains. The backend may complete
            // work, raise MSI-X or revoke routes synchronously.
            live.quiesced = true;
            let pause = (|| {
                lock(&self.host.bars)?.suspend(&self.host)?;
                live.backend.quiesce()?;
                live.backend_quiesced = true;
                if let Some(timeline) = &self.timeline {
                    timeline.stop();
                }
                self.host.paused.store(true, Ordering::Release);
                self.host.drain_interrupts()?;
                self.host.watch.invalidate();
                self.host.flush()
            })();
            if let Err(e) = pause {
                self.resume_live(live)
                    .map_err(|resume| state(format!("{e}, resume: {resume}")))?;
                return Err(e);
            }
            Ok(())
        })
        .map_err(state)
    }

    fn resume(&self) -> Result<(), VmmError> {
        self.exclusive(|live| self.resume_live(live)).map_err(state)
    }

    fn save_to(&self, w: &mut dyn Write) -> Result<(), VmmError> {
        self.exclusive(|live| {
            if !live.backend_quiesced {
                return Err(state("GPU save requires quiesce"));
            }
            self.host.healthy()?;
            lock(&self.host.queue)?.check_idle()?;
            let pci = *lock(&live.pci)?;
            let (table, pending) = {
                let msix = lock(&self.host.msix)?;
                (msix.table, msix.pending)
            };
            for value in [live.topology(), pci.command, pci.control, pci.probes]
                .into_iter()
                .chain(pci.bars.into_iter().take(live.bar_words()))
                .chain(table)
                .chain([u32::from(pending)])
            {
                word(w, value)?;
            }
            save_region(live.region, w)?;
            if let Some(timeline) = &self.timeline {
                timeline.save(w)?;
            }
            live.backend.snapshot_save(w)?;
            lock(&self.host.queue)?.check_idle()
        })
        .map_err(state)
    }

    fn load_from(&self, version: u32, r: &mut dyn Read) -> Result<(), VmmError> {
        if version != 1 && version != self.state_version() {
            return Err(state("unsupported GPU state version"));
        }
        self.exclusive(|live| {
            if !live.backend_quiesced {
                return Err(state("GPU load requires quiesce"));
            }
            // Protect the old descriptors through EOF, reconciliation and
            // undo replay, including gaps between adapter callbacks.
            lock(&self.host.bars)?.bells.restoring = true;
            let result = self.load_quiesced(live, version, r);
            lock(&self.host.bars)?.bells.restoring = false;
            result
        })
        .map_err(state)
    }
}
