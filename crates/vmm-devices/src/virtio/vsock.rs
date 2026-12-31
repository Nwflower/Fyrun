//! VirtIO 1.2 §5.10 stream transport. The backend owns connections and credits.
use super::*;
use vmm_contracts::{VsockAddr, VsockBackend, VsockOp, VsockPacket};

const HEADER: usize = 44;
const MAX_PAYLOAD: usize = 64 * 1024;
pub(super) const MAX_PACKET: usize = HEADER + MAX_PAYLOAD;
const STREAM: u16 = 1;
const TRANSPORT_RESET: u32 = 0;

impl VirtioPci {
    pub fn vsock(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: Arc<dyn VsockBackend>,
    ) -> Result<Self> {
        let cid = backend.guest_cid();
        if cid < 3 {
            return Err(VmmError::InvalidConfig("reserved vsock guest CID".into()));
        }
        Ok(Self::new(
            mem,
            sink,
            gsi,
            Backend::Vsock(backend, cid),
            Media::default(),
            3,
        ))
    }
}

fn validate(op: VsockOp, len: usize) -> Result<()> {
    if op == VsockOp::Invalid || len > MAX_PAYLOAD || (op != VsockOp::Rw && len != 0) {
        return Err(fault("invalid vsock operation or payload length"));
    }
    Ok(())
}

fn decode(bytes: &[u8], cid: u64) -> Result<VsockPacket> {
    let (h, payload) = bytes
        .split_at_checked(HEADER)
        .ok_or_else(|| fault("short vsock header"))?;
    if le64(h) != cid || le32(&h[24..]) as usize != payload.len() || le16(&h[28..]) != STREAM {
        return Err(fault("invalid vsock TX header"));
    }
    let op = VsockOp::from_u16(le16(&h[30..]));
    validate(op, payload.len())?;
    Ok(VsockPacket {
        src: VsockAddr {
            cid,
            port: le32(&h[16..]),
        },
        dst: VsockAddr {
            cid: le64(&h[8..]),
            port: le32(&h[20..]),
        },
        op,
        flags: le32(&h[32..]),
        buf_alloc: le32(&h[36..]),
        fwd_cnt: le32(&h[40..]),
        payload: payload.to_vec(),
    })
}

fn encode(packet: VsockPacket, cid: u64, capacity: usize) -> Result<Vec<u8>> {
    validate(packet.op, packet.payload.len())?;
    let size = HEADER + packet.payload.len();
    if packet.dst.cid != cid || size > capacity {
        return Err(fault("invalid vsock RX destination or capacity"));
    }
    let mut bytes = Vec::with_capacity(size);
    bytes.extend(packet.src.cid.to_le_bytes());
    bytes.extend(packet.dst.cid.to_le_bytes());
    bytes.extend(packet.src.port.to_le_bytes());
    bytes.extend(packet.dst.port.to_le_bytes());
    bytes.extend((packet.payload.len() as u32).to_le_bytes());
    bytes.extend(STREAM.to_le_bytes());
    bytes.extend((packet.op as u16).to_le_bytes());
    bytes.extend(packet.flags.to_le_bytes());
    bytes.extend(packet.buf_alloc.to_le_bytes());
    bytes.extend(packet.fwd_cnt.to_le_bytes());
    bytes.extend(packet.payload);
    Ok(bytes)
}

pub(super) fn process(
    backend: &dyn VsockBackend,
    cid: u64,
    index: usize,
    chain: Chain,
    reset: &mut bool,
) -> Result<Batch> {
    let bytes = match index {
        0 if !chain.readable && chain.capacity >= HEADER => {
            let Some(packet) = backend.recv_packet()? else {
                return Ok(vec![]);
            };
            encode(packet, cid, chain.capacity)?
        }
        1 if chain.capacity == 0 => {
            backend.send_packet(decode(&chain.input, cid)?)?;
            Vec::new()
        }
        2 if !chain.readable && chain.capacity >= 4 => {
            if !*reset {
                return Ok(vec![]);
            }
            *reset = false;
            TRANSPORT_RESET.to_le_bytes().to_vec()
        }
        _ => return Err(fault("invalid vsock descriptor direction or size")),
    };
    Ok(vec![(chain, bytes)])
}
