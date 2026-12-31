//! VirtIO 1.2 §5.3. Host callbacks run without the transport lock.
mod state;

use super::*;
use std::collections::VecDeque;

pub const CONSOLE_SIZE: u64 = 1;
pub const CONSOLE_MULTIPORT: u64 = 2;
pub const CONSOLE_BUFFER: usize = 65536;
pub(super) const EVENTS: usize = 64;
pub(super) const NAME: usize = 255;
pub(super) const ADD: u16 = 1;
pub(super) const REMOVE: u16 = 2;
pub(super) const CONSOLE: u16 = 4;
pub(super) const RESIZE: u16 = 5;
pub(super) const OPEN: u16 = 6;
pub(super) const PORT_NAME: u16 = 7;

/// Accept the entire guest TX buffer or return WouldBlock without consuming bytes.
pub trait ConsoleBackend: Send + Sync {
    fn send(&self, port: u32, bytes: &[u8]) -> Result<SendOutcome>;
}

#[derive(Default)]
pub(super) struct Port {
    pub name: String,
    pub present: bool,
    pub ready: bool,
    pub guest_open: bool,
    pub blocked: bool,
    pub host_open: bool,
    pub rx: VecDeque<u8>,
}

#[derive(Default)]
pub(super) struct Console {
    pub cols: u16,
    pub rows: u16,
    pub ports: Vec<Port>,
    pub ready: bool,
    pub events: VecDeque<Vec<u8>>,
}

fn event(id: u32, kind: u16, value: bool, data: &[u8]) -> Vec<u8> {
    let mut msg = id.to_le_bytes().to_vec();
    msg.extend(kind.to_le_bytes());
    msg.extend(u16::from(value).to_le_bytes());
    msg.extend(data);
    msg
}

pub(super) fn rx_queue(id: usize) -> usize {
    if id == 0 { 0 } else { 2 + 2 * id }
}

impl Console {
    pub fn config(&self) -> Vec<u8> {
        let mut bytes = self.cols.to_le_bytes().to_vec();
        bytes.extend(self.rows.to_le_bytes());
        bytes.extend((self.ports.len() as u32).to_le_bytes());
        bytes.extend([0; 4]);
        bytes
    }
    pub fn reset(&mut self) {
        self.ready = false;
        self.events.clear();
        for p in &mut self.ports {
            p.ready = false;
            p.guest_open = false;
            p.blocked = false;
        }
    }
    fn control(&mut self, input: &[u8]) -> Result<bool> {
        if input.len() != 8 || le16(&input[6..]) > 1 {
            return Err(fault("invalid console control message"));
        }
        let id = le32(input);
        let value = le16(&input[6..]) != 0;
        let kind = le16(&input[4..]);
        if kind == 0 {
            if value && !self.ready {
                self.ready = true;
                for (i, p) in self.ports.iter().enumerate() {
                    if p.present {
                        self.events.push_back(event(i as u32, ADD, false, &[]));
                    }
                }
            }
            return Ok(true);
        }
        let Some(p) = self
            .ports
            .get_mut(id as usize)
            .filter(|p| p.present && self.ready)
        else {
            // PORT_READY or OPEN can race host removal.
            return Ok(true);
        };
        match kind {
            3 if value && !p.ready => {
                if self.events.len() + 2 > EVENTS {
                    return Ok(false);
                }
                p.ready = true;
                if id == 0 {
                    self.events.push_back(event(id, CONSOLE, true, &[]));
                } else {
                    self.events
                        .push_back(event(id, PORT_NAME, false, p.name.as_bytes()));
                }
                self.events.push_back(event(id, OPEN, p.host_open, &[]));
            }
            3 => {}
            OPEN if p.ready => p.guest_open = value,
            _ => return Err(fault("unexpected console control event")),
        }
        Ok(true)
    }
    // The worker commits the front only after scatter and used-ring publication.
    pub fn consume(&mut self, i: usize, len: usize) {
        if len == 0 {
            return;
        }
        if i == 2 {
            self.events.pop_front();
        } else {
            self.ports[i.saturating_sub(2) / 2].rx.drain(..len);
        }
    }
    fn can_change(&self) -> Result<()> {
        if self.events.len() == EVENTS {
            return Err(fault("console control queue full"));
        }
        Ok(())
    }
}

impl VirtioPci {
    pub fn console(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: Arc<dyn ConsoleBackend>,
        max_ports: u8,
        cols: u16,
        rows: u16,
    ) -> Result<Self> {
        if !(1..=8).contains(&max_ports) || cols == 0 || rows == 0 {
            return Err(fault("invalid console dimensions or port count"));
        }
        let mut c = Console {
            cols,
            rows,
            ..Console::default()
        };
        c.ports.resize_with(max_ports as usize, Port::default);
        c.ports[0].present = true;
        c.ports[0].host_open = true;
        Ok(Self::new(
            mem,
            sink,
            gsi,
            Backend::Console(backend, max_ports),
            Media {
                console: c,
                ..Media::default()
            },
            2 + 2 * max_ports as usize,
        ))
    }

    fn console_lock(&self) -> Result<MutexGuard<'_, State>> {
        let s = self.lock()?;
        if s.paused || s.resetting || !matches!(self.backend, Backend::Console(..)) {
            return Err(fault("console unavailable"));
        }
        Ok(s)
    }

    pub fn console_add_port(&self, id: u32, name: &str) -> Result<()> {
        let mut s = self.console_lock()?;
        let c = &mut s.media.console;
        c.can_change()?;
        if name.is_empty()
            || name.len() > NAME
            || name.contains('\0')
            || c.ports.iter().any(|p| p.name == name)
        {
            return Err(fault("invalid console port name"));
        }
        let p = c
            .ports
            .get_mut(id as usize)
            .filter(|p| !p.present)
            .ok_or_else(|| fault("invalid console port"))?;
        p.present = true;
        p.host_open = true;
        p.name = name.to_owned();
        if c.ready {
            c.events.push_back(event(id, ADD, false, &[]));
        }
        drop(s);
        self.notify(2)
    }
    pub fn console_remove_port(&self, id: u32) -> Result<()> {
        let mut s = self.console_lock()?;
        if id == 0 || s.busy {
            return Err(fault("console port busy"));
        }
        let c = &mut s.media.console;
        c.can_change()?;
        let p = c
            .ports
            .get_mut(id as usize)
            .filter(|p| p.present && p.rx.is_empty() && !p.blocked)
            .ok_or_else(|| fault("absent port or outstanding console data"))?;
        *p = Port::default();
        if c.ready {
            c.events.push_back(event(id, REMOVE, false, &[]));
        }
        drop(s);
        self.notify(2)
    }
    pub fn console_set_open(&self, id: u32, open: bool) -> Result<()> {
        let mut s = self.console_lock()?;
        let c = &mut s.media.console;
        c.can_change()?;
        let p = c
            .ports
            .get_mut(id as usize)
            .filter(|p| p.present)
            .ok_or_else(|| fault("absent console port"))?;
        if p.ready && p.host_open != open {
            c.events.push_back(event(id, OPEN, open, &[]));
        }
        p.host_open = open;
        drop(s);
        self.poll()
    }
    pub fn console_resize(&self, cols: u16, rows: u16) -> Result<()> {
        let mut s = self.console_lock()?;
        if cols == 0 || rows == 0 {
            return Err(fault("invalid console size"));
        }
        let c = &mut s.media.console;
        if c.ports[0].ready {
            c.can_change()?;
            c.events.push_back(event(
                0,
                RESIZE,
                false,
                &[cols.to_le_bytes(), rows.to_le_bytes()].concat(),
            ));
        }
        c.cols = cols;
        c.rows = rows;
        if s.regs.features & CONSOLE_SIZE != 0 {
            s.regs.changed();
        }
        drop(s);
        self.notify(2)?;
        self.deliver()
    }

    /// Enqueue a prefix, then service posted guest buffers. Retain the
    /// suffix on a short count. A full FIFO returns zero.
    pub fn console_write(&self, id: u32, bytes: &[u8]) -> Result<usize> {
        let mut s = self.console_lock()?;
        let p = s
            .media
            .console
            .ports
            .get_mut(id as usize)
            .filter(|p| p.present && p.host_open)
            .ok_or_else(|| fault("closed console port"))?;
        let n = bytes.len().min(CONSOLE_BUFFER - p.rx.len());
        p.rx.extend(&bytes[..n]);
        drop(s);
        self.notify(rx_queue(id as usize) as u16)?;
        Ok(n)
    }

    pub(super) fn console_batch(
        &self,
        b: &dyn ConsoleBackend,
        d: &Dma,
        i: usize,
        chain: Chain,
    ) -> Result<Batch> {
        let multi = d.features & CONSOLE_MULTIPORT != 0;
        if !multi && i > 1 {
            return Ok(vec![]);
        }
        let tx = i % 2 == 1;
        if (tx && chain.capacity != 0) || (!tx && (chain.readable || chain.capacity == 0)) {
            return Err(fault("invalid console buffer direction"));
        }
        let mut s = self.lock()?;
        if s.epoch != d.epoch {
            return Ok(vec![]);
        }
        let c = &mut s.media.console;
        let bytes = if i == 2 {
            let Some(e) = c.events.front() else {
                return Ok(vec![]);
            };
            if e.len() > chain.capacity {
                return Err(fault("short console control RX"));
            }
            e.clone()
        } else if i == 3 {
            if !c.control(&chain.input)? {
                return Ok(vec![]);
            }
            vec![]
        } else {
            let id = i.saturating_sub(2) / 2;
            let p = &c.ports[id];
            if !p.present || !p.host_open || (multi && !p.ready) {
                return Ok(vec![]);
            }
            if tx {
                drop(s);
                let blocked = b.send(id as u32, &chain.input)? == SendOutcome::WouldBlock;
                self.lock()?.media.console.ports[id].blocked = blocked;
                if blocked {
                    return Ok(vec![]);
                }
                vec![]
            } else {
                if p.rx.is_empty() || (multi && !p.guest_open) {
                    return Ok(vec![]);
                }
                p.rx.iter().take(chain.capacity).copied().collect()
            }
        };
        Ok(vec![(chain, bytes)])
    }
}
