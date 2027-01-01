use crate::common::{Disk, base, cfg, endpoints, map, read, topology, write};
use fyrun_devices::{PciSlot, nvme::Status, pc::routing::slot_gsi};
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{Boot, Machine, VsockPort};
use fyrun_types::{BusAccessResult::Handled, DiskFormat, Gpa, VcpuRunControl as Run};
use std::{fs, sync::Arc};

fn machine(vars: &[u8]) -> Machine {
    Machine::new(
        topology(1),
        Arc::new(MockHypervisorVm::default()),
        Boot::Ovmf {
            code: &[0x90; 4096],
            vars,
        },
    )
    .unwrap()
}

#[test]
fn terminal_exit_commits_only_writable_vars() {
    let code = Disk::new(false);
    let vars = Disk::new(false);
    let mut expected = [0x5a; 4096];
    for (i, reason) in [Run::Shutdown, Run::Reboot, Run::Stop, Run::Shutdown]
        .into_iter()
        .enumerate()
    {
        let original = fs::metadata(&vars.0).unwrap().permissions();
        if i == 3 {
            let mut ro = original.clone();
            ro.set_readonly(true);
            fs::set_permissions(&vars.0, ro).unwrap();
        }
        let mut m = machine(&fs::read(&vars.0).unwrap());
        m.bind_firmware_vars(&code.0, &vars.0).unwrap();
        m.memory()
            .write_gpa(Gpa(0xffff_e000 + i as u64), &[0x33])
            .unwrap();
        assert_eq!(fs::read(&vars.0).unwrap(), expected);
        match reason {
            Run::Shutdown => assert_eq!(m.bus().io_write(0x604, &[0, 0x20]), Handled),
            Run::Reboot => assert_eq!(m.bus().io_write(0xcf9, &[6]), Handled),
            _ => {}
        }
        assert_eq!(m.pause().unwrap(), reason);
        m.close().unwrap();
        fs::set_permissions(&vars.0, original).unwrap();
        if i < 2 {
            expected[i] = 0x33;
        }
        assert_eq!(fs::read(&vars.0).unwrap(), expected);
    }
}

#[test]
fn concurrent_vars_change_is_preserved() {
    let code = Disk::new(false);
    let vars = Disk::new(false);
    let mut m = machine(&fs::read(&vars.0).unwrap());
    m.bind_firmware_vars(&code.0, &vars.0).unwrap();
    m.memory().write_gpa(Gpa(0xffff_e000), &[0x33]).unwrap();
    fs::write(&vars.0, [0x44; 4096]).unwrap();
    m.stop().unwrap();
    assert!(m.close().is_err());
    assert_eq!(fs::read(&vars.0).unwrap(), [0x44; 4096]);
}

fn submit(m: &Machine, bar: u64, io: bool, n: u32, words: [u32; 5]) -> u16 {
    let [op, nsid, data, cdw10, cdw11] = words;
    let (sq, cq, db) = if io {
        (0x3000, 0x4000, 0x1008)
    } else {
        (0x1000, 0x2000, 0x1000)
    };
    let mut cmd = [0u32; 16];
    cmd[0] = op | n << 16;
    cmd[1] = nsid;
    cmd[6] = data;
    cmd[10] = cdw10;
    cmd[11] = cdw11;
    let index = u64::from(n - 1);
    m.memory()
        .write_gpa(
            Gpa(sq + 64 * index),
            cmd.map(u32::to_le_bytes).as_flattened(),
        )
        .unwrap();
    write(m, bar + db, n);
    let result = m
        .memory()
        .load_u16_atomic(Gpa(cq + 16 * index + 14))
        .unwrap();
    write(m, bar + db + 4, n);
    assert_eq!(result & 1, 1);
    result >> 1
}

#[test]
fn six_controllers_enumerate_and_reject_readonly_writes() {
    use PciSlot::*;
    let mut m = machine(&[0xff; 4096]);
    let disk = Disk::new(false);
    endpoints::attach(
        &mut m,
        Arc::new(endpoints::RamDisk::default()),
        Arc::default(),
    );
    m.attach_virtio_vsock(VsockPort::new(3, None).unwrap())
        .unwrap();
    for slot in [
        VirtioNet,
        Xhci,
        VirtioBlk,
        VirtioSoundOut,
        VirtioSoundIn,
        VirtioVsock,
    ] {
        map(&m, slot);
    }
    let slots = [NvmeSystem, NvmeOpenCore]
        .into_iter()
        .chain(PciSlot::NVME_EXTRAS);
    for (i, slot) in slots.enumerate() {
        assert_eq!(slot as u8, [0x0a, 0x0b, 0x15, 0x16, 0x17, 0x18][i]);
        let gsi = slot_gsi(slot, 0).unwrap();
        assert_eq!(gsi, [22, 23, 21, 22, 23, 20][i]);
        if i != 0 {
            m.attach_image(slot, &disk.0, DiskFormat::RawSparse, gsi)
                .unwrap();
        }
        assert!(
            m.attach_image(slot, &disk.0, DiskFormat::RawSparse, gsi)
                .is_err()
        );
        assert_eq!(read(&m, cfg(slot)), 0x0010_1b36);
        map(&m, slot);
        let bar = base(slot);
        assert_eq!(read(&m, bar + 8), 0x10400);
        for (o, v) in [
            (0x24, 0x70007),
            (0x28, 0x1000),
            (0x30, 0x2000),
            (0x14, 0x460001),
        ] {
            write(&m, bar + o, v);
        }
        assert_eq!(submit(&m, bar, false, 1, [6, 0, 0x5000, 1, 0]), 0);
        let mut serial = [0; 20];
        m.memory().read_gpa(Gpa(0x5004), &mut serial).unwrap();
        let id = if i < 2 { 1 } else { i + 1 };
        assert_eq!(serial.as_slice(), format!("REIMS{id:014} ").as_bytes());
        assert_eq!(submit(&m, bar, false, 2, [6, 1, 0x5000, 0, 0]), 0);
        let mut ro = [0];
        m.memory().read_gpa(Gpa(0x5000 + 99), &mut ro).unwrap();
        assert_eq!(ro, [u8::from(i != 0)]);
        assert_eq!(submit(&m, bar, false, 3, [5, 0, 0x4000, 0x30001, 3]), 0);
        assert_eq!(
            submit(&m, bar, false, 4, [1, 0, 0x3000, 0x30001, 0x10001]),
            0
        );
        let status = submit(&m, bar, true, 1, [1, 1, 0x5000, 0, 0]);
        assert_eq!(status, if i == 0 { 0 } else { Status::ReadOnly as u16 });
    }
    assert_eq!(fs::read(&disk.0).unwrap(), [0x5a; 4096]);
    m.close().unwrap();
}
