//! Opaque adapter payloads nested in the checksummed RWL1 and USB sections.
use super::{Result, device};
use fyrun_devices::wireless::{WirelessState, backend::MAX_BACKEND_STATE};
use fyrun_host::wireless::{Address, Transmission, WirelessBusPeer};
use fyrun_types::VmmError;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

pub(super) fn ensure(valid: bool) -> Result<()> {
    if valid {
        Ok(())
    } else {
        Err(VmmError::VmState("invalid or busy ARM64 radio".into()))
    }
}
pub(super) struct Reader<'a>(pub &'a [u8]);
impl<'a> Reader<'a> {
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self
            .0
            .split_at_checked(n)
            .ok_or_else(|| VmmError::VmState("truncated radio image".into()))?;
        self.0 = rest;
        Ok(head)
    }
    pub fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(device)
    }
    pub fn flag(&mut self) -> Result<bool> {
        let [value] = self.bytes()?;
        ensure(value <= 1)?;
        Ok(value != 0)
    }
    pub fn word(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes()?))
    }
    pub fn blob(&mut self) -> Result<Vec<u8>> {
        let n = self.word()?;
        Ok(self.take(n as usize)?.to_vec())
    }
    pub fn queue<T>(
        &mut self,
        limit: usize,
        decode: impl Fn(&[u8]) -> Result<T>,
    ) -> Result<VecDeque<T>> {
        let n = self.word()? as usize;
        ensure(n <= limit)?;
        (0..n).map(|_| decode(&self.blob()?)).collect()
    }
}
pub(super) fn blob(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_le_bytes());
    out.extend(bytes);
}
pub(super) fn queue<T>(
    out: &mut Vec<u8>,
    q: &VecDeque<T>,
    encode: impl Fn(&T) -> Result<Vec<u8>>,
) -> Result<()> {
    out.extend((q.len() as u32).to_le_bytes());
    for v in q {
        blob(out, &encode(v)?);
    }
    Ok(())
}
pub(super) trait Image: Sized + Send {
    const MAGIC: [u8; 4];
    fn encode(&self, out: &mut Vec<u8>) -> Result<()>;
    fn decode(r: &mut Reader<'_>) -> Result<Self>;
    fn ready(&self, peer: &WirelessBusPeer) -> Result<()>;
    fn capture(&mut self, peer: &WirelessBusPeer) -> Result<()>;
    fn publish(&self) -> Result<Vec<Transmission>>;
}
struct Inner<T> {
    data: T,
    frozen: bool,
    restored: bool,
    failure: Option<VmmError>,
}
pub(super) struct Adapter<T> {
    pub(super) id: Address,
    pub(super) peer: Arc<WirelessBusPeer>,
    inner: Mutex<Inner<T>>,
}
impl<T: Image> Adapter<T> {
    pub(super) fn create(peer: Arc<WirelessBusPeer>, data: T) -> Self {
        Self {
            id: peer.address(),
            peer,
            inner: Mutex::new(Inner {
                data,
                frozen: false,
                restored: false,
                failure: None,
            }),
        }
    }
    fn lock(&self) -> Result<MutexGuard<'_, Inner<T>>> {
        self.inner.lock().map_err(|_| device("radio lock poisoned"))
    }
    pub(super) fn with<R>(&self, f: impl FnOnce(&mut T) -> Result<R>) -> Result<R> {
        let mut inner = self.lock()?;
        ensure(!inner.frozen)?;
        f(&mut inner.data)
    }
    fn image(&self, bytes: &[u8]) -> Result<T> {
        ensure(bytes.len() <= MAX_BACKEND_STATE)?;
        let mut r = Reader(bytes);
        ensure(r.bytes::<4>()? == T::MAGIC && r.bytes::<6>()? == self.id && !r.flag()?)?;
        let data = T::decode(&mut r)?;
        ensure(r.0.is_empty())?;
        Ok(data)
    }
}
impl<T: Image> WirelessState for Adapter<T> {
    fn check_save_ready(&self) -> Result<()> {
        self.lock()?.data.ready(&self.peer)
    }
    fn quiesce(&self) -> Result<()> {
        let mut s = self.lock()?;
        if !s.frozen {
            self.peer.flush(Duration::from_secs(3))?;
            s.data.ready(&self.peer)?;
            s.data.capture(&self.peer)?;
            s.frozen = true;
        }
        Ok(())
    }
    fn save_state(&self, out: &mut [u8]) -> Result<usize> {
        let s = self.lock()?;
        ensure(s.frozen)?;
        let mut bytes = T::MAGIC.to_vec();
        bytes.extend(self.id);
        bytes.push(0); // Local station, no external network.
        s.data.encode(&mut bytes)?;
        ensure(bytes.len() <= out.len().min(MAX_BACKEND_STATE))?;
        out[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }
    fn validate_state(&self, bytes: &[u8]) -> Result<()> {
        self.image(bytes).map(drop)
    }
    fn load_state(&self, bytes: &[u8]) {
        // WirelessState commits a validated immutable payload. Surface a
        // contract violation through resume, which can abort the transaction.
        match self.lock() {
            Ok(mut s) => match ensure(s.frozen).and_then(|()| self.image(bytes)) {
                Ok(data) => {
                    s.data = data;
                    s.restored = true;
                    s.failure = None;
                }
                Err(e) => s.failure = Some(e),
            },
            Err(e) => eprintln!("radio commit: {e}"),
        }
    }
    fn resume(&self) -> Result<()> {
        let mut s = self.lock()?;
        if let Some(e) = s.failure.take() {
            return Err(e);
        }
        if s.restored {
            ensure(self.peer.try_batch(s.data.publish()?)?)?;
            s.restored = false;
        }
        s.frozen = false;
        Ok(())
    }
}
