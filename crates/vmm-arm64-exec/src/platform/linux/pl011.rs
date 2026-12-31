//! ARM PrimeCell PL011 UART with TX capture, RX FIFO, and level-triggered SPI interrupt.
use crate::gic::GicV3;
use crate::gic::snapshot::{Reader, Writer};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use vmm_contracts::{
    BusAccessResult, GicV3InterruptSink, GicV3IrqKind, MmioHandler, VmStateCodec, VmmError,
};

pub const PL011_SIZE: u64 = 0x1000;
pub const UART_SPI_INTID: u32 = 33;
const TX_CAP: usize = 64 * 1024;
const HOST_RX_CAP: usize = 64 * 1024;
const FIFO_DEPTH: usize = 16;

/// Lossless TX byte sink (invoked without PL011 locks held).
pub type Pl011TxSink = Arc<dyn Fn(&[u8]) -> Result<(), VmmError> + Send + Sync>;

const ID_ARM: [u32; 8] = [0x11, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

#[derive(Default)]
struct UartState {
    cr: u32,
    lcr: u32,
    ibrd: u32,
    fbrd: u32,
    ilpr: u32,
    ifl: u32,
    imsc: u32,
    dmacr: u32,
    rsr: u32,
    ris_extra: u32,
    rx_irq_pending: bool,
    rx: VecDeque<u8>,
    // Host-side line backlog. Only rx is guest-visible hardware FIFO state.
    pending: VecDeque<u8>,
    tx_log: Vec<u8>,
}

pub struct Pl011 {
    state: Mutex<UartState>,
    tx_sink: Mutex<Option<Pl011TxSink>>,
    gic: Arc<GicV3>,
    spi_intid: u32,
}

impl Pl011 {
    pub fn new(gic: Arc<GicV3>, spi_intid: u32) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(UartState::default()),
            tx_sink: Mutex::new(None),
            gic,
            spi_intid,
        })
    }

    /// Attaches or clears the lossless TX sink (invoked outside all PL011 locks).
    pub fn set_tx_sink(&self, sink: Option<Pl011TxSink>) -> Result<(), VmmError> {
        *self
            .tx_sink
            .lock()
            .map_err(|_| VmmError::Device("PL011 sink lock poisoned".into()))? = sink;
        Ok(())
    }

    fn lock(&self) -> Result<MutexGuard<'_, UartState>, VmmError> {
        self.state
            .lock()
            .map_err(|_| VmmError::Device("PL011 lock poisoned".into()))
    }

    fn depth(st: &UartState) -> usize {
        if st.lcr & (1 << 4) != 0 {
            FIFO_DEPTH
        } else {
            1
        }
    }

    fn refill(st: &mut UartState) {
        while st.rx.len() < Self::depth(st) {
            let Some(byte) = st.pending.pop_front() else {
                break;
            };
            st.rx.push_back(byte);
            st.rx_irq_pending = true;
        }
    }

    fn flags(st: &UartState) -> u32 {
        let mut fr = 0x80u32; // TXFE
        if st.rx.len() >= Self::depth(st) {
            fr |= 0x40; // RXFF
        }
        if st.rx.is_empty() {
            fr |= 0x10; // RXFE
        }
        if st.cr & (1 << 13) != 0 {
            fr |= 0x100; // RI
        }
        if st.cr & (1 << 12) != 0 {
            fr |= 0x04; // DCD
        }
        if st.cr & (1 << 11) != 0 {
            fr |= 0x01; // CTS
        }
        if st.cr & (1 << 10) != 0 {
            fr |= 0x02; // DSR
        }
        fr
    }

    fn ris(st: &UartState) -> u32 {
        let mut value = st.ris_extra;
        if st.rx_irq_pending && !st.rx.is_empty() {
            value |= 1 << 4;
        }
        value
    }

    fn update_irq(&self, st: &UartState) -> Result<(), VmmError> {
        let level = Self::ris(st) & st.imsc != 0;
        self.gic
            .set_irq(GicV3IrqKind::Spi, self.spi_intid, None, level)
    }

    fn read32(&self, st: &mut UartState, offset: u32) -> u32 {
        match offset >> 2 {
            0 => {
                let byte = st.rx.pop_front().unwrap_or(0);
                Self::refill(st);
                if st.rx.is_empty() {
                    st.rx_irq_pending = false;
                }
                u32::from(byte)
            }
            1 => st.rsr,
            6 => Self::flags(st),
            8 => st.ilpr,
            9 => st.ibrd,
            10 => st.fbrd,
            11 => st.lcr,
            12 => st.cr,
            13 => st.ifl,
            14 => st.imsc,
            15 => Self::ris(st),
            16 => Self::ris(st) & st.imsc,
            18 => st.dmacr,
            index @ 0x3F8..=0x3FF => ID_ARM[(index - 0x3F8) as usize],
            _ => 0,
        }
    }

    fn write32(
        &self,
        st: &mut UartState,
        offset: u32,
        value: u32,
        has_sink: bool,
    ) -> Result<Option<u8>, VmmError> {
        let mut tx_byte = None;
        match offset >> 2 {
            0 => {
                let byte = (value & 0xff) as u8;
                if st.cr & (1 << 7) != 0 {
                    if st.rx.len() >= Self::depth(st) {
                        st.rsr |= 1 << 3; // overrun
                    } else {
                        st.rx.push_back(byte);
                        st.rx_irq_pending = true;
                    }
                } else if has_sink {
                    tx_byte = Some(byte);
                } else if st.tx_log.len() < TX_CAP {
                    st.tx_log.push(byte);
                }
            }
            1 => st.rsr = 0,
            6 => {}
            8 => st.ilpr = value,
            9 => st.ibrd = value & 0xffff,
            10 => st.fbrd = value & 0x3f,
            11 => {
                if (st.lcr ^ value) & (1 << 4) != 0 {
                    st.rx.clear();
                    st.rx_irq_pending = false;
                }
                st.lcr = value;
                Self::refill(st);
            }
            12 => st.cr = value,
            13 => st.ifl = value,
            14 => st.imsc = value,
            17 => {
                st.ris_extra &= !value;
                if value & (1 << 4) != 0 {
                    st.rx_irq_pending = false;
                }
            }
            18 => st.dmacr = value,
            _ => {}
        }
        self.update_irq(st)?;
        Ok(tx_byte)
    }

    pub fn receive_byte(&self, byte: u8) -> Result<(), VmmError> {
        let mut st = self.lock()?;
        if st.rx.len() >= Self::depth(&st) {
            return Err(VmmError::Device("PL011 RX FIFO full".into()));
        }
        st.rx.push_back(byte);
        st.rx_irq_pending = true;
        self.update_irq(&st)
    }

    /// An RPC must never report failure after injecting only a prefix.
    pub fn push_rx_bytes(&self, bytes: &[u8]) -> Result<(), VmmError> {
        let mut st = self.lock()?;
        if bytes.len() > HOST_RX_CAP.saturating_sub(st.pending.len() + st.rx.len()) {
            return Err(VmmError::Device("PL011 host RX queue full".into()));
        }
        st.pending.extend(bytes);
        Self::refill(&mut st);
        self.update_irq(&st)
    }

    pub fn receive_bytes(&self, bytes: &[u8]) -> Result<(), VmmError> {
        for &byte in bytes {
            self.receive_byte(byte)?;
        }
        Ok(())
    }

    pub fn tx_bytes(&self) -> Result<Vec<u8>, VmmError> {
        Ok(self.lock()?.tx_log.clone())
    }

    /// Atomically drains and returns all buffered TX bytes, freeing buffer capacity.
    pub fn drain_tx(&self) -> Result<Vec<u8>, VmmError> {
        Ok(std::mem::take(&mut self.lock()?.tx_log))
    }

    pub fn clear_tx(&self) -> Result<(), VmmError> {
        self.lock()?.tx_log.clear();
        Ok(())
    }
}

impl MmioHandler for Pl011 {
    fn mmio_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        let len = data.len();
        if !matches!(len, 1 | 2 | 4)
            || offset
                .checked_add(len as u64)
                .is_none_or(|end| end > PL011_SIZE)
            || !offset.is_multiple_of(len as u64)
        {
            return BusAccessResult::Fault;
        }
        let Ok(mut st) = self.lock() else {
            return BusAccessResult::Fault;
        };
        let reg = (offset & !3) as u32;
        let value = self.read32(&mut st, reg);
        if reg == 0 && self.update_irq(&st).is_err() {
            return BusAccessResult::Fault;
        }
        let shift = (offset & 3) * 8;
        data.copy_from_slice(&(value >> shift).to_le_bytes()[..len]);
        BusAccessResult::Handled
    }

    fn mmio_write(&self, offset: u64, data: &[u8]) -> BusAccessResult {
        let len = data.len();
        if !matches!(len, 1 | 2 | 4)
            || offset
                .checked_add(len as u64)
                .is_none_or(|end| end > PL011_SIZE)
            || !offset.is_multiple_of(len as u64)
        {
            return BusAccessResult::Fault;
        }
        let Ok(sink) = self.tx_sink.lock().map(|g| g.clone()) else {
            return BusAccessResult::Fault;
        };
        let mut raw = [0u8; 4];
        raw[..len].copy_from_slice(data);
        let value = u32::from_le_bytes(raw);
        let tx_byte = {
            let Ok(mut st) = self.lock() else {
                return BusAccessResult::Fault;
            };
            match self.write32(&mut st, (offset & !3) as u32, value, sink.is_some()) {
                Ok(byte) => byte,
                Err(_) => return BusAccessResult::Fault,
            }
        };
        // Invoke external TX sink after releasing `self.state` and `self.tx_sink` locks.
        if let (Some(byte), Some(sink_fn)) = (tx_byte, sink)
            && sink_fn(&[byte]).is_err()
        {
            return BusAccessResult::Fault;
        }
        BusAccessResult::Handled
    }
}

impl VmStateCodec for Pl011 {
    fn device_kind(&self) -> &'static str {
        "pl011"
    }
    fn instance_id(&self) -> String {
        "uart0".into()
    }
    fn state_version(&self) -> u32 {
        // Keep the original payload for machines with no queued host bytes.
        if self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending
            .is_empty()
        {
            1
        } else {
            2
        }
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        let st = self.lock()?;
        let mut w = Writer::new();
        for value in [
            st.cr,
            st.lcr,
            st.ibrd,
            st.fbrd,
            st.ilpr,
            st.ifl,
            st.imsc,
            st.dmacr,
            st.rsr,
            st.ris_extra,
        ] {
            w.u32(value);
        }
        w.u8(u8::from(st.rx_irq_pending));
        w.u32(st.rx.len() as u32);
        for &byte in &st.rx {
            w.u8(byte);
        }
        w.u32(st.tx_log.len() as u32);
        w.bytes(&st.tx_log);
        if !st.pending.is_empty() {
            w.u32(st.pending.len() as u32);
            for byte in &st.pending {
                w.u8(*byte);
            }
        }
        writer
            .write_all(&w.buf)
            .map_err(|e| VmmError::VmState(format!("write pl011 state: {e}")))
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        if !matches!(version, 1 | 2) {
            return Err(VmmError::VmState(format!(
                "unsupported PL011 state version {version}"
            )));
        }
        let mut bytes = Vec::new();
        reader
            .take(4 * 1024 * 1024)
            .read_to_end(&mut bytes)
            .map_err(|e| VmmError::VmState(format!("read pl011 state: {e}")))?;
        let mut r = Reader::new(&bytes);
        let mut st = UartState {
            cr: r.u32()?,
            lcr: r.u32()?,
            ibrd: r.u32()?,
            fbrd: r.u32()?,
            ilpr: r.u32()?,
            ifl: r.u32()?,
            imsc: r.u32()?,
            dmacr: r.u32()?,
            rsr: r.u32()?,
            ris_extra: r.u32()?,
            rx_irq_pending: r.u8()? != 0,
            rx: VecDeque::new(),
            pending: VecDeque::new(),
            tx_log: Vec::new(),
        };
        let rx_len = r.u32()? as usize;
        if rx_len > FIFO_DEPTH {
            return Err(VmmError::VmState("invalid PL011 RX length".into()));
        }
        for _ in 0..rx_len {
            st.rx.push_back(r.u8()?);
        }
        let tx_len = r.u32()? as usize;
        if tx_len > TX_CAP {
            return Err(VmmError::VmState("invalid PL011 TX length".into()));
        }
        for _ in 0..tx_len {
            st.tx_log.push(r.u8()?);
        }
        if version == 2 {
            let n = r.u32()? as usize;
            if n == 0 || n > HOST_RX_CAP - rx_len || rx_len != Self::depth(&st) {
                return Err(VmmError::VmState("invalid PL011 host RX backlog".into()));
            }
            for _ in 0..n {
                st.pending.push_back(r.u8()?);
            }
        }
        if !r.finished() {
            return Err(VmmError::VmState("trailing bytes in PL011 state".into()));
        }
        *self.lock()? = st;
        let guard = self.lock()?;
        self.update_irq(&guard)
    }
}
