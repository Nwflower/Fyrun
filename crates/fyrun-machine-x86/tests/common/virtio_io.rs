//! Drive actual split queues via the mapped PCI BAR, including asynchronous GPU completion.
use fyrun_devices::{
    PciSlot::{self, VirtioGpu},
    virtio::{gpu_proto::*, *},
};
use fyrun_machine_x86::Machine;
use fyrun_types::{Gpa, GuestMemory, VmStateCodec, VmmError};
use std::time::{Duration, Instant};

use super::virtio_queue::{self as queue, desc, submit};
pub fn setup(m: &Machine, slot: PciSlot, features: u32) {
    queue::setup(m, slot, features, 1);
}
pub fn receive(m: &Machine, slot: PciSlot, n: u16) -> Vec<u8> {
    let d = desc(slot);
    for i in 0..n {
        let entry = [d as u32 + 0x1000 + 8 * u32::from(i), 0, 8, 2];
        m.memory()
            .write_gpa(
                Gpa(d + 16 * u64::from(i)),
                entry.map(u32::to_le_bytes).as_flattened(),
            )
            .unwrap();
    }
    submit(m, slot, 0, &(0..n).collect::<Vec<_>>());
    let mut data = vec![0; n as usize * 8];
    m.memory().read_gpa(Gpa(d + 0x1000), &mut data).unwrap();
    data
}

pub fn gpu_cmd(m: &Machine, op: u32, args: &[u32]) {
    let d = desc(VirtioGpu);
    let ctx = u32::from(op == CTX_CREATE || op == CTX_DESTROY);
    let mut req = vec![op, 0, 0, 0, ctx, 0];
    req.extend_from_slice(args);
    let chain = [
        d as u32 + 0x1000,
        0,
        req.len() as u32 * 4,
        0x10001,
        d as u32 + 0x1400,
        0,
        24,
        2,
    ];
    let mem = m.memory();
    mem.write_gpa(Gpa(d), chain.map(u32::to_le_bytes).as_flattened())
        .unwrap();
    let bytes: Vec<_> = req.into_iter().flat_map(u32::to_le_bytes).collect();
    mem.write_gpa(Gpa(d + 0x1000), &bytes).unwrap();
    mem.write_gpa(Gpa(d + 0x1400), &[0; 24]).unwrap();
    submit(m, VirtioGpu, 0, &[0]);
    let mut response = [0; 4];
    mem.read_gpa(Gpa(d + 0x1400), &mut response).unwrap();
    assert_eq!(u32::from_le_bytes(response), OK_NODATA, "op {op:#x}");
}

pub const DISPLAY: GpuDisplayConfig = GpuDisplayConfig {
    width: 640,
    height: 480,
    scanouts: 1,
};
pub fn render(m: &Machine, pixel: [u8; 4]) {
    m.memory().write_gpa(Gpa(0x6000), &pixel.repeat(4)).unwrap();
    gpu_cmd(m, TRANSFER_TO_HOST_2D, &[0, 0, 2, 2, 0, 0, 1, 0]);
    gpu_cmd(m, RESOURCE_FLUSH, &[0, 0, 2, 2, 1, 0]);
    assert_eq!(*m.gpu_display(0).unwrap().rgba, pixel.repeat(4));
}
pub fn display(m: &Machine) {
    setup(m, VirtioGpu, 0);
    gpu_cmd(m, RESOURCE_CREATE_2D, &[1, 67, 2, 2]);
    gpu_cmd(m, RESOURCE_ATTACH_BACKING, &[1, 1, 0x6000, 0, 16, 0]);
    gpu_cmd(m, SET_SCANOUT, &[0, 0, 2, 2, 0, 1]);
    render(m, [1, 2, 3, 255]);
}

pub fn check_ready(gpu: &VirtioPci) -> Result<(), VmmError> {
    let start = Instant::now();
    loop {
        match gpu.check_save_ready() {
            Err(VmmError::VmState(s))
                if s.contains("busy") && start.elapsed() < Duration::from_secs(2) =>
            {
                std::thread::yield_now()
            }
            result => return result,
        }
    }
}

pub struct Pattern;
impl RngBackend for Pattern {
    fn fill(&mut self, b: &mut [u8]) -> Result<(), VmmError> {
        b.fill(0xa5);
        Ok(())
    }
}

pub struct ContextBackend(pub bool);
impl VirtioGpuBackend for ContextBackend {
    fn name(&self) -> &'static str {
        "test-3d"
    }
    fn caps(&self) -> GpuBackendCaps {
        GpuBackendCaps {
            features: VIRGL,
            num_capsets: 1,
        }
    }
    fn capset_info(&self, _: u32) -> GpuResult<GpuCapsetInfo> {
        Ok(GpuCapsetInfo {
            id: 1,
            max_version: 1,
            max_size: 4,
        })
    }
    fn execute(
        &mut self,
        _: u32,
        cmd: GpuCommand<'_>,
        _: &dyn GuestMemory,
    ) -> GpuResult<GpuResponse> {
        self.0 = match cmd {
            GpuCommand::Virgl(VirglCommand::ContextCreate(_)) => true,
            GpuCommand::Virgl(VirglCommand::ContextDestroy) => false,
            _ => return Err(GpuBackendError::Guest(INVALID_PARAMETER)),
        };
        Ok(GpuResponse::ok())
    }
    fn snapshot_2d(&self) -> Result<Vec<u8>, VmmError> {
        Ok(vec![0])
    }
    fn restore_2d(&mut self, b: &[u8], _: &dyn GuestMemory) -> Result<(), VmmError> {
        if b != [0] {
            return Err(VmmError::VmState("invalid test GPU payload".into()));
        }
        self.reset()
    }
    fn check_save_ready(&self) -> Result<(), VmmError> {
        if self.0 {
            Err(VmmError::VmState("active 3D context".into()))
        } else {
            Ok(())
        }
    }
    fn reset(&mut self) -> Result<(), VmmError> {
        self.0 = false;
        Ok(())
    }
}
