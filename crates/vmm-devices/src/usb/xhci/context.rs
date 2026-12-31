use super::{XhciController, ring::*};

#[derive(Clone, Copy, Default)]
pub(in crate::usb) struct Endpoint {
    pub words: [u32; 8],
    pub waiting: bool,
    pub nak_target: Option<u8>,
}
impl Endpoint {
    pub fn kind(self) -> u32 {
        (self.words[1] >> 3) & 7
    }
    pub fn cursor(self) -> u64 {
        u64::from(self.words[2]) | (u64::from(self.words[3]) << 32)
    }
    pub fn point(&mut self, ptr: u64) {
        self.words[2] = ptr as u32;
        self.words[3] = (ptr >> 32) as u32;
    }
    pub fn state(self) -> u32 {
        self.words[0] & 7
    }
    pub fn set_state(&mut self, state: u32) {
        self.words[0] = (self.words[0] & !7) | state;
        self.waiting = false;
        self.nak_target = None;
    }
    pub fn valid(self, dci: usize) -> bool {
        self.cursor() & 14 == 0
            && self.cursor() > 1
            && self.words[0] & 0x7c00 == 0
            && self.words[1] >> 16 != 0
            && match dci {
                1 => self.kind() == 4,
                n if n % 2 == 0 => (1..=3).contains(&self.kind()),
                _ => (5..=7).contains(&self.kind()),
            }
    }
    pub fn input(hc: &XhciController, ptr: u64, dci: usize) -> Completion<Self> {
        let mut ep = Self {
            words: input(hc, ptr, dci + 1)?,
            waiting: false,
            nak_target: None,
        };
        if !ep.valid(dci) {
            return Err(TRB_ERROR);
        }
        ep.set_state(1);
        Ok(ep)
    }
}
#[derive(Clone, Default)]
pub(in crate::usb) struct Slot {
    pub port: u8,
    pub disconnected: bool,
    pub output: u64,
    pub words: [u32; 8],
    pub eps: [Endpoint; 32],
}
impl Slot {
    pub fn state(&self) -> u32 {
        self.words[3] >> 27
    }
    pub fn save(&self, hc: &XhciController) -> Completion<()> {
        let mut bytes = [0; 1024];
        encode(&mut bytes[..32], self.words);
        for i in 1..32 {
            encode(&mut bytes[i * 32..][..32], self.eps[i].words)
        }
        hc.dma_write(self.output, &bytes).map_err(|_| BUFFER)
    }
    pub fn save_ep(&self, hc: &XhciController, dci: usize) -> Completion<()> {
        let mut bytes = [0; 32];
        encode(&mut bytes, self.eps[dci].words);
        let addr = self.output.checked_add(32 * dci as u64).ok_or(BUFFER)?;
        hc.dma_write(addr, &bytes).map_err(|_| BUFFER)
    }
}
fn encode(bytes: &mut [u8], words: [u32; 8]) {
    for (chunk, w) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        chunk.copy_from_slice(&w.to_le_bytes())
    }
}
pub(super) fn input(hc: &XhciController, ptr: u64, n: usize) -> Completion<[u32; 8]> {
    if ptr == 0 || ptr & 63 != 0 {
        return Err(TRB_ERROR);
    }
    let mut bytes = [0; 32];
    hc.dma_read(ptr.checked_add(n as u64 * 32).ok_or(BUFFER)?, &mut bytes)
        .map_err(|_| BUFFER)?;
    let mut words = [0; 8];
    for (word, b) in words.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*b);
    }
    Ok(words)
}
