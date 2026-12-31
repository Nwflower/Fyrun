pub mod wlan;

use fyrun_devices::{
    virtio::{NetBackend, SendOutcome},
    wireless::*,
};
use fyrun_types::{IrqSink, MsiMessage, VmmError};
use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

type Res<T> = Result<T, VmmError>;
#[derive(Default)]
pub struct Radio {
    pub input: Mutex<VecDeque<u8>>,
    pub sent: Mutex<Vec<Vec<u8>>>,
    pub resets: AtomicUsize,
    pub irq: Mutex<Vec<MsiMessage>>,
    pub rx: Mutex<VecDeque<Vec<u8>>>,
    pub events: Mutex<VecDeque<(u32, station::Event)>>,
    pub on_receive: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub blocked: AtomicBool,
    pub fail: AtomicBool,
    pub stops: AtomicUsize,
    pub joins: AtomicUsize,
    pub frozen: AtomicBool,
    pub state: AtomicUsize,
    pub loads: AtomicUsize,
    pub link: AtomicBool,
    pub no_awdl: AtomicBool,
}
impl WirelessState for Radio {
    fn check_save_ready(&self) -> Res<()> {
        Ok(())
    }
    fn quiesce(&self) -> Res<()> {
        if self.fail.load(SeqCst) {
            return Err(VmmError::Unsupported("busy"));
        }
        self.frozen.store(true, SeqCst);
        Ok(())
    }
    fn resume(&self) -> Res<()> {
        self.frozen.store(false, SeqCst);
        Ok(())
    }
    fn save_state(&self, out: &mut [u8]) -> Res<usize> {
        assert!(self.frozen.load(SeqCst));
        out[0] = self.state.load(SeqCst) as u8;
        Ok(1)
    }
    fn validate_state(&self, b: &[u8]) -> Res<()> {
        if b.len() != 1 || b[0] > 10 {
            Err(VmmError::Unsupported("bad radio state"))
        } else {
            Ok(())
        }
    }
    fn load_state(&self, b: &[u8]) {
        self.loads.fetch_add(1, SeqCst);
        self.state.store(b[0] as usize, SeqCst)
    }
}
impl BtBackend for Radio {
    fn reset(&self) -> Res<()> {
        self.input.lock().unwrap().clear();
        self.resets.fetch_add(1, SeqCst);
        Ok(())
    }
    fn read(&self, buf: &mut [u8]) -> Res<usize> {
        let mut input = self.input.lock().unwrap();
        let n = input.len().min(buf.len());
        for b in &mut buf[..n] {
            *b = input.pop_front().unwrap()
        }
        Ok(n)
    }
    fn write(&self, packet: &[u8]) -> Res<()> {
        self.sent.lock().unwrap().push(packet.to_vec());
        Ok(())
    }
}
impl NetBackend for Radio {
    fn send(&self, bytes: &[u8]) -> Res<SendOutcome> {
        assert_eq!(std::thread::current().name(), Some("reims-wlan"));
        if self.blocked.load(SeqCst) {
            return Ok(SendOutcome::WouldBlock);
        }
        self.sent.lock().unwrap().push(bytes.to_vec());
        Ok(SendOutcome::Sent)
    }
    fn receive(&self) -> Res<Option<Vec<u8>>> {
        if let Some(hook) = self.on_receive.lock().unwrap().take() {
            hook()
        }
        Ok(self.rx.lock().unwrap().pop_front())
    }
    fn link_up(&self) -> Res<bool> {
        Ok(self.link.load(SeqCst))
    }
    fn set_mac(&self, _: [u8; 6]) -> Res<()> {
        Ok(())
    }
}
impl WlanBackend for Radio {
    fn awdl_capabilities(&self) -> Option<AwdlCapabilities> {
        (!self.no_awdl.load(SeqCst)).then_some(AwdlCapabilities {
            channels: 0x43,
            ht: [0xfe; 26],
            vht: [0x12; 12],
        })
    }
    fn start(&self, _: Side) -> Res<()> {
        Ok(())
    }
    fn stop(&self, _: Side) -> Res<()> {
        self.stops.fetch_add(1, SeqCst);
        Ok(())
    }
    fn reset(&self) -> Res<()> {
        self.resets.fetch_add(1, SeqCst);
        Ok(())
    }
    fn driver(&self, _: u32) -> Res<()> {
        Ok(())
    }
    fn link(&self, up: bool) -> Res<()> {
        self.link.store(up, SeqCst);
        Ok(())
    }
    fn request(&self, id: u32, request: station::Request<'_>) -> Res<SendOutcome> {
        if let station::Request::Join { key, .. } = request {
            assert_eq!(id, 9);
            assert_eq!(key, &[0xc3; 32]);
            self.joins.fetch_add(1, SeqCst);
        }
        if self.fail.load(SeqCst) {
            return Err(VmmError::Unsupported("bad join"));
        }
        Ok(SendOutcome::Sent)
    }
    fn event(&self) -> Res<Option<(u32, station::Event)>> {
        Ok(self.events.lock().unwrap().pop_front())
    }
    fn awdl_send(&self, b: &[u8]) -> Res<SendOutcome> {
        self.send(b)
    }
    fn awdl_receive(&self) -> Res<Option<Vec<u8>>> {
        Ok(None)
    }
    fn awdl_request(&self, _: u32, _: awdl::Request<'_>) -> Res<SendOutcome> {
        Ok(if self.blocked.load(SeqCst) {
            SendOutcome::WouldBlock
        } else {
            SendOutcome::Sent
        })
    }
    fn awdl_event(&self) -> Res<Option<(u32, awdl::Event)>> {
        Ok(None)
    }
}
impl IrqSink for Radio {
    fn set_gsi_level(&self, _: u32, _: bool) -> Res<()> {
        Err(VmmError::Unsupported("unexpected INTx"))
    }
    fn signal_msi(&self, msg: MsiMessage) -> Res<()> {
        self.irq.lock().unwrap().push(msg);
        Ok(())
    }
}
