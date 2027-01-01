use super::{
    Host, Layout, Live, ScanoutBar,
    doorbell::Bells,
    error,
    mapping::{Mapping, Target},
    mmio::Handler,
    pci::{Pci, ROM, Targets},
};
use fyrun_core::bus::{BusRegionId, DeviceBus};
use fyrun_memory::{BarUpdate, GuestMemoryManager};
use fyrun_types::{Gpa, MappingToken, VmmError};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

struct Aperture {
    base: Gpa,
    id: BusRegionId,
    handler: Arc<Handler>,
}

impl Aperture {
    fn unregister(&self, bus: &DeviceBus) -> Result<(), VmmError> {
        bus.unregister_mmio(self.id)?;
        self.handler.active.store(false, Ordering::Release);
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Bars {
    registers: Option<Aperture>,
    pages: Option<Aperture>,
    rom: Option<Aperture>,
    region: Option<Mapping>,
    scanouts: Option<Mapping>,
    pub bells: Bells,
}

impl Bars {
    pub fn base(&self, bar: u8) -> Option<Gpa> {
        if bar == 0 {
            &self.registers
        } else {
            &self.pages
        }
        .as_ref()
        .map(|a| a.base)
    }

    pub fn token(&self, bar: ScanoutBar) -> Option<MappingToken> {
        match bar {
            ScanoutBar::Region => &self.region,
            ScanoutBar::Scanouts => &self.scanouts,
        }
        .as_ref()
        .and_then(|m| m.token)
    }

    fn move_io(
        &mut self,
        host: &Host,
        live: &Live,
        targets: &Targets,
        batch: Option<&BarUpdate<'_>>,
    ) -> Result<(), VmmError> {
        // A restore may swap apertures. Vacate every changed range first.
        for (bar, slot) in [
            (0, &mut self.registers),
            (4, &mut self.pages),
            (ROM as u8, &mut self.rom),
        ] {
            if let Some(aperture) = slot.as_ref()
                && Some(aperture.base) != targets[bar as usize]
            {
                if bar as usize != ROM {
                    self.bells.unbind(host, bar)?;
                }
                aperture.unregister(&live.bus)?;
                *slot = None;
            }
        }
        for (bar, slot, size) in [
            (0, &mut self.registers, Layout::BAR0_REGISTERS_SIZE),
            (4, &mut self.pages, Layout::BAR4_DOORBELLS_SIZE),
            (ROM as u8, &mut self.rom, live.rom.len() as u64),
        ] {
            let Some(base) = targets[bar as usize] else {
                continue;
            };
            if slot.is_some() {
                continue;
            }
            let overlaps = if let Some(batch) = batch {
                batch.overlaps(base, size)
            } else {
                live.mem
                    .host_mappings()?
                    .iter()
                    .any(|(_, g, m)| g.0 < base.0 + size && base.0 < g.0 + m.byte_len)
            };
            if overlaps {
                return Err(error("GPU MMIO overlaps mapped guest memory"));
            }
            let handler = Arc::new(Handler {
                device: live.device.clone(),
                bar,
                active: AtomicBool::new(true),
            });
            let id = live.bus.register_mmio(base, size, handler.clone())?;
            *slot = Some(Aperture { base, id, handler });
            if bar as usize != ROM {
                self.bells.bind(host, bar, base)?;
            }
        }
        Ok(())
    }

    pub fn refresh_scanouts(
        &mut self,
        host: &Host,
        live: &Live,
        pci: &Pci,
    ) -> Result<(), VmmError> {
        let enabled = pci.command & 2 != 0 && pci.bars[5] != 0 && live.backend.scanouts_open();
        if enabled != self.scanouts.as_ref().is_some_and(|m| m.token.is_some()) {
            self.reconcile(host, live, pci)?;
        }
        Ok(())
    }

    pub fn reconcile(&mut self, host: &Host, live: &Live, pci: &Pci) -> Result<(), VmmError> {
        // Pair with the BAR0 writer's fence so the writer and reconciler cannot
        // both miss the other's store. scanouts_open is only an acquire load.
        live.bar5_changing.store(true, Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
        let result = live
            .mem
            .with_bar_update(|batch| self.apply_targets(host, live, pci, batch));
        live.bar5_mapped.store(
            self.token(ScanoutBar::Scanouts).is_some(),
            Ordering::Release,
        );
        live.bar5_changing.store(false, Ordering::Release);
        result
    }

    fn apply_targets(
        &mut self,
        host: &Host,
        live: &Live,
        pci: &Pci,
        mut batch: Option<&mut BarUpdate<'_>>,
    ) -> Result<(), VmmError> {
        let mut targets = pci.targets(live)?;
        if live.scanouts.is_none() || !live.backend.scanouts_open() {
            targets[5] = None;
        }
        for (slot, index) in [(&mut self.scanouts, 5), (&mut self.region, 2)] {
            if slot
                .as_ref()
                .is_some_and(|m| Some(m.gpa) != targets[index] || m.token.is_none())
            {
                Mapping::remove(slot, host, &live.mem, Target::Bar(batch.as_deref_mut()))?;
                host.watch.invalidate_bar(index);
            }
        }
        self.move_io(host, live, &targets, batch.as_deref())?;
        for (slot, index, span) in [
            (&mut self.region, 2, Some(live.region)),
            (&mut self.scanouts, 5, live.scanouts),
        ] {
            if slot.is_none()
                && let (Some(base), Some(span)) = (targets[index], span)
            {
                if live
                    .bus
                    .snapshot()?
                    .mmio()
                    .entries()
                    .iter()
                    .any(|e| e.base.0 < base.0 + span.len && base.0 < e.base.0 + e.size)
                {
                    return Err(error("GPU memory BAR overlaps bus MMIO"));
                }
                Mapping::install(
                    slot,
                    host,
                    &live.mem,
                    &live.backend,
                    base,
                    span,
                    Target::Bar(batch.as_deref_mut()),
                )?;
                host.watch.invalidate_bar(index);
            }
        }
        Ok(())
    }

    pub fn detach(&mut self, host: &Host, bus: &DeviceBus) -> Result<(), VmmError> {
        let mut result = self.bells.clear(host);
        for slot in [&mut self.registers, &mut self.pages, &mut self.rom] {
            if let Some(aperture) = slot.take() {
                result = result.and(aperture.unregister(bus));
            }
        }
        result
    }
    pub fn retire(&mut self, host: &Host, mem: &GuestMemoryManager) -> Result<(), VmmError> {
        Mapping::remove(&mut self.scanouts, host, mem, Target::Bar(None)).and(Mapping::remove(
            &mut self.region,
            host,
            mem,
            Target::Bar(None),
        ))
    }
}
