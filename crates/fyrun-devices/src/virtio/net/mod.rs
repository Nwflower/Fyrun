mod backend;
pub(super) mod trace;

pub use fyrun_types::backend::{NetBackend, SendOutcome, TcpSegmentation, TxFrame, TxOffload};

use super::*;
use std::collections::VecDeque;

const CSUM: u64 = 1;
pub(super) const GUEST_CSUM: u64 = 1 << 1;
pub(super) const CTRL_GUEST_OFFLOADS: u64 = 1 << 2;
const HOST_TSO4: u64 = 1 << 11;
const HOST_TSO6: u64 = 1 << 12;
pub(super) const TSO: u64 = HOST_TSO4 | HOST_TSO6;
const BATCH: usize = 32;
const MAC: u64 = 1 << 5;
const MRG_RXBUF: u64 = 1 << 15;
const STATUS: u64 = 1 << 16;
const CTRL_VQ: u64 = 1 << 17;
const CTRL_RX: u64 = 1 << 18;
const CTRL_MAC_ADDR: u64 = 1 << 23;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetProfile {
    #[default]
    Standard,
    Vmapple,
}
impl NetProfile {
    pub(super) fn features(self) -> u64 {
        match self {
            Self::Standard => FEATURES,
            Self::Vmapple => FEATURES & !(CTRL_VQ | CTRL_RX | CTRL_MAC_ADDR | CTRL_GUEST_OFFLOADS),
        }
    }
}
const FEATURES: u64 = MAC
    | MRG_RXBUF
    | STATUS
    | CTRL_VQ
    | CTRL_RX
    | CTRL_MAC_ADDR
    | CSUM
    | GUEST_CSUM
    | CTRL_GUEST_OFFLOADS
    | TSO;
pub(super) const MAX_FRAME: usize = 65535;
pub(super) const MAX_GSO_FRAME: usize = MAX_FRAME + 128;
pub(super) fn valid(f: u64) -> bool {
    (f & (CTRL_RX | CTRL_MAC_ADDR | CTRL_GUEST_OFFLOADS) == 0 || f & CTRL_VQ != 0)
        && (f & TSO == 0 || f & CSUM != 0)
}

#[derive(Clone)]
pub(super) struct Network {
    pub mac: [u8; 6],
    pub link: bool,
    pub promisc: bool,
    pub allmulti: bool,
    pub filters: Vec<[u8; 6]>,
    pub pending: Option<Vec<u8>>,
    pub guest_csum_disabled: bool,
    pub tx_offset: u32,
}
impl Default for Network {
    fn default() -> Self {
        Self {
            mac: [0; 6],
            link: false,
            promisc: true,
            allmulti: false,
            filters: vec![],
            pending: None,
            guest_csum_disabled: false,
            tx_offset: 0,
        }
    }
}
impl Network {
    pub fn process(
        &mut self,
        b: &dyn NetBackend,
        d: &Dma,
        i: usize,
        q: &Queue,
        c: Chain,
    ) -> Result<Batch> {
        match i {
            0 => self.receive(b, d, q, c),
            1 => self.transmit(b, d, q, c),
            2 if d.features & CTRL_VQ != 0 && c.capacity >= 1 => {
                let ok = self.control(b, d.features, &c.input);
                if c.input.starts_with(&[1, 1]) {
                    trace::event(format_args!(
                        "CTRL_MAC_ADDR accepted={ok} mac={:02x?}",
                        self.mac
                    ));
                }
                Ok(vec![(c, vec![u8::from(!ok)])])
            }
            _ => Err(fault("invalid net control queue")),
        }
    }
    fn control(&mut self, b: &dyn NetBackend, f: u64, input: &[u8]) -> bool {
        match input {
            [5, 0, mask @ ..] if mask.len() == 8 && f & CTRL_GUEST_OFFLOADS != 0 => {
                let requested = le64(mask);
                if requested & !(f & GUEST_CSUM) != 0 {
                    return false;
                }
                self.guest_csum_disabled = requested == 0 && f & GUEST_CSUM != 0;
                true
            }
            [0, cmd @ 0..=1, value @ 0..=1] if f & CTRL_RX != 0 => {
                if *cmd == 0 {
                    self.promisc = *value != 0
                } else {
                    self.allmulti = *value != 0
                }
                true
            }
            [1, 1, addr @ ..] if f & CTRL_MAC_ADDR != 0 && addr.len() == 6 => {
                let mut mac = [0; 6];
                mac.copy_from_slice(addr);
                if mac[0] & 1 != 0 || mac == [0; 6] || b.set_mac(mac).is_err() {
                    return false;
                }
                self.mac = mac;
                true
            }
            [1, 0, tables @ ..] if f & CTRL_RX != 0 => {
                let mut tables = tables;
                let mut filters = vec![];
                for _ in 0..2 {
                    if tables.len() < 4 {
                        return false;
                    }
                    let n = le32(tables) as usize;
                    tables = &tables[4..];
                    if n > 256 || tables.len() < 6 * n {
                        return false;
                    }
                    filters.extend_from_slice(tables[..6 * n].as_chunks::<6>().0);
                    tables = &tables[6 * n..];
                }
                if !tables.is_empty() {
                    return false;
                }
                self.filters = filters;
                true
            }
            _ => false,
        }
    }
    fn transmit(&mut self, b: &dyn NetBackend, d: &Dma, q: &Queue, mut c: Chain) -> Result<Batch> {
        let mut batch = Vec::new();
        let mut metadata = Vec::new();
        loop {
            d.check()?;
            if let Some(frame) = c.input.get(12..) {
                trace::packet(frame, Some(&c.input[..12]));
            }
            let mut offload = parse_tx(&c, d.features)?;
            if self.tx_offset != 0 && offload.and_then(|o| o.tcp).is_none() {
                return Err(fault("TSO descriptor changed during retry"));
            }
            if let Some(op) = offload
                && (self.tx_offset != 0 || !b.supports_tx_offload(op))
            {
                let bytes = &mut c.input[12..];
                if let Some(tcp) = op.tcp {
                    if !batch.is_empty() {
                        break; // Publish the prefix before attempting a segmented head.
                    }
                    if backend::transmit(tcp, b, d, bytes, op.checksum_start, &mut self.tx_offset)?
                    {
                        batch.push((c, vec![]));
                    }
                    return Ok(batch);
                }
                backend::complete_checksum(bytes, op);
                offload = None;
            }
            batch.push((c, vec![]));
            metadata.push(offload);
            if batch.len() == BATCH {
                break;
            }
            let Some(next) = q.peek(d, batch.len() as u16)? else {
                break;
            };
            c = next;
        }
        let frames: Vec<_> = batch
            .iter()
            .zip(metadata)
            .map(|((c, _), offload)| TxFrame {
                bytes: &c.input[12..],
                offload,
            })
            .collect();
        d.check()?;
        let sent = b.send_batch(&frames)?;
        if sent > batch.len() {
            return Err(fault("excessive TX completion count"));
        }
        batch.truncate(sent);
        Ok(batch)
    }

    fn receive(&mut self, b: &dyn NetBackend, d: &Dma, q: &Queue, first: Chain) -> Result<Batch> {
        check_rx(&first, true)?;
        let mut heads = VecDeque::from([first]);
        let mut batch = Vec::new();
        let pending = self.pending.take();
        let mut deliver = |mut frame: Vec<u8>, verified: bool| -> Result<bool> {
            d.check()?;
            if !(14..=MAX_FRAME).contains(&frame.len()) {
                return Ok(true);
            }
            let dst = &frame[..6];
            trace::packet(&frame, None);
            if !self.promisc
                && dst != self.mac
                && dst != [255; 6]
                && !(self.allmulti && dst[0] & 1 != 0)
                && !self.filters.iter().any(|a| a == dst)
            {
                return Ok(true);
            }
            let mut space = 0;
            let mut count = 0;
            while space < 12 + frame.len() {
                if count > 0 && (d.features & MRG_RXBUF == 0 || count == usize::from(q.size)) {
                    return Ok(true); // Cannot fit even in an entire ring.
                }
                if count == heads.len() {
                    let Some(next) = q.peek(d, (batch.len() + count) as u16)? else {
                        self.pending = Some(frame);
                        return Ok(false);
                    };
                    heads.push_back(next);
                }
                let c = &heads[count];
                check_rx(c, count == 0)?;
                space += c.capacity;
                count += 1;
            }
            // Retain ownership on the common one-head path. A merged packet
            // needs one output Vec per used entry, split from the tail once.
            let len = frame.len();
            frame.resize(len + 12, 0);
            frame.copy_within(..len, 12);
            frame[..12].fill(0);
            if verified && !self.guest_csum_disabled && d.features & GUEST_CSUM != 0 {
                frame[0] = 2; // DATA_VALID
            }
            frame[10..12].copy_from_slice(&(count as u16).to_le_bytes());
            let base = batch.len();
            for c in heads.drain(..count).rev() {
                space -= c.capacity;
                let bytes = if space == 0 {
                    std::mem::take(&mut frame)
                } else {
                    frame.split_off(space)
                };
                batch.push((c, bytes));
            }
            batch[base..].reverse();
            if batch.len() >= BATCH {
                return Ok(false);
            }
            if heads.is_empty() {
                let Some(next) = q.peek(d, batch.len() as u16)? else {
                    return Ok(false);
                };
                heads.push_back(next);
            }
            Ok(true)
        };
        if let Some(frame) = pending
            && !deliver(frame, false)?
        {
            return Ok(batch);
        }
        b.receive_batch(64, &mut deliver)?;
        Ok(batch)
    }
}

fn check_rx(c: &Chain, first: bool) -> Result<()> {
    if c.readable || c.capacity == 0 || first && c.capacity < 12 {
        return Err(fault("invalid RX descriptor"));
    }
    Ok(())
}

fn parse_tx(c: &Chain, features: u64) -> Result<Option<TxOffload>> {
    let h = &c.input;
    if c.capacity != 0
        || !(26..=MAX_GSO_FRAME + 12).contains(&h.len())
        || (h[1] == 0 && h.len() > MAX_FRAME + 12)
        || le16(&h[10..]) != 0
        || h[0] & 6 != 0
    {
        return Err(fault("invalid Ethernet TX"));
    }
    let frame = &h[12..];
    let hint = usize::from(le16(&h[2..]));
    if hint > frame.len() {
        return Err(fault("invalid TX header length"));
    }
    // Unrecognized flags are ignored per VirtIO 1.2 搂5.1.6.2.2.
    if h[0] & 1 == 0 {
        return if h[1] == 0 {
            Ok(None)
        } else {
            Err(fault("TSO requires NEEDS_CSUM"))
        };
    }
    let start = usize::from(le16(&h[6..]));
    let offset = usize::from(le16(&h[8..]));
    if features & CSUM == 0 || start + offset + 2 > frame.len() {
        return Err(fault("invalid TX checksum"));
    }
    let tcp = match h[1] {
        0 => None,
        1 | 4
            if offset == 16 && features & (if h[1] == 1 { HOST_TSO4 } else { HOST_TSO6 }) != 0 =>
        {
            Some(backend::parse(
                frame,
                start,
                h[1] == 4,
                usize::from(le16(&h[4..])),
            )?)
        }
        _ => return Err(fault("invalid TX segmentation")),
    };
    Ok(Some(TxOffload {
        checksum_start: start,
        checksum_offset: offset,
        tcp,
    }))
}
