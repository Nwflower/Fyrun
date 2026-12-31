use crate::common::*;
use fyrun_machine_arm64::GicV3;
use fyrun_machine_arm64::platform::Arm64MachineConfig;
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{BusAccessResult, Gpa, GuestMemory, PinnedGuestSlice, VmmError};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

const LPI_CONFIG_PA: u64 = DATA_PA + 0x1000;
const CMD_Q_PA: u64 = DATA_PA + 0x2000;
const DEV_TBL_PA: u64 = DATA_PA + 0x4000;
const COLL_TBL_PA: u64 = DATA_PA + 0x5000;
const ITT_PA: u64 = DATA_PA + 0x6000;
const PEND0_PA: u64 = DATA_PA;
const PEND1_PA: u64 = DATA_PA + 0x1_0000;
const DEV_ID: u64 = 0x30;

struct FaultyMemory {
    inner: Arc<GuestMemoryManager>,
    scripts: Mutex<BTreeMap<u64, VecDeque<bool>>>,
}

impl FaultyMemory {
    fn new(inner: Arc<GuestMemoryManager>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            scripts: Mutex::new(BTreeMap::new()),
        })
    }
    fn script(&self, gpa: u64, results: &[bool]) {
        self.scripts
            .lock()
            .unwrap()
            .insert(gpa, results.iter().copied().collect());
    }
    fn clear(&self) {
        self.scripts.lock().unwrap().clear();
    }
}

impl GuestMemory for FaultyMemory {
    fn ram_size(&self) -> u64 {
        self.inner.ram_size()
    }
    fn read_gpa(&self, gpa: Gpa, dst: &mut [u8]) -> Result<(), VmmError> {
        self.inner.read_gpa(gpa, dst)
    }
    fn write_gpa(&self, gpa: Gpa, src: &[u8]) -> Result<(), VmmError> {
        let allow = self
            .scripts
            .lock()
            .map_err(|_| VmmError::Device("fault script lock poisoned".into()))?
            .get_mut(&gpa.0)
            .and_then(VecDeque::pop_front)
            .unwrap_or(true);
        if !allow {
            return Err(VmmError::MemoryMap(format!(
                "injected write fault at {:#x}",
                gpa.0
            )));
        }
        self.inner.write_gpa(gpa, src)
    }
    fn load_u16_atomic(&self, gpa: Gpa) -> Result<u16, VmmError> {
        self.inner.load_u16_atomic(gpa)
    }
    fn store_u16_atomic(&self, gpa: Gpa, val: u16) -> Result<(), VmmError> {
        self.inner.store_u16_atomic(gpa, val)
    }
    fn pin_range(&self, gpa: Gpa, len: usize) -> Result<PinnedGuestSlice, VmmError> {
        self.inner.pin_range(gpa, len)
    }
}

struct Harness {
    manager: Arc<GuestMemoryManager>,
    faulty: Arc<FaultyMemory>,
    gic: Arc<GicV3>,
}

fn dist_wr(gic: &GicV3, offset: u64, value: u32) -> BusAccessResult {
    gic.dist_write(offset, &value.to_le_bytes())
}

fn redist_wr(gic: &GicV3, offset: u64, value: u32) -> BusAccessResult {
    gic.redist_write(offset, &value.to_le_bytes())
}

fn redist_wr64(gic: &GicV3, offset: u64, value: u64) -> BusAccessResult {
    gic.redist_write(offset, &value.to_le_bytes())
}

fn its_wr(gic: &GicV3, offset: u64, value: u32) -> BusAccessResult {
    gic.its_write(offset, &value.to_le_bytes())
}

fn its_wr64(gic: &GicV3, offset: u64, value: u64) -> BusAccessResult {
    gic.its_write(offset, &value.to_le_bytes())
}

fn its_rd64(gic: &GicV3, offset: u64) -> u64 {
    let mut buf = [0u8; 8];
    assert_eq!(gic.its_read(offset, &mut buf), BusAccessResult::Handled);
    u64::from_le_bytes(buf)
}

fn harness(vcpus: u16) -> Harness {
    let config = Arm64MachineConfig::new(RAM_BASE, (TEST_RAM_MIB as u64) << 20);
    let layout = config.memory_layout().unwrap();
    let manager =
        Arc::new(GuestMemoryManager::new_ram(layout, (TEST_RAM_MIB as u64) << 20).unwrap());
    let faulty = FaultyMemory::new(manager.clone());
    let gic = GicV3::new(vcpus, faulty.clone()).unwrap();
    for (offset, value) in [
        (0x0000, 0x32),
        (0x0084, 0xffff_ffff),
        (0x0088, 0xffff_ffff),
        (0x0104, 0xffff_ffff),
        (0x0108, 0xffff_ffff),
    ] {
        assert_eq!(dist_wr(&gic, offset, value), BusAccessResult::Handled);
    }
    let mut config_bytes = [0u8; 16];
    config_bytes[0] = 0xa1;
    config_bytes[1] = 0xa1;
    manager
        .write_gpa(Gpa(LPI_CONFIG_PA), &config_bytes)
        .unwrap();
    for vcpu in 0..vcpus {
        let base = u64::from(vcpu) * 0x2_0000;
        assert_eq!(redist_wr(&gic, base + 0x14, 0), BusAccessResult::Handled);
        assert_eq!(redist_wr(&gic, base, 1), BusAccessResult::Handled);
        assert_eq!(
            redist_wr(&gic, base + 0x1_0080, 0xffff_ffff),
            BusAccessResult::Handled
        );
        assert_eq!(
            redist_wr(&gic, base + 0x1_0100, 0xffff_ffff),
            BusAccessResult::Handled
        );
        assert_eq!(
            redist_wr64(&gic, base + 0x70, LPI_CONFIG_PA | 0xf),
            BusAccessResult::Handled
        );
        let pend = if vcpu == 0 { PEND0_PA } else { PEND1_PA };
        assert_eq!(
            redist_wr64(&gic, base + 0x78, pend),
            BusAccessResult::Handled
        );
        gic.sysreg_write(vcpu, ICC_PMR_EL1, 0xf8).unwrap();
        gic.sysreg_write(vcpu, ICC_IGRPEN1_EL1, 1).unwrap();
    }
    Harness {
        manager,
        faulty,
        gic,
    }
}

fn write_cmd_mem(manager: &GuestMemoryManager, start: usize, packets: &[[u64; 4]]) {
    let mut bytes = Vec::with_capacity(packets.len() * 32);
    for packet in packets {
        for word in packet {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
    }
    manager
        .write_gpa(Gpa(CMD_Q_PA + (start * 32) as u64), &bytes)
        .unwrap();
}

fn enable_its(gic: &GicV3, manager: &GuestMemoryManager, packets: &[[u64; 4]]) {
    assert_eq!(
        its_wr64(gic, 0x100, DEV_TBL_PA | (1 << 63)),
        BusAccessResult::Handled
    );
    assert_eq!(
        its_wr64(gic, 0x108, COLL_TBL_PA | (1 << 63)),
        BusAccessResult::Handled
    );
    write_cmd_mem(manager, 0, packets);
    assert_eq!(
        its_wr64(gic, 0x80, CMD_Q_PA | (1 << 63)),
        BusAccessResult::Handled
    );
    assert_eq!(
        its_wr64(gic, 0x88, (packets.len() * 32) as u64),
        BusAccessResult::Handled
    );
    assert_eq!(its_wr(gic, 0x0, 1), BusAccessResult::Handled);
}

fn enqueue(
    gic: &GicV3,
    manager: &GuestMemoryManager,
    start: usize,
    packets: &[[u64; 4]],
) -> BusAccessResult {
    write_cmd_mem(manager, start, packets);
    let end = start + packets.len();
    its_wr64(gic, 0x88, (end * 32) as u64)
}

fn initial_packets() -> [[u64; 4]; 5] {
    [
        [(DEV_ID << 32) | 0x08, 7, ITT_PA | (1 << 63), 0],
        [0x09, 0, 1u64 << 63, 0],
        [0x09, 0, (1u64 << 63) | (1u64 << 16) | 1, 0],
        [(DEV_ID << 32) | 0x0a, 8192u64 << 32, 0, 0],
        [0x05, 0, 0, 0],
    ]
}

fn movi_packet(new_icid: u64) -> [u64; 4] {
    [(DEV_ID << 32) | 0x01, 0, new_icid, 0]
}

fn pend_byte(manager: &GuestMemoryManager, pa: u64) -> u8 {
    let mut byte = [0u8; 1];
    manager.read_gpa(Gpa(pa + 0x400), &mut byte).unwrap();
    byte[0]
}

fn itt_bytes(manager: &GuestMemoryManager) -> [u8; 12] {
    let mut bytes = [0u8; 12];
    manager.read_gpa(Gpa(ITT_PA), &mut bytes).unwrap();
    bytes
}

#[test]
fn its_movi_itt_write_failure_rolls_back_target_pending() {
    let h = harness(2);
    let initial = initial_packets();
    enable_its(&h.gic, &h.manager, &initial);
    h.gic.deliver_msi(DEV_ID as u32, 0).unwrap();
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
    assert_eq!(h.gic.pending_irq(1).unwrap(), None);
    assert_eq!(pend_byte(&h.manager, PEND0_PA) & 1, 1);
    assert_eq!(pend_byte(&h.manager, PEND1_PA) & 1, 0);
    h.faulty.script(ITT_PA, &[false]);
    let status = enqueue(&h.gic, &h.manager, 5, &[movi_packet(1), [0x05, 0, 0, 0]]);
    assert_eq!(status, BusAccessResult::Fault);
    assert_ne!(its_rd64(&h.gic, 0x90) & 1, 0);
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
    assert_eq!(h.gic.pending_irq(1).unwrap(), None);
    assert_eq!(pend_byte(&h.manager, PEND0_PA) & 1, 1);
    assert_eq!(pend_byte(&h.manager, PEND1_PA) & 1, 0);
    h.faulty.clear();
    assert_eq!(h.gic.acknowledge(0).unwrap(), 8192);
    h.gic.sysreg_write(0, ICC_EOIR1_EL1, 8192).unwrap();
    h.gic.deliver_msi(DEV_ID as u32, 0).unwrap();
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
}

#[test]
fn its_movi_and_movall_combined_rollback_failures_are_propagated() {
    let h = harness(2);
    enable_its(
        &h.gic,
        &h.manager,
        &[[0x09, 0, (1u64 << 63) | (1u64 << 16) | 1, 0]],
    );
    h.gic.map_msi_event(DEV_ID as u32, 0, 8192, 0).unwrap();
    h.gic.deliver_msi(DEV_ID as u32, 0).unwrap();
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
    h.faulty.script(PEND1_PA + 0x400, &[true, false]);
    h.faulty.script(PEND0_PA + 0x400, &[false]);
    let status = enqueue(&h.gic, &h.manager, 1, &[movi_packet(1), [0x05, 0, 0, 0]]);
    assert_eq!(status, BusAccessResult::Fault);
    assert_ne!(its_rd64(&h.gic, 0x90) & 1, 0);
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
    assert_eq!(h.gic.pending_irq(1).unwrap(), None);

    let h = harness(2);
    enable_its(&h.gic, &h.manager, &[]);
    h.gic.map_msi_event(DEV_ID as u32, 0, 8192, 0).unwrap();
    h.gic.deliver_msi(DEV_ID as u32, 0).unwrap();
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
    h.faulty.script(PEND1_PA + 0x400, &[true, false]);
    h.faulty.script(PEND0_PA + 0x400, &[false]);
    let status = enqueue(
        &h.gic,
        &h.manager,
        0,
        &[[0x0e, 0, 0, 1u64 << 16], [0x05, 0, 0, 0]],
    );
    assert_eq!(status, BusAccessResult::Fault);
    assert_ne!(its_rd64(&h.gic, 0x90) & 1, 0);
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
    assert_eq!(h.gic.pending_irq(1).unwrap(), None);
}

fn clear_failure_case(discard: bool) {
    let h = harness(2);
    let initial = initial_packets();
    enable_its(&h.gic, &h.manager, &initial);
    h.gic.deliver_msi(DEV_ID as u32, 0).unwrap();
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
    assert_eq!(pend_byte(&h.manager, PEND0_PA) & 1, 1);
    let itt_before = itt_bytes(&h.manager);
    assert_ne!(itt_before, [0u8; 12]);
    h.faulty.script(PEND0_PA + 0x400, &[false]);
    let opcode = if discard { 0x0f } else { 0x04 };
    let status = enqueue(
        &h.gic,
        &h.manager,
        5,
        &[[(DEV_ID << 32) | opcode, 0, 0, 0], [0x05, 0, 0, 0]],
    );
    assert_eq!(status, BusAccessResult::Fault);
    assert_ne!(its_rd64(&h.gic, 0x90) & 1, 0);
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
    assert_eq!(pend_byte(&h.manager, PEND0_PA) & 1, 1);
    assert_eq!(itt_bytes(&h.manager), itt_before);
    h.faulty.clear();
    assert_eq!(h.gic.acknowledge(0).unwrap(), 8192);
    h.gic.sysreg_write(0, ICC_EOIR1_EL1, 8192).unwrap();
    h.gic.deliver_msi(DEV_ID as u32, 0).unwrap();
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
}

#[test]
fn its_clear_and_discard_pending_table_failure_preserves_state() {
    clear_failure_case(false);
    clear_failure_case(true);
}

#[test]
fn its_movi_itt_failure_preserves_preexisting_target_pending_bit() {
    let h = harness(2);
    enable_its(&h.gic, &h.manager, &initial_packets());
    h.gic.deliver_msi(DEV_ID as u32, 0).unwrap();
    assert_eq!(pend_byte(&h.manager, PEND0_PA) & 1, 1);
    h.manager.write_gpa(Gpa(PEND1_PA + 0x400), &[1]).unwrap();
    h.faulty.script(ITT_PA, &[false]);
    let status = enqueue(&h.gic, &h.manager, 5, &[movi_packet(1), [0x05, 0, 0, 0]]);
    assert_eq!(status, BusAccessResult::Fault);
    assert_ne!(its_rd64(&h.gic, 0x90) & 1, 0);
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
    assert_eq!(h.gic.pending_irq(1).unwrap(), None);
    assert_eq!(pend_byte(&h.manager, PEND0_PA) & 1, 1);
    assert_eq!(pend_byte(&h.manager, PEND1_PA) & 1, 1);
}

#[test]
fn its_movall_rollback_only_clears_target_bits_changed_by_command() {
    let h = harness(2);
    enable_its(&h.gic, &h.manager, &initial_packets());
    h.gic.map_msi_event(DEV_ID as u32, 1, 8193, 0).unwrap();
    h.gic.deliver_msi(DEV_ID as u32, 0).unwrap();
    h.gic.deliver_msi(DEV_ID as u32, 1).unwrap();
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
    assert_eq!(pend_byte(&h.manager, PEND0_PA) & 3, 3);
    h.manager.write_gpa(Gpa(PEND1_PA + 0x400), &[1]).unwrap();
    h.faulty.script(PEND0_PA + 0x400, &[true, false]);
    let status = enqueue(
        &h.gic,
        &h.manager,
        5,
        &[[0x0e, 0, 0, 1u64 << 16], [0x05, 0, 0, 0]],
    );
    assert_eq!(status, BusAccessResult::Fault);
    assert_ne!(its_rd64(&h.gic, 0x90) & 1, 0);
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
    assert_eq!(h.gic.pending_irq(1).unwrap(), None);
    assert_eq!(pend_byte(&h.manager, PEND0_PA) & 3, 3);
    assert_eq!(pend_byte(&h.manager, PEND1_PA) & 3, 1);
}

#[test]
fn its_discard_itt_failure_restores_guest_pending_bit_cleared_by_command() {
    let h = harness(2);
    enable_its(&h.gic, &h.manager, &initial_packets());
    h.gic.deliver_msi(DEV_ID as u32, 0).unwrap();
    assert_eq!(h.gic.acknowledge(0).unwrap(), 8192);
    h.gic.sysreg_write(0, ICC_EOIR1_EL1, 8192).unwrap();
    assert_eq!(h.gic.pending_irq(0).unwrap(), None);
    h.manager.write_gpa(Gpa(PEND0_PA + 0x400), &[1]).unwrap();
    assert_eq!(pend_byte(&h.manager, PEND0_PA) & 1, 1);
    h.faulty.script(ITT_PA, &[false]);
    let status = enqueue(
        &h.gic,
        &h.manager,
        5,
        &[[(DEV_ID << 32) | 0x0f, 0, 0, 0], [0x05, 0, 0, 0]],
    );
    assert_eq!(status, BusAccessResult::Fault);
    assert_ne!(its_rd64(&h.gic, 0x90) & 1, 0);
    assert_eq!(pend_byte(&h.manager, PEND0_PA) & 1, 1);
    h.faulty.clear();
    h.gic.deliver_msi(DEV_ID as u32, 0).unwrap();
    assert_eq!(h.gic.pending_irq(0).unwrap(), Some(8192));
}
