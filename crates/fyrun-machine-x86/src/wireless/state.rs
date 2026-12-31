//! Opaque adapter payloads nested in the checksummed RWL1 and USB sections.
use crate::{Result, device, lock, vmstate::state};
use fyrun_devices::wireless::{WirelessState, backend::MAX_BACKEND_STATE};
use fyrun_host::{
    net::HostNet,
    wireless::{Address, Transmission, WirelessBusPeer},
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

pub(super) fn ensure(valid: bool) -> Result<()> {
    if valid {
        Ok(())
    } else {
        Err(state("invalid or busy wireless adapter"))
    }
}
pub(super) struct Reader<'a>(pub &'a [u8]);
impl<'a> Reader<'a> {
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self
            .0
            .split_at_checked(n)
            .ok_or_else(|| state("truncated adapter image"))?;
        self.0 = rest;
        Ok(head)
    }
    pub fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(state)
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
    fn publish(&self, net: Option<&HostNet>) -> Result<Vec<Transmission>>;
}
struct Inner<T> {
    frozen: bool,
    restored: bool,
    data: T,
}
pub struct Adapter<T> {
    pub(crate) id: Address,
    pub(crate) peer: Option<Arc<WirelessBusPeer>>,
    pub(crate) net: Option<HostNet>,
    host_net: bool,
    inner: Mutex<Inner<T>>,
}
impl<T> Adapter<T> {
    pub(crate) fn create(
        id: Address,
        peer: Option<Arc<WirelessBusPeer>>,
        net: Option<HostNet>,
        host_net: bool,
        data: T,
    ) -> Self {
        Self {
            id,
            peer,
            net,
            host_net,
            inner: Mutex::new(Inner {
                data,
                frozen: false,
                restored: false,
            }),
        }
    }
    pub(crate) fn bus(&self) -> Result<&WirelessBusPeer> {
        self.peer
            .as_deref()
            .ok_or_else(|| device("I/O on detached wireless decoder"))
    }
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut T) -> Result<R>) -> Result<R> {
        let mut s = lock(&self.inner)?;
        ensure(!s.frozen)?;
        f(&mut s.data)
    }
    fn frozen(&self) -> Result<MutexGuard<'_, Inner<T>>> {
        let s = lock(&self.inner)?;
        ensure(s.frozen)?;
        Ok(s)
    }
}
impl<T> Adapter<T> {
    fn image(&self, bytes: &[u8]) -> Result<T>
    where
        T: Image,
    {
        ensure(bytes.len() <= MAX_BACKEND_STATE)?;
        let mut r = Reader(bytes);
        ensure(
            r.bytes::<4>()? == T::MAGIC && r.bytes::<6>()? == self.id && r.flag()? == self.host_net,
        )?;
        let data = T::decode(&mut r)?;
        ensure(r.0.is_empty())?;
        Ok(data)
    }
}
impl<T: Image> WirelessState for Adapter<T> {
    fn check_save_ready(&self) -> Result<()> {
        if let Some(peer) = &self.peer {
            lock(&self.inner)?.data.ready(peer)?;
        }
        Ok(())
    }
    fn quiesce(&self) -> Result<()> {
        let mut s = lock(&self.inner)?;
        if s.frozen {
            return Ok(());
        }
        if let Some(peer) = &self.peer {
            peer.flush(Duration::from_secs(3))?;
            s.data.ready(peer)?;
            s.data.capture(peer)?;
        }
        s.frozen = true;
        Ok(())
    }
    fn save_state(&self, out: &mut [u8]) -> Result<usize> {
        let s = self.frozen()?;
        let mut bytes = T::MAGIC.to_vec();
        bytes.extend(self.id);
        bytes.push(self.host_net as u8);
        s.data.encode(&mut bytes)?;
        ensure(bytes.len() <= out.len() && bytes.len() <= MAX_BACKEND_STATE)?;
        out[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }
    fn validate_state(&self, bytes: &[u8]) -> Result<()> {
        self.image(bytes).map(drop)
    }
    fn load_state(&self, bytes: &[u8]) {
        // The device contract calls this only with the just-validated immutable image.
        match self.image(bytes).and_then(|data| {
            let mut s = self.frozen()?;
            s.data = data;
            s.restored = true;
            Ok(())
        }) {
            Ok(()) => {}
            Err(e) => eprintln!("wireless commit contract violated: {e}"),
        }
    }
    fn resume(&self) -> Result<()> {
        let mut s = lock(&self.inner)?;
        if s.restored
            && let Some(peer) = &self.peer
        {
            ensure(peer.try_batch(s.data.publish(self.net.as_ref())?)?)?;
        }
        s.restored = false;
        s.frozen = false;
        Ok(())
    }
}
