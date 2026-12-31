//! Single-vCPU test observer. Delegate every transaction to the original handler.
use fyrun_machine_x86::Machine;
use fyrun_types::{BusAccessResult as Access, Gpa, GuestMemory, IoPortHandler};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub struct Trace {
    high: u32,
    selector: u16,
    pub reads: BTreeSet<u16>,
}
struct Tap {
    trace: Arc<Mutex<Trace>>,
    dma: bool,
    mem: Arc<dyn GuestMemory>,
    handler: Arc<dyn IoPortHandler>,
}
pub fn install(m: &Machine) -> Arc<Mutex<Trace>> {
    let trace = Arc::new(Mutex::new(Trace::default()));
    let bus = m.bus();
    let snapshot = bus.snapshot().unwrap();
    for entry in snapshot
        .io()
        .entries()
        .iter()
        .filter(|e| matches!(e.base, 0x510 | 0x514))
    {
        bus.unregister_io(entry.id).unwrap();
        bus.register_io(
            entry.base,
            entry.size,
            Arc::new(Tap {
                trace: trace.clone(),
                dma: entry.base == 0x514,
                mem: m.dma_memory(),
                handler: entry.handler.clone(),
            }),
        )
        .unwrap();
    }
    trace
}
impl IoPortHandler for Tap {
    fn io_read(&self, o: u16, d: &mut [u8]) -> Access {
        let result = self.handler.io_read(o, d);
        if !self.dma && result == Access::Handled {
            let mut t = self.trace.lock().unwrap();
            let selector = t.selector;
            t.reads.insert(selector);
        }
        result
    }
    fn io_write(&self, o: u16, d: &[u8]) -> Access {
        let mut t = self.trace.lock().unwrap();
        let mut desc = None;
        match (self.dma, o, d) {
            (false, 0, &[a, b]) => t.selector = u16::from_le_bytes([a, b]),
            (true, 0, &[a, b, c, d]) => t.high = u32::from_be_bytes([a, b, c, d]),
            (true, 4, &[a, b, c, d]) => {
                let addr =
                    Gpa((u64::from(t.high) << 32) | u64::from(u32::from_be_bytes([a, b, c, d])));
                t.high = 0;
                let mut control = [0; 4];
                self.mem.read_gpa(addr, &mut control).unwrap();
                desc = Some((addr, u32::from_be_bytes(control)));
            }
            _ => {}
        }
        let result = self.handler.io_write(o, d);
        if let Some((addr, control)) = desc {
            let mut completion = [0; 4];
            self.mem.read_gpa(addr, &mut completion).unwrap();
            assert_eq!(completion, [0; 4]);
            if control & 8 != 0 {
                t.selector = (control >> 16) as u16;
            }
            if control & 2 != 0 {
                let selector = t.selector;
                t.reads.insert(selector);
            }
        }
        result
    }
}
