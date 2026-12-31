use super::*;
use std::collections::VecDeque;
use std::sync::Weak;
use vmstate::{Decoder, invalid};

pub const TABLET_ABS_MAX: u32 = 32767;
const MAX_REPORTS: usize = 256;
const LEFT: u16 = 0x110;
const RIGHT: u16 = 0x111;
const MIDDLE: u16 = 0x112;
const TOUCH: u16 = 0x14a;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VirtioInput {
    Keyboard,
    Tablet,
}
#[derive(Clone)]
pub struct VirtioInputInjector(Weak<VirtioPci>);
type Event = [u8; 8];
fn event(kind: u16, code: u16, value: u32) -> Event {
    let mut b = [0; 8];
    b[..2].copy_from_slice(&kind.to_le_bytes());
    b[2..4].copy_from_slice(&code.to_le_bytes());
    b[4..].copy_from_slice(&value.to_le_bytes());
    b
}

#[derive(Default)]
pub(super) struct InputState {
    selectors: [u8; 2],
    buttons: u8,
    leds: u8,
    reports: VecDeque<Arc<Vec<Event>>>,
}

impl InputState {
    pub fn select(&mut self, i: usize, data: &[u8]) {
        for (slot, b) in self.selectors.iter_mut().skip(i).zip(data) {
            *slot = *b;
        }
    }
    pub fn config(&self, kind: VirtioInput) -> Vec<u8> {
        use VirtioInput::*;
        let [select, sub] = self.selectors;
        let payload = match (select, kind, sub) {
            (1, Keyboard, _) => b"Reims VirtIO Keyboard".to_vec(),
            (1, Tablet, _) => b"Reims VirtIO Tablet".to_vec(),
            (2, Keyboard, _) => b"reims-kbd-0".to_vec(),
            (2, Tablet, _) => b"reims-tablet-0".to_vec(),
            (3, _, _) => vec![6, 0, 0xf4, 0x1a, 1 + u8::from(kind == Tablet), 0, 1, 0],
            (0x10, Tablet, _) => vec![2],
            (0x11, Keyboard, 1) => {
                let mut b = vec![255; 32];
                b[0] = 254;
                b[31] = 1;
                b
            }
            (0x11, Keyboard, 17) => vec![0x1f],
            (0x11, Tablet, 1) => {
                let mut b = vec![0; 44];
                for code in [LEFT, RIGHT, MIDDLE, TOUCH] {
                    b[code as usize / 8] |= 1 << (code % 8);
                }
                b
            }
            (0x11, Tablet, 2) => vec![0, 1],
            (0x11, Tablet, 3) => vec![3],
            (0x12, Tablet, 0 | 1) => {
                let mut b = vec![0; 20];
                b[4..8].copy_from_slice(&TABLET_ABS_MAX.to_le_bytes());
                b
            }
            _ => vec![],
        };
        let mut cfg = vec![0; 136];
        cfg[..3].copy_from_slice(&[select, sub, payload.len() as u8]);
        cfg[8..8 + payload.len()].copy_from_slice(&payload);
        cfg
    }
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend(self.selectors);
        out.extend([self.buttons, self.leds]);
        out.extend((self.reports.len() as u16).to_le_bytes());
        for report in &self.reports {
            out.push(report.len() as u8);
            out.extend(report.as_flattened());
        }
    }
    pub fn decode(d: &mut Decoder, kind: VirtioInput) -> Result<Self> {
        let mut state = Self {
            selectors: d.take()?,
            buttons: d.byte()?,
            leds: d.byte()?,
            ..Self::default()
        };
        let n = d.word()? as usize;
        if n > MAX_REPORTS
            || state.buttons > 7
            || state.leds > 31
            || (kind == VirtioInput::Keyboard && state.buttons != 0)
            || (kind == VirtioInput::Tablet && state.leds != 0)
        {
            return Err(invalid());
        }
        for _ in 0..n {
            let len = d.byte()?;
            if !(2..=7).contains(&len) {
                return Err(invalid());
            }
            let report = (0..len).map(|_| d.take()).collect::<Result<Vec<Event>>>()?;
            if !valid_report(kind, &report) {
                return Err(invalid());
            }
            state.reports.push_back(Arc::new(report));
        }
        Ok(state)
    }
}
fn valid_report(kind: VirtioInput, report: &[Event]) -> bool {
    let Some((&[0, 0, 0, 0, 0, 0, 0, 0], body)) = report.split_last() else {
        return false;
    };
    let key = |e: &Event| le16(e) == 1 && le32(&e[4..]) <= 1;
    match (kind, body) {
        (VirtioInput::Keyboard, [e]) => key(e) && (1..=248).contains(&le16(&e[2..])),
        (VirtioInput::Tablet, [e]) => le32(e) == 0x80002 && le32(&e[4..]) != 0,
        (VirtioInput::Tablet, [x, y, keys @ ..]) => {
            le32(x) == 3
                && le32(y) == 0x10003
                && le32(&x[4..]) <= TABLET_ABS_MAX
                && le32(&y[4..]) <= TABLET_ABS_MAX
                && keys
                    .iter()
                    .all(|e| key(e) && matches!(le16(&e[2..]), LEFT | RIGHT | MIDDLE | TOUCH))
        }
        _ => false,
    }
}

impl VirtioInputInjector {
    fn push(&self, kind: VirtioInput, make: impl FnOnce(&mut u8) -> Vec<Event>) -> Result<()> {
        let d = self.0.upgrade().ok_or_else(|| fault("input detached"))?;
        if !matches!(d.backend, Backend::Input(k) if k == kind) {
            return Err(fault("input profile mismatch"));
        }
        let mut s = d.lock()?;
        if s.paused || s.resetting {
            return Err(fault("input suspended"));
        }
        let input = &mut s.media.input;
        let mut report = make(&mut input.buttons);
        report.push([0; 8]);
        if input.reports.len() == MAX_REPORTS {
            input.reports.pop_front();
        }
        input.reports.push_back(Arc::new(report));
        drop(s);
        d.notify(0)
    }
    pub fn send_key(&self, code: u16, pressed: bool) -> Result<()> {
        if !(1..=248).contains(&code) {
            return Err(fault("unsupported key"));
        }
        self.push(VirtioInput::Keyboard, |_| {
            vec![event(1, code, pressed.into())]
        })
    }
    pub fn send_scroll(&self, delta: i32) -> Result<()> {
        if delta == 0 {
            return Ok(());
        }
        self.push(VirtioInput::Tablet, |_| vec![event(2, 8, delta as u32)])
    }
    pub fn send_pointer(&self, x: u32, y: u32, buttons: u8) -> Result<()> {
        self.push(VirtioInput::Tablet, |prev| {
            let mut r = vec![
                event(3, 0, x.min(TABLET_ABS_MAX)),
                event(3, 1, y.min(TABLET_ABS_MAX)),
            ];
            for (bit, code) in [(1, TOUCH), (1, LEFT), (2, RIGHT), (4, MIDDLE)] {
                if (*prev ^ buttons) & bit != 0 {
                    r.push(event(1, code, u32::from(buttons & bit != 0)));
                }
            }
            *prev = buttons & 7;
            r
        })
    }
}

impl VirtioPci {
    pub fn input(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        kind: VirtioInput,
    ) -> Self {
        Self::new(mem, sink, gsi, Backend::Input(kind), Media::default(), 2)
    }
    pub fn injector(self: &Arc<Self>) -> VirtioInputInjector {
        VirtioInputInjector(Arc::downgrade(self))
    }
    pub fn input_leds(&self) -> Result<u8> {
        Ok(self.lock()?.media.input.leds)
    }
    pub(super) fn input_batch(
        &self,
        kind: VirtioInput,
        d: &Dma,
        i: usize,
        q: &Queue,
        chain: Chain,
    ) -> Result<Batch> {
        if i == 1 {
            if chain.capacity != 0 || chain.input.is_empty() || !chain.input.len().is_multiple_of(8)
            {
                return Err(fault("invalid input status"));
            }
            let mut s = self.lock()?;
            for e in chain.input.as_chunks::<8>().0 {
                let code = le16(&e[2..]);
                if kind == VirtioInput::Keyboard && le16(e) == 17 && code < 5 {
                    let bit = 1 << code;
                    if le32(&e[4..]) != 0 {
                        s.media.input.leds |= bit;
                    } else {
                        s.media.input.leds &= !bit;
                    }
                }
            }
            return Ok(vec![(chain, vec![])]);
        }
        let Some(report) = self.lock()?.media.input.reports.front().cloned() else {
            return Ok(vec![]);
        };
        let mut batch = Vec::with_capacity(report.len());
        let mut first = Some(chain);
        for (j, e) in report.iter().enumerate() {
            let c = if let Some(c) = first.take() {
                c
            } else if let Some(c) = q.peek(d, j as u16)? {
                c
            } else {
                return Ok(vec![]);
            };
            if c.readable || c.capacity < 8 {
                return Err(fault("short input buffer"));
            }
            batch.push((c, e.to_vec()));
        }
        // Overflow during DMA may already have evicted this report.
        let mut s = self.lock()?;
        let reports = &mut s.media.input.reports;
        if reports.front().is_some_and(|r| Arc::ptr_eq(r, &report)) {
            reports.pop_front();
            Ok(batch)
        } else {
            Ok(vec![])
        }
    }
}
