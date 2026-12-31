//! Guest-side VirtIO-vsock TX and RX split queues for the Q35 fault probe.
use super::{Result, ensure};
use fyrun_devices::virtio::NOTIFY;
use fyrun_machine_x86::Machine;
use fyrun_types::{BusAccessResult::Handled, Gpa, VsockOp};

const CFG: u64 = 0xe000_0000 + (0x12 << 15);
const BAR: u64 = 0xc012_0000;
const BUF: Gpa = Gpa(0x50000);
const RX: u64 = 0x34000;
const TX: u64 = RX + 0x1000;

fn put(m: &Machine, offset: u64, data: &[u8]) -> Result<()> {
    ensure(
        m.bus().mmio_write(Gpa(BAR + offset), data) == Handled,
        "vsock BAR write",
    )
}

fn post(m: &Machine, queue: u16, len: u32) -> Result<()> {
    let d = RX + u64::from(queue) * 0x1000;
    let entry = [BUF.0 as u32, 0, len, if queue == 0 { 2 } else { 0 }];
    let mem = m.memory();
    mem.write_gpa(Gpa(d), entry.map(u32::to_le_bytes).as_flattened())?;
    mem.store_u16_atomic(Gpa(d + 0x404), 0)?;
    mem.store_u16_atomic(Gpa(d + 0x402), 1)?;
    put(m, NOTIFY + 4 * u64::from(queue), &queue.to_le_bytes())
}

fn frame(src: u64, dst: u64, op: VsockOp) -> Vec<u8> {
    let mut data = src.to_le_bytes().to_vec();
    data.extend(dst.to_le_bytes());
    for value in [src as u32, dst as u32, 0, 1 | ((op as u32) << 16), 0, 0, 0] {
        data.extend(value.to_le_bytes());
    }
    data
}

pub(super) fn send(m: &mut Machine) -> Result<()> {
    m.attach_plugin_vsock(42)?;
    for (offset, value) in [(16, BAR as u32), (4, 6)] {
        ensure(
            m.bus().mmio_write(Gpa(CFG + offset), &value.to_le_bytes()) == Handled,
            "map vsock BAR",
        )?;
    }
    for status in [1, 3] {
        put(m, 20, &[status])?;
    }
    put(m, 8, &1u32.to_le_bytes())?;
    put(m, 12, &1u32.to_le_bytes())?;
    put(m, 20, &[11])?;
    for q in 0..3u16 {
        let d = RX + u64::from(q) * 0x1000;
        put(m, 22, &q.to_le_bytes())?;
        put(m, 24, &8u16.to_le_bytes())?;
        for (off, addr) in [(32, d), (40, d + 0x400), (48, d + 0x800)] {
            put(m, off, &addr.to_le_bytes())?;
        }
        put(m, 28, &1u16.to_le_bytes())?;
    }
    put(m, 20, &[15])?;
    let tx = frame(42, 2, VsockOp::Request);
    m.memory().write_gpa(BUF, &tx)?;
    post(m, 1, tx.len() as u32)?;
    ensure(
        m.memory().load_u16_atomic(Gpa(TX + 0x802))? == 1,
        "vsock TX not consumed",
    )
}

pub(super) fn reset(m: &Machine) -> Result<()> {
    post(m, 0, 44)?;
    ensure(
        m.memory().load_u16_atomic(Gpa(RX + 0x802))? == 1,
        "missing vsock RX",
    )?;
    let mut data = [0u8; 44];
    m.memory().read_gpa(BUF, &mut data)?;
    ensure(
        data.as_slice() == frame(2, 42, VsockOp::Rst),
        "guest did not receive RST",
    )
}
