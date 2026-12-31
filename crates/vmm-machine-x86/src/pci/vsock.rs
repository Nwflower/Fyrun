//! Packet boundary between the synchronous VirtIO callbacks and host I/O.
use crate::{Result, device, invalid, lock};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use vmm_contracts::{VsockAddr, VsockBackend, VsockOp, VsockPacket};
use vmm_host::{IpcAddress, IpcListener, IpcStream};

const HEADER: usize = 44;
pub(crate) const MAX_FRAME: usize = HEADER + 65536;
const DEPTH: usize = 128;

pub(crate) fn encode(p: &VsockPacket) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + p.payload.len());
    out.extend(p.src.cid.to_le_bytes());
    out.extend(p.dst.cid.to_le_bytes());
    out.extend(p.src.port.to_le_bytes());
    out.extend(p.dst.port.to_le_bytes());
    out.extend((p.payload.len() as u32).to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend((p.op as u16).to_le_bytes());
    for v in [p.flags, p.buf_alloc, p.fwd_cnt] {
        out.extend(v.to_le_bytes());
    }
    out.extend(&p.payload);
    out
}

fn length(bytes: &[u8]) -> io::Result<usize> {
    let mut b = &bytes[24..];
    let mut len = [0; 4];
    b.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME - HEADER {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(HEADER + len)
}

pub(crate) fn decode(mut b: &[u8], cid: u64) -> io::Result<VsockPacket> {
    fn read<const N: usize>(r: &mut &[u8]) -> io::Result<[u8; N]> {
        let mut buf = [0; N];
        r.read_exact(&mut buf)?;
        Ok(buf)
    }
    if b.len() < HEADER || length(b)? != b.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let src = u64::from_le_bytes(read(&mut b)?);
    let dst = u64::from_le_bytes(read(&mut b)?);
    let src = VsockAddr {
        cid: src,
        port: u32::from_le_bytes(read(&mut b)?),
    };
    let dst = VsockAddr {
        cid: dst,
        port: u32::from_le_bytes(read(&mut b)?),
    };
    let len = u32::from_le_bytes(read(&mut b)?);
    let kind = u16::from_le_bytes(read(&mut b)?);
    let op = VsockOp::from_u16(u16::from_le_bytes(read(&mut b)?));
    if kind != 1
        || dst.cid != cid
        || src.cid != 2
        || op == VsockOp::Invalid
        || (len != 0 && op != VsockOp::Rw)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(VsockPacket {
        src,
        dst,
        op,
        flags: u32::from_le_bytes(read(&mut b)?),
        buf_alloc: u32::from_le_bytes(read(&mut b)?),
        fwd_cnt: u32::from_le_bytes(read(&mut b)?),
        payload: b.to_vec(),
    })
}

#[derive(Default)]
pub(crate) struct Queues {
    pub epoch: u64,
    pub online: bool,
    pub tx: VecDeque<VsockPacket>,
    rx: VecDeque<VsockPacket>,
}
impl Queues {
    pub fn is_empty(&self) -> bool {
        self.tx.is_empty() && self.rx.is_empty()
    }
    pub fn full(&self) -> bool {
        self.rx.len() >= DEPTH
    }
    pub fn reply(&mut self, packet: VsockPacket) {
        if !self.full() {
            self.rx.push_back(packet);
        }
    }
    pub fn refuse(&mut self, src: VsockAddr, dst: VsockAddr) {
        self.reply(VsockPacket {
            src: dst,
            dst: src,
            op: VsockOp::Rst,
            flags: 0,
            buf_alloc: 0,
            fwd_cnt: 0,
            payload: vec![],
        });
    }
    pub fn disconnect(&mut self) {
        self.online = false;
        while let Some(p) = self.tx.pop_front() {
            if p.op != VsockOp::Rst {
                self.refuse(p.src, p.dst);
            }
        }
    }
}

pub struct VsockPort {
    pub(crate) cid: u64,
    pub(crate) queues: Arc<Mutex<Queues>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl VsockPort {
    pub fn new(cid: u64, address: Option<&IpcAddress>) -> Result<Arc<Self>> {
        if cid < 3 {
            return Err(invalid("reserved vsock CID"));
        }
        let queues = Arc::new(Mutex::new(Queues::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = if let Some(a) = address {
            let listener = IpcListener::bind(a)?;
            let stop = stop.clone();
            let q = queues.clone();
            Some(
                thread::Builder::new()
                    .name("q35-vsock".into())
                    .spawn(move || {
                        if let Err(e) = serve(listener, cid, &q, &stop) {
                            eprintln!("vsock listener: {e}");
                        }
                    })
                    .map_err(device)?,
            )
        } else {
            None
        };
        Ok(Arc::new(Self {
            cid,
            queues,
            stop,
            thread,
        }))
    }
}
impl Drop for VsockPort {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take()
            && t.join().is_err()
        {
            eprintln!("vsock worker panicked");
        }
    }
}
impl VsockBackend for VsockPort {
    fn guest_cid(&self) -> u64 {
        self.cid
    }
    fn reset(&self) -> Result<()> {
        let mut q = lock(&self.queues)?;
        q.epoch = q.epoch.wrapping_add(1);
        q.rx.clear();
        q.tx.clear();
        if self.thread.is_some() {
            q.online = false;
        }
        Ok(())
    }
    fn send_packet(&self, p: VsockPacket) -> Result<()> {
        let mut q = lock(&self.queues)?;
        if p.dst.cid == 2 && q.online && q.tx.len() < DEPTH {
            q.tx.push_back(p);
        } else if p.op != VsockOp::Rst {
            q.refuse(p.src, p.dst);
        }
        Ok(())
    }
    fn recv_packet(&self) -> Result<Option<VsockPacket>> {
        Ok(lock(&self.queues)?.rx.pop_front())
    }
}

fn serve(listener: IpcListener, cid: u64, queues: &Mutex<Queues>, stop: &AtomicBool) -> Result<()> {
    while !stop.load(Ordering::Acquire) {
        let epoch = lock(queues)?.epoch;
        let Some(mut stream) = listener.accept_timeout(Duration::from_millis(20))? else {
            continue;
        };
        {
            let mut q = lock(queues)?;
            if epoch != q.epoch {
                continue;
            }
            q.online = true;
        }
        let result = connection(&mut stream, cid, queues, epoch, stop);
        lock(queues)?.disconnect();
        if let Err(e) = result {
            eprintln!("vsock peer disconnected: {e}");
        }
    }
    Ok(())
}
fn connection(
    stream: &mut IpcStream,
    cid: u64,
    queues: &Mutex<Queues>,
    epoch: u64,
    stop: &AtomicBool,
) -> Result<()> {
    stream
        .set_read_timeout(Some(Duration::from_millis(3)))
        .map_err(device)?;
    stream
        .set_write_timeout(Some(Duration::from_millis(100)))
        .map_err(device)?;
    let mut buf = vec![0; MAX_FRAME];
    let (mut n, mut end) = (0, HEADER);
    while !stop.load(Ordering::Acquire) {
        for _ in 0..16 {
            let p = {
                let mut q = lock(queues)?;
                if epoch != q.epoch {
                    return Ok(());
                }
                q.tx.pop_front()
            };
            let Some(p) = p else { break };
            stream.write_all(&encode(&p)).map_err(device)?;
        }
        if lock(queues)?.full() {
            thread::sleep(Duration::from_millis(2));
            continue;
        }
        match stream.read(&mut buf[n..end]) {
            Ok(0) => return Ok(()),
            Ok(size) => n += size,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(device(e)),
        }
        if n == HEADER {
            end = length(&buf).map_err(device)?;
        }
        if n == end {
            let packet = decode(&buf[..end], cid).map_err(device)?;
            let mut q = lock(queues)?;
            if epoch != q.epoch {
                return Ok(());
            }
            q.reply(packet);
            (n, end) = (0, HEADER);
        }
    }
    Ok(())
}
