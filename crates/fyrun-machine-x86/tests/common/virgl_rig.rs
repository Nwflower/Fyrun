use super::virtio_queue as queue;
use fyrun_devices::{
    PciSlot::{self, VirtioGpu},
    virtio::{gpu_proto::*, *},
};
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{Boot, Machine, Topology, X86GuestProfile};
use fyrun_types::{BusAccessResult::Handled, Gpa, GuestMemory, VmStateCodec, VmmError};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn write(m: &Machine, addr: u64, v: u32) {
    assert_eq!(m.bus().mmio_write(Gpa(addr), &v.to_le_bytes()), Handled);
}
fn base(slot: PciSlot) -> u64 {
    0xc0000000 + (slot as u64) * 65536
}
fn map(m: &Machine, slot: PciSlot) {
    let cfg = 0xe0000000 + ((slot as u64) << 15);
    write(m, cfg + 16, base(slot) as u32);
    write(m, cfg + 4, 6);
}
pub fn cmd(op: u32, ctx: u32, words: &[u32]) -> Vec<u8> {
    cmd_with_payload(op, ctx, words, &[])
}
pub fn cmd_with_payload(op: u32, ctx: u32, words: &[u32], payload: &[u8]) -> Vec<u8> {
    let mut b = [op, 0, 0, 0, ctx, 0]
        .map(u32::to_le_bytes)
        .as_flattened()
        .to_vec();
    b.extend(words.iter().flat_map(|w| w.to_le_bytes()));
    b.extend(payload);
    b
}
pub fn req_u32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}
pub struct Rig {
    pub machine: Machine,
    pub mem: Arc<dyn GuestMemory>,
    pub gpu: Arc<VirtioPci>,
}
impl Rig {
    pub fn new(width: u32, height: u32, kind: GpuBackendKind) -> Result<Self, VmmError> {
        let t = Topology::new(X86GuestProfile::LinuxGpu.blueprint(1)?, 4 << 20, None)?;
        let mut machine = Machine::new(t, Arc::new(MockHypervisorVm::default()), Boot::Manual)?;
        let gpu = machine.attach_virtio_gpu_kind(
            kind,
            GpuDisplayConfig {
                width,
                height,
                scanouts: 1,
            },
        )?;
        queue::setup(&machine, VirtioGpu, gpu.offered_features() as u32, 2);
        Ok(Self {
            mem: machine.dma_memory(),
            machine,
            gpu,
        })
    }
    pub fn expect(&self, request: &[u8], code: u32) -> Vec<u8> {
        let d = queue::desc(VirtioGpu);
        let chain = [
            0x30000,
            0,
            request.len() as u32,
            0x10001,
            0x40000,
            0,
            0x100000,
            2,
        ];
        self.mem
            .write_gpa(Gpa(d), chain.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        self.mem.write_gpa(Gpa(0x30000), request).unwrap();
        queue::submit(&self.machine, VirtioGpu, 0, &[0]);
        let n = self.mem.load_u16_atomic(Gpa(d + 0x802)).unwrap();
        let mut len = [0; 4];
        self.mem
            .read_gpa(Gpa(d + 0x808 + 8 * u64::from((n - 1) % 8)), &mut len)
            .unwrap();
        let mut reply = vec![0; u32::from_le_bytes(len) as usize];
        self.mem.read_gpa(Gpa(0x40000), &mut reply).unwrap();
        assert_eq!(req_u32(&reply, 0), code, "op {:#x}", req_u32(request, 0));
        reply
    }
    pub fn cursor(&self, request: &[u8]) -> GpuCursor {
        let d = queue::desc(VirtioGpu) + 0x1000;
        let chain = [0x30000, 0, request.len() as u32, 0];
        self.mem
            .write_gpa(Gpa(d), chain.map(u32::to_le_bytes).as_flattened())
            .unwrap();
        self.mem.write_gpa(Gpa(0x30000), request).unwrap();
        queue::submit(&self.machine, VirtioGpu, 1, &[0]);
        self.gpu.gpu_display(0).unwrap().cursor
    }
    pub fn expect_fenced(&self, req: &[u8], id: u64, code: u32) {
        let mut req = req.to_vec();
        req[4] = 1;
        req[8..16].copy_from_slice(&id.to_le_bytes());
        let reply = self.expect(&req, code);
        assert_eq!(reply[4..20], req[4..20]);
    }
    pub fn frame_count(&self) -> u64 {
        self.gpu.gpu_display(0).unwrap().frame_count
    }
    pub fn wait_frame(&self, n: u64) -> GpuDisplay {
        let start = Instant::now();
        loop {
            let frame = self.gpu.gpu_display(0).unwrap();
            if frame.frame_count >= n {
                return frame;
            }
            assert!(start.elapsed() < Duration::from_secs(3));
            std::thread::yield_now();
        }
    }
    pub fn ready(&self) -> Result<(), VmmError> {
        let start = Instant::now();
        loop {
            match self.gpu.check_save_ready() {
                Err(VmmError::VmState(s))
                    if s.contains("busy") && start.elapsed() < Duration::from_secs(2) =>
                {
                    std::thread::yield_now()
                }
                result => return result,
            }
        }
    }
    pub fn reset_and_reactivate(&self) {
        let bar = base(VirtioGpu);
        queue::put(&self.machine, bar + 20, &[0]);
        let start = Instant::now();
        loop {
            let mut status = [0];
            assert_eq!(
                self.machine.bus().mmio_read(Gpa(bar + 20), &mut status),
                Handled
            );
            if status[0] == 0 {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(3));
            std::thread::yield_now();
        }
        self.mem
            .write_gpa(Gpa(queue::desc(VirtioGpu)), &[0; 8192])
            .unwrap();
        queue::setup(&self.machine, VirtioGpu, VIRGL as u32, 2);
    }
}
