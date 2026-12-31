//! ARM PrimeCell PL031 real-time clock (counter, match, mask, and raw interrupt).
use crate::gic::GicV3;
use crate::gic::snapshot::{Reader, Writer};
use crate::platform::timer::GenericTimer;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use vmm_contracts::{
    BusAccessResult, GicV3InterruptSink, GicV3IrqKind, MmioHandler, VmStateCodec, VmmError,
};

pub const RTC_SIZE: u64 = 0x1000;
pub const RTC_SPI_INTID: u32 = 34;
const ID_REGS: [u32; 8] = [0x31, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];
const RTC_STATE_VERSION: u32 = 2;

struct RtcState {
    base_secs: u64,
    mr: u32,
    im: u32,
    ris: u32,
    alarm_armed: bool,
    alarm_due_secs: u64,
}

pub struct Pl031 {
    state: Mutex<RtcState>,
    timer: Arc<GenericTimer>,
    gic: Arc<GicV3>,
    freq: u64,
    spi_intid: u32,
}

impl Pl031 {
    pub fn new(
        timer: Arc<GenericTimer>,
        gic: Arc<GicV3>,
        spi_intid: u32,
    ) -> Result<Arc<Self>, VmmError> {
        let freq = timer.freq()?;
        Ok(Arc::new(Self {
            state: Mutex::new(RtcState {
                base_secs: 0,
                mr: 0,
                im: 0,
                ris: 0,
                alarm_armed: false,
                alarm_due_secs: 0,
            }),
            timer,
            gic,
            freq,
            spi_intid,
        }))
    }

    fn lock(&self) -> Result<MutexGuard<'_, RtcState>, VmmError> {
        self.state
            .lock()
            .map_err(|_| VmmError::Device("PL031 lock poisoned".into()))
    }

    fn elapsed_secs(&self) -> Result<u64, VmmError> {
        Ok(self.timer.now()? / self.freq.max(1))
    }

    fn counter(&self, st: &RtcState) -> Result<u32, VmmError> {
        Ok(st.base_secs.wrapping_add(self.elapsed_secs()?) as u32)
    }

    /// Schedules the one-shot match alarm using the 32-bit wrapping delta (matching PL031).
    fn arm_alarm(&self, st: &mut RtcState) -> Result<(), VmmError> {
        let elapsed = self.elapsed_secs()?;
        let counter = st.base_secs.wrapping_add(elapsed) as u32;
        let ticks = st.mr.wrapping_sub(counter);
        if ticks == 0 {
            st.ris |= 1;
            st.alarm_armed = false;
            st.alarm_due_secs = elapsed;
        } else {
            st.alarm_due_secs = elapsed
                .checked_add(u64::from(ticks))
                .ok_or_else(|| VmmError::Device("PL031 alarm time overflow".into()))?;
            st.alarm_armed = true;
        }
        Ok(())
    }

    fn update_alarm(&self, st: &mut RtcState) -> Result<(), VmmError> {
        if st.alarm_armed && self.elapsed_secs()? >= st.alarm_due_secs {
            st.ris |= 1;
            st.alarm_armed = false;
        }
        Ok(())
    }

    fn update_irq(&self, st: &RtcState) -> Result<(), VmmError> {
        let level = st.ris & st.im & 1 != 0;
        self.gic
            .set_irq(GicV3IrqKind::Spi, self.spi_intid, None, level)
    }

    /// Re-evaluates the match alarm against the current virtual time and line level.
    pub fn sync(&self) -> Result<(), VmmError> {
        let mut st = self.lock()?;
        self.update_alarm(&mut st)?;
        self.update_irq(&st)
    }

    /// Absolute timer tick when the next armed RTC alarm is due.
    pub fn next_alarm_tick(&self) -> Result<Option<u64>, VmmError> {
        let st = self.lock()?;
        if !st.alarm_armed {
            return Ok(None);
        }
        let now = self.timer.now()?;
        let freq = self.freq.max(1);
        let tick = st
            .alarm_due_secs
            .checked_mul(freq)
            .ok_or_else(|| VmmError::Device("PL031 alarm tick overflow".into()))?;
        Ok(Some(tick.max(now)))
    }

    /// Absolute timer tick when the next armed, unmasked RTC alarm is due strictly after `now`.
    pub fn next_future_alarm_tick(&self) -> Result<Option<u64>, VmmError> {
        let st = self.lock()?;
        if !st.alarm_armed || st.im & 1 == 0 {
            return Ok(None);
        }
        let now = self.timer.now()?;
        let freq = self.freq.max(1);
        let tick = st
            .alarm_due_secs
            .checked_mul(freq)
            .ok_or_else(|| VmmError::Device("PL031 alarm tick overflow".into()))?;
        Ok((tick > now).then_some(tick))
    }

    fn read32(&self, st: &RtcState, offset: u32) -> Result<u32, VmmError> {
        Ok(match offset {
            0x00 => self.counter(st)?,
            0x04 => st.mr,
            0x08 => st.base_secs as u32,
            0x0c => 1,
            0x10 => st.im,
            0x14 => st.ris,
            0x18 => st.ris & st.im,
            index @ 0xFE0..=0xFFC => ID_REGS[((index - 0xFE0) >> 2) as usize],
            _ => 0,
        })
    }

    fn write32(&self, st: &mut RtcState, offset: u32, value: u32) -> Result<(), VmmError> {
        match offset {
            0x04 => {
                st.mr = value;
                self.arm_alarm(st)?;
            }
            0x08 => {
                let elapsed = self.elapsed_secs()?;
                st.base_secs = u64::from(value).wrapping_sub(elapsed);
                self.arm_alarm(st)?;
            }
            0x10 => st.im = value & 1,
            0x1c => st.ris &= !value,
            _ => {}
        }
        self.update_irq(st)
    }
}

impl MmioHandler for Pl031 {
    fn mmio_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        let len = data.len();
        if !matches!(len, 1 | 2 | 4)
            || offset
                .checked_add(len as u64)
                .is_none_or(|end| end > RTC_SIZE)
            || !offset.is_multiple_of(len as u64)
        {
            return BusAccessResult::Fault;
        }
        let Ok(st) = self.lock() else {
            return BusAccessResult::Fault;
        };
        let Ok(value) = self.read32(&st, (offset & !3) as u32) else {
            return BusAccessResult::Fault;
        };
        let shift = (offset & 3) * 8;
        data.copy_from_slice(&(value >> shift).to_le_bytes()[..len]);
        BusAccessResult::Handled
    }

    fn mmio_write(&self, offset: u64, data: &[u8]) -> BusAccessResult {
        let len = data.len();
        if !matches!(len, 1 | 2 | 4)
            || offset
                .checked_add(len as u64)
                .is_none_or(|end| end > RTC_SIZE)
            || !offset.is_multiple_of(len as u64)
        {
            return BusAccessResult::Fault;
        }
        let Ok(mut st) = self.lock() else {
            return BusAccessResult::Fault;
        };
        let mut raw = [0u8; 4];
        raw[..len].copy_from_slice(data);
        let value = u32::from_le_bytes(raw);
        match self.write32(&mut st, (offset & !3) as u32, value) {
            Ok(()) => BusAccessResult::Handled,
            Err(_) => BusAccessResult::Fault,
        }
    }
}

impl VmStateCodec for Pl031 {
    fn device_kind(&self) -> &'static str {
        "pl031"
    }
    fn instance_id(&self) -> String {
        "rtc0".into()
    }
    fn state_version(&self) -> u32 {
        RTC_STATE_VERSION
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
        w.u64(st.base_secs);
        w.u32(st.mr);
        w.u32(st.im);
        w.u32(st.ris);
        w.u8(u8::from(st.alarm_armed));
        w.u64(st.alarm_due_secs);
        writer
            .write_all(&w.buf)
            .map_err(|e| VmmError::VmState(format!("write rtc state: {e}")))
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        if version != RTC_STATE_VERSION {
            return Err(VmmError::VmState(format!(
                "unsupported PL031 state version {version}"
            )));
        }
        let mut bytes = Vec::new();
        reader
            .take(64)
            .read_to_end(&mut bytes)
            .map_err(|e| VmmError::VmState(format!("read rtc state: {e}")))?;
        let mut r = Reader::new(&bytes);
        let restored = RtcState {
            base_secs: r.u64()?,
            mr: r.u32()?,
            im: r.u32()?,
            ris: r.u32()?,
            alarm_armed: r.u8()? != 0,
            alarm_due_secs: r.u64()?,
        };
        if !r.finished() {
            return Err(VmmError::VmState("trailing bytes in rtc state".into()));
        }
        let mut st = self.lock()?;
        *st = restored;
        self.update_alarm(&mut st)?;
        self.update_irq(&st)
    }
}
