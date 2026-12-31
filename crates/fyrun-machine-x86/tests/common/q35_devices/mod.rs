//! Shared Q35 device test helpers for network switch and USB cable suites.
pub mod net;
pub mod usb;

pub(crate) use super::virtio_queue as queue;
pub(crate) use super::{base, cfg, map, read, write};
use fyrun_devices::PciSlot;
use fyrun_host::IpcAddress;
use fyrun_machine_x86::{Boot, Machine, Topology, X86GuestProfile};
use fyrun_types::Gpa;
use std::{io::Cursor, sync::Arc, time::Duration};

pub(crate) const WAIT: Duration = Duration::from_secs(5);
pub(crate) const INPUT: u64 = 0x80000;
pub(crate) const OUTPUT: u64 = 0x82000;

pub(crate) fn machine() -> (Machine, Arc<super::recorder::Recorder>) {
    let t = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(1).unwrap(),
        4 << 20,
        None,
    )
    .unwrap();
    let hv = Arc::new(super::recorder::Recorder::default());
    (
        Machine::with_platform(t, hv.clone(), Boot::Manual, Default::default()).unwrap(),
        hv,
    )
}

pub(crate) fn address(name: &str) -> IpcAddress {
    let name = format!("q35-{name}-{}", std::process::id());
    #[cfg(windows)]
    return IpcAddress::local(&name).unwrap();
    #[cfg(target_os = "linux")]
    {
        let dir = std::path::Path::new("../../.debug/tmp");
        std::fs::create_dir_all(dir).unwrap();
        IpcAddress::UnixSocket(dir.join(name))
    }
}

pub(crate) fn dma(m: &Machine, addr: u64, bytes: &[u8]) {
    m.memory().write_gpa(Gpa(addr), bytes).unwrap();
}

pub(crate) fn bytes<const N: usize>(m: &Machine, addr: u64) -> [u8; N] {
    let mut b = [0; N];
    m.memory().read_gpa(Gpa(addr), &mut b).unwrap();
    b
}

pub(crate) fn save(m: &mut Machine) -> Vec<u8> {
    let mut image = Cursor::new(vec![]);
    m.save(&mut image).unwrap();
    image.into_inner()
}

pub(crate) fn chain(m: &Machine, slot: PciSlot, q: u16, input: &[u8], cap: u32) -> Vec<u8> {
    let d = queue::desc(slot) + u64::from(q) * 4096;
    let out = [OUTPUT as u32, 0, cap, 2];
    if input.is_empty() {
        dma(m, d, out.map(u32::to_le_bytes).as_flattened());
    } else {
        dma(m, INPUT, input);
        let first = [
            INPUT as u32,
            0,
            input.len() as u32,
            if cap > 0 { 0x10001 } else { 0 },
        ];
        dma(m, d, first.map(u32::to_le_bytes).as_flattened());
        dma(m, d + 16, out.map(u32::to_le_bytes).as_flattened());
    }
    let idx = m.memory().load_u16_atomic(Gpa(d + 0x802)).unwrap();
    queue::submit(m, slot, q, &[0]);
    let len = u32::from_le_bytes(bytes(m, d + 0x808 + 8 * u64::from(idx % 8)));
    assert!(len <= cap);
    let mut output = vec![0; len as usize];
    m.memory().read_gpa(Gpa(OUTPUT), &mut output).unwrap();
    output
}
