use fyrun_devices::virtio::RngBackend;
use fyrun_machine_x86::Machine;
use fyrun_types::{BusAccessResult::Handled, Gpa, VmmError};

const BAR: u64 = 0xc000_0000;
const CFG: u64 = 0xe007_0000;

struct Pattern;
impl RngBackend for Pattern {
    fn fill(&mut self, data: &mut [u8]) -> Result<(), VmmError> {
        data.fill(0xa5);
        Ok(())
    }
}

pub fn install(m: &mut Machine) {
    m.attach_virtio_rng(Pattern).unwrap();
    let put = |addr, data: &[u8]| assert_eq!(m.bus().mmio_write(Gpa(addr), data), Handled);
    let word = |addr, v: u32| put(addr, &v.to_le_bytes());
    word(CFG + 16, BAR as u32);
    word(CFG + 4, 6);
    put(BAR + 20, &[1]);
    put(BAR + 20, &[3]);
    word(BAR + 8, 1);
    word(BAR + 12, 1);
    put(BAR + 20, &[11]);
    put(BAR + 22, &[0, 0]);
    put(BAR + 24, &[8, 0]);
    word(BAR + 0x4000, 0xfee00000);
    word(BAR + 0x4008, 0x63);
    word(BAR + 0x400c, 0);
    put(BAR + 26, &[0, 0]);
    put(CFG + 0x42, &[0, 0x80]);
    for (offset, address) in [(32, 0x60000u64), (40, 0x60400), (48, 0x60800)] {
        put(BAR + offset, &address.to_le_bytes());
    }
    put(BAR + 28, &[1, 0]);
    put(BAR + 20, &[15]);
    let desc = [0x61000u32, 0, 4, 2];
    m.memory()
        .write_gpa(Gpa(0x60000), desc.map(u32::to_le_bytes).as_flattened())
        .unwrap();
}
