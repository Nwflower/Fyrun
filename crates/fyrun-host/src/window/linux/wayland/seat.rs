use super::super::{UiInputEvent, wayland_wire::Args};
use super::{Client, REGISTRY, Request, Ui};
use std::io::{self, Write};

pub(super) struct Output {
    name: u32,
    version: u32,
    pub scale: u32,
    pub entered: bool,
}

#[derive(Default)]
pub(super) struct Scroll {
    smooth: i64,
    wheel: Option<i64>,
    residual: i64,
    stop: bool,
}

impl Scroll {
    fn finish(&mut self, ui: &Ui) {
        // Common units: 120 wheel ticks = ten surface pixels (24.8 fixed point).
        // A wheel event supplants, rather than supplements, its paired axis.
        const STEP: i64 = 120 * 2560;
        self.residual += self.wheel.take().map_or(self.smooth * 120, |w| w * 2560);
        self.smooth = 0;
        let delta = -self.residual / STEP;
        self.residual %= STEP;
        if std::mem::take(&mut self.stop) {
            self.residual = 0;
        }
        if delta != 0 {
            ui.emit(UiInputEvent::Scroll(delta.clamp(-120, 120) as i32));
        }
    }
}

impl Client {
    pub(super) fn bind(
        &mut self,
        name: u32,
        interface: &str,
        version: u32,
        id: u32,
    ) -> io::Result<()> {
        self.stream.write_all(
            &Request::new(REGISTRY, 0)
                .words(&[name])
                .string(interface)?
                .words(&[version, id])
                .encode()?,
        )
    }

    pub(super) fn bind_output(&mut self, name: u32, version: u32) -> io::Result<()> {
        let id = self.alloc()?;
        let version = version.min(3);
        self.bind(name, "wl_output", version, id)?;
        self.outputs.insert(
            id,
            Output {
                name,
                version,
                scale: 1,
                entered: false,
            },
        );
        Ok(())
    }

    pub(super) fn bind_seat(&mut self, name: u32) -> io::Result<()> {
        let id = self.alloc()?;
        self.bind(name, "wl_seat", self.seat_version, id)?;
        self.seat = Some(id);
        Ok(())
    }

    pub(super) fn remove_global(&mut self, ui: &mut Ui, name: u32) -> io::Result<()> {
        self.pending_outputs.remove(&name);
        if let Some((&id, output)) = self.outputs.iter().find(|(_, o)| o.name == name) {
            if output.version >= 3 {
                self.send(id, 0, &[])?;
            }
            self.outputs.remove(&id);
        }
        if self.globals[3] == Some(name) {
            self.capabilities(ui, 0)?;
            if let Some(id) = self.seat.take()
                && self.seat_version >= 5
            {
                self.send(id, 3, &[])?;
            }
            self.globals[3] = None;
        }
        Ok(())
    }

    fn leave_pointer(&mut self, ui: &mut Ui) {
        self.scroll = Scroll::default();
        ui.release_buttons();
    }

    pub(super) fn capabilities(&mut self, ui: &mut Ui, caps: u32) -> io::Result<()> {
        let Some(seat) = self.seat else { return Ok(()) };
        if caps & 1 == 0 {
            self.leave_pointer(ui);
            if let Some(id) = self.pointer.take()
                && self.seat_version >= 3
            {
                self.send(id, 1, &[])?;
            }
        } else if self.pointer.is_none() {
            let id = self.alloc()?;
            self.send(seat, 0, &[id])?;
            self.pointer = Some(id);
        }
        if caps & 2 == 0 {
            ui.release_keys();
            if let Some(id) = self.keyboard.take()
                && self.seat_version >= 3
            {
                self.send(id, 0, &[])?;
            }
        } else if self.keyboard.is_none() {
            let id = self.alloc()?;
            self.send(seat, 1, &[id])?;
            self.keyboard = Some(id);
        }
        Ok(())
    }

    pub(super) fn pointer_event(
        &mut self,
        ui: &mut Ui,
        op: u16,
        mut a: Args<'_>,
    ) -> io::Result<()> {
        match op {
            0 | 2 => {
                a.word()?;
                if op == 0 {
                    a.word()?;
                }
                ui.point = (a.signed()?, a.signed()?);
                ui.pointer(None);
            }
            1 => self.leave_pointer(ui),
            3 => {
                a.word()?;
                a.word()?;
                let (code, pressed) = (a.word()?, a.word()? != 0);
                if (0x110..=0x112).contains(&code) {
                    ui.pointer(Some((1 << (code - 0x110), pressed)));
                }
            }
            4 => {
                a.word()?;
                if a.word()? == 0 {
                    let value = i64::from(a.signed()?);
                    // Legacy seats have neither frame nor source. Accumulate subpixel motion.
                    self.scroll.smooth = (self.scroll.smooth + value).clamp(-1_000_000, 1_000_000);
                    if self.seat_version < 5 {
                        self.scroll.finish(ui);
                    }
                }
            }
            5 => self.scroll.finish(ui),
            7 => {
                a.word()?;
                if a.word()? == 0 {
                    self.scroll.stop = true;
                }
            }
            8 | 9 if a.word()? == 0 => {
                let ticks = i64::from(a.signed()?) * if op == 8 { 120 } else { 1 };
                let sum = self.scroll.wheel.get_or_insert(0);
                *sum = (*sum + ticks).clamp(-1_000_000, 1_000_000);
            }
            _ => {}
        }
        Ok(())
    }
}
