//! Opaque adapter payloads nested in the checksummed RWL1 and USB sections.
use super::{Result, WirelessState, backend::MAX_BACKEND_STATE};
use fyrun_types::{
    VmmError,
    wireless::{Address, RadioPeer, StationNetwork, Transmission},
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

pub(super) fn device(reason: impl ToString) -> VmmError {
    VmmError::Device(reason.to_string())
}
fn state(reason: impl ToString) -> VmmError {
    VmmError::VmState(reason.to_string())
}
fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    m.lock()
        .map_err(|_| device("wireless adapter lock poisoned"))
}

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
    fn ready(&self, peer: &impl RadioPeer) -> Result<()>;
    fn capture(&mut self, peer: &impl RadioPeer) -> Result<()>;
    fn publish(&self, net: Option<&dyn StationNetwork>) -> Result<Vec<Transmission>>;
}
struct Inner<T> {
    frozen: bool,
    restored: bool,
    failure: Option<VmmError>,
    data: T,
}
pub struct Adapter<T, P: RadioPeer> {
    pub(super) id: Address,
    pub(super) peer: Option<Arc<P>>,
    pub(super) net: Option<P::Station>,
    host_net: bool,
    inner: Mutex<Inner<T>>,
}
impl<T, P: RadioPeer> Adapter<T, P> {
    pub(super) fn create(
        id: Address,
        peer: Option<Arc<P>>,
        net: Option<P::Station>,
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
                failure: None,
            }),
        }
    }
    pub(super) fn bus(&self) -> Result<&P> {
        self.peer
            .as_deref()
            .ok_or_else(|| device("I/O on detached wireless decoder"))
    }
    pub(super) fn with<R>(&self, f: impl FnOnce(&mut T) -> Result<R>) -> Result<R> {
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
impl<T, P: RadioPeer> Adapter<T, P> {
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
impl<T: Image, P: RadioPeer> WirelessState for Adapter<T, P> {
    fn check_save_ready(&self) -> Result<()> {
        if let Some(peer) = self.peer.as_deref() {
            lock(&self.inner)?.data.ready(peer)?;
        }
        Ok(())
    }
    fn quiesce(&self) -> Result<()> {
        let mut s = lock(&self.inner)?;
        if s.frozen {
            return Ok(());
        }
        if let Some(peer) = self.peer.as_deref() {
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
        // WirelessState commits a validated immutable payload. Surface a
        // contract violation through resume, which can abort the transaction.
        match lock(&self.inner) {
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
        let mut s = lock(&self.inner)?;
        if let Some(e) = s.failure.take() {
            return Err(e);
        }
        if s.restored
            && let Some(peer) = &self.peer
        {
            ensure(
                peer.try_batch(
                    s.data
                        .publish(self.net.as_ref().map(|n| n as &dyn StationNetwork))?,
                )?,
            )?;
        }
        s.restored = false;
        s.frozen = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wireless::{BtBackend, HostBtAdapter, HostWlanAdapter, Side, WlanBackend, awdl};
    use fyrun_types::wireless::{Queue, Reception};
    const MAC: Address = [2, 1, 2, 3, 4, 5];
    struct Peer;
    impl RadioPeer for Peer {
        type Station = Self;
        fn address(&self) -> Address {
            MAC
        }
        fn try_batch(&self, _: Vec<Transmission>) -> Result<bool> {
            Ok(true)
        }
        fn try_recv(&self, _: Queue) -> Result<Option<Reception>> {
            Ok(None)
        }
        fn connected_acl(&self) -> Result<bool> {
            Ok(false)
        }
        fn flush(&self, _: Duration) -> Result<()> {
            Ok(())
        }
    }
    impl StationNetwork for Peer {
        fn link_up(&self) -> bool {
            true
        }
        fn set_mac(&self, _: Address) -> Result<()> {
            Ok(())
        }
        fn try_send_frame(&self, _: &[u8]) -> Result<bool> {
            Ok(true)
        }
        fn receive_frame(&self) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }
    fn roundtrip(from: &dyn WirelessState, to: &dyn WirelessState, magic: &[u8; 4]) -> Result<()> {
        let mut data = vec![0; MAX_BACKEND_STATE];
        from.quiesce()?;
        let n = from.save_state(&mut data)?;
        data.truncate(n);
        assert_eq!(&data[..4], magic);
        assert_eq!(&data[4..10], &MAC);
        assert_eq!(data[10], 0);
        to.quiesce()?;
        for i in 0..n {
            assert!(to.validate_state(&data[..i]).is_err());
        }
        to.validate_state(&data)?;
        to.load_state(&data);
        let mut copy = vec![0; n];
        assert_eq!(to.save_state(&mut copy)?, n);
        assert_eq!(data, copy);
        from.resume()?;
        to.resume()
    }
    #[test]
    fn partial_h4_and_awdl_events_survive_detached_preflight() -> Result<()> {
        let peer = Arc::new(Peer);
        let bt = HostBtAdapter::new(peer.clone());
        bt.write(&[1, 9, 16, 0])?;
        let mut prefix = [0; 3];
        assert_eq!(bt.read(&mut prefix)?, 3);
        assert_eq!(prefix, [4, 14, 10]);
        let restored = HostBtAdapter::<Peer>::detached(MAC);
        roundtrip(&bt, &restored, b"HBT1")?;
        let mut tail = [0; 10];
        assert_eq!(restored.read(&mut tail)?, 10);
        assert_eq!(tail, [1, 9, 16, 0, 2, 1, 2, 3, 4, 5]);
        let wlan = HostWlanAdapter::new(peer, None)?;
        wlan.start(Side::Awdl)?;
        wlan.awdl_request(
            7,
            awdl::Request::Power {
                on: true,
                address: MAC,
            },
        )?;
        let restored = HostWlanAdapter::<Peer>::detached(MAC, false);
        roundtrip(&wlan, &restored, b"HWL1")?;
        assert!(matches!(
            restored.awdl_event()?,
            Some((
                7,
                awdl::Event::State {
                    state: 1,
                    address: MAC
                }
            ))
        ));
        Ok(())
    }
}
