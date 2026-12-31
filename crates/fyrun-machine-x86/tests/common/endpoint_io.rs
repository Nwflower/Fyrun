use super::endpoints::{Nic, cfg, reg};
use super::recorder::Recorder;
use super::{base, write};
use fyrun_devices::{
    PciSlot::{self, *},
    usb::XhciController,
    usb::regs::*,
    virtio::{ISR, NOTIFY, TABLE},
};
use fyrun_machine_x86::Machine;
use fyrun_types::{BusAccessResult::Handled, Gpa};

pub fn get<const N: usize>(m: &Machine, addr: u64) -> [u8; N] {
    let mut data = [0; N];
    assert_eq!(
        m.bus().mmio_read(Gpa(addr), &mut data),
        Handled,
        "{addr:#x}"
    );
    data
}
fn put(m: &Machine, addr: u64, data: &[u8]) {
    assert_eq!(m.bus().mmio_write(Gpa(addr), data), Handled, "{addr:#x}");
}

pub fn nvme_rw(m: &Machine, bar: u64) {
    for (o, v) in [
        (0x24, 0x30003),
        (0x28, 0x1000),
        (0x30, 0x2000),
        (0x14, 0x460001),
    ] {
        write(m, bar + o, v);
    }
    m.memory().write_gpa(Gpa(0x5000), &[0xa7; 512]).unwrap();
    for (sq, cq, n, op, addr, a, b) in [
        (0x1000, 0x2000, 1, 5, 0x4000, 0x30001, 3),
        (0x1000, 0x2000, 2, 1, 0x3000, 0x30001, 0x10001),
        (0x3000, 0x4000, 1, 1, 0x5000, 1, 0),
        (0x3000, 0x4000, 2, 2, 0x6000, 1, 0),
    ] {
        let io = sq == 0x3000;
        let mut cmd = [0u32; 16];
        cmd[0] = op | (n << 16);
        cmd[1] = io.into();
        cmd[6] = addr;
        cmd[10] = a;
        cmd[11] = b;
        let index = u64::from(n - 1);
        m.memory()
            .write_gpa(
                Gpa(sq + 64 * index),
                cmd.map(u32::to_le_bytes).as_flattened(),
            )
            .unwrap();
        let db = bar + if io { 0x1008 } else { 0x1000 };
        write(m, db, n);
        assert_eq!(
            m.memory()
                .load_u16_atomic(Gpa(cq + 16 * index + 14))
                .unwrap(),
            1
        );
        write(m, db + 4, n);
    }
    let mut data = [0; 512];
    m.memory().read_gpa(Gpa(0x6000), &mut data).unwrap();
    assert_eq!(data, [0xa7; 512]);
}

pub fn xhci_msi(m: &Machine, h: &XhciController, hv: &Recorder) {
    let bar = base(Xhci);
    assert_eq!(reg(m, bar), 0x0100_0040);
    for port in [7, 8] {
        assert_eq!(reg(m, bar + PORTSC + 16 * port) & 1, 1);
    }
    h.key(8, 4, true).unwrap();
    h.pointer(9, 1, 1024, 1536, 0).unwrap();
    write(m, bar + 0x3000, 0xfee00000);
    write(m, bar + 0x3008, 0x63);
    write(m, bar + 0x300c, 0);
    put(m, cfg(Xhci) + 0x92, &0x8000u16.to_le_bytes());
    // One ERST entry and a command ring containing one No Op.
    for (a, words) in [
        (0x9000, [0xa000u32, 0, 64, 0]),
        (0xb000, [0, 0, 0, 23 << 10 | 1]),
    ] {
        m.memory()
            .write_gpa(Gpa(a), words.map(u32::to_le_bytes).as_flattened())
            .unwrap();
    }
    for (o, v) in [
        (INTR + 8, 1),
        (INTR + 16, 0x9000),
        (INTR + 24, 0xa000),
        (INTR, 2),
        (DCBAAP, 0xc000),
        (CONFIG, 64),
        (CRCR, 0xb001),
        (USBCMD, 5),
        (DB, 0),
    ] {
        write(m, bar + o, v);
    }
    assert_eq!(hv.msgs.lock().unwrap().last().unwrap().data, 0x63);
    write(m, bar + USBCMD, 2);
}

fn queue(m: &Machine, slot: PciSlot, q: u16, desc: u64, vector: Option<u32>) {
    let bar = base(slot);
    write(m, bar, 1);
    assert_eq!(reg(m, bar + 4) & 1, 1);
    for status in [1, 3] {
        put(m, bar + 20, &[status]);
    }
    write(m, bar + 8, 1);
    write(m, bar + 12, 1);
    put(m, bar + 20, &[11]);
    put(m, bar + 22, &q.to_le_bytes());
    put(m, bar + 24, &8u16.to_le_bytes());
    if let Some(data) = vector {
        write(m, bar + TABLE, 0xfee00000);
        write(m, bar + TABLE + 8, data);
        put(m, bar + 26, &0u16.to_le_bytes());
        put(m, cfg(slot) + 0x42, &0x8000u16.to_le_bytes());
    }
    for (offset, address) in [(32, desc), (40, desc + 0x400), (48, desc + 0x800)] {
        put(m, bar + offset, &address.to_le_bytes());
    }
    put(m, bar + 28, &1u16.to_le_bytes());
    put(m, bar + 20, &[15]);
    assert_eq!(get::<1>(m, bar + 20), [15]);
}
pub fn submit(m: &Machine, slot: PciSlot, first: bool) -> Vec<u8> {
    let (q, input, cap): (u16, Vec<u32>, u32) = match slot {
        VirtioNet => (1, vec![0; 18], 0),
        VirtioBlk => (0, vec![8, 0, 0, 0], 21),
        _ => (0, vec![0x100, 0, 1, 32], 36),
    };
    let desc = 0x10000 + (slot as u64) * 0x2000;
    if first {
        queue(m, slot, q, desc, (slot == VirtioSoundIn).then_some(0x62));
    }
    let mem = m.memory();
    let dma_write = |off, data: &[u8]| mem.write_gpa(Gpa(desc + off), data).unwrap();
    let mut input: Vec<_> = input.into_iter().flat_map(u32::to_le_bytes).collect();
    if slot == VirtioNet {
        input[12..].fill(0x5a);
    }
    dma_write(0x1000, &input);
    let first_flags = if cap > 0 { 0x10001 } else { 0 };
    let chain = [
        desc as u32 + 0x1000,
        0,
        input.len() as u32,
        first_flags,
        desc as u32 + 0x1400,
        0,
        cap,
        2,
    ];
    dma_write(0, chain.map(u32::to_le_bytes).as_flattened());
    let n = mem.load_u16_atomic(Gpa(desc + 0x402)).unwrap();
    dma_write(0x404 + 2 * u64::from(n % 8), &0u16.to_le_bytes());
    mem.store_u16_atomic(Gpa(desc + 0x402), n + 1).unwrap();
    put(m, base(slot) + NOTIFY + 4 * u64::from(q), &q.to_le_bytes());
    assert_eq!(mem.load_u16_atomic(Gpa(desc + 0x802)).unwrap(), n + 1);
    let mut data = vec![0; cap as usize];
    mem.read_gpa(Gpa(desc + 0x1400), &mut data).unwrap();
    data
}

pub fn virtio_io(m: &Machine, hv: &Recorder, net: &Nic) {
    // Net TX and sound-out control are both INTA on GSI 23.
    write(m, 0xfec0_0000, 0x10 + 2 * 23);
    write(m, 0xfec0_0010, 0x8051);
    let count = hv.msgs.lock().unwrap().len();
    submit(m, VirtioNet, true);
    assert_eq!(net.frames.lock().unwrap()[0], [0x5a; 60]);
    let out = submit(m, VirtioSoundOut, true);
    assert_eq!(out[..4], 0x8000u32.to_le_bytes());
    assert_eq!(out[28], 0);
    assert_eq!(hv.msgs.lock().unwrap().len(), count + 1);
    assert_eq!(get::<1>(m, base(VirtioNet) + ISR), [1]);
    m.interrupts().eoi(0x51).unwrap();
    assert_eq!(hv.msgs.lock().unwrap().len(), count + 2);
    assert_eq!(get::<1>(m, base(VirtioSoundOut) + ISR), [1]);
    m.interrupts().eoi(0x51).unwrap();
    assert_eq!(reg(m, 0xfec0_0010) & 0x4000, 0);
    let input = submit(m, VirtioSoundIn, true);
    assert_eq!(input[..4], 0x8000u32.to_le_bytes());
    assert_eq!(input[28], 1);
    assert_eq!(hv.msgs.lock().unwrap().last().unwrap().data, 0x62);
    assert_eq!(submit(m, VirtioBlk, true), b"FyRun-test-000000001\0");
    assert_eq!(get::<1>(m, base(VirtioBlk) + ISR), [1]);
}
