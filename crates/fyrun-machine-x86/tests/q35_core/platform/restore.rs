//! Re-run both the malformed-input and late backend failure cases on used machines.
use super::*;
use fyrun_types::{VmStateCodec, VmStateSection, X86CoreRegs};
use std::{
    io::{Read, Write},
    sync::atomic::{AtomicU8, AtomicUsize, Ordering::SeqCst},
};

type Result<T> = std::result::Result<T, VmmError>;

#[derive(Default)]
struct Device {
    value: AtomicU8,
    loads: AtomicUsize,
    fail_load: AtomicU8,
    fail_resume: AtomicU8,
}
impl VmStateCodec for Device {
    fn device_kind(&self) -> &'static str {
        "zzz-late-device"
    }
    fn instance_id(&self) -> String {
        "00:05.0".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn quiesce(&self) -> Result<()> {
        Ok(())
    }
    fn resume(&self) -> Result<()> {
        if self.fail_resume.swap(0, SeqCst) != 0 {
            return Err(VmmError::Device("late resume failure".into()));
        }
        Ok(())
    }
    fn save_to(&self, w: &mut dyn Write) -> Result<()> {
        w.write_all(&[self.value.load(SeqCst)]).unwrap();
        Ok(())
    }
    fn load_from(&self, _: u32, r: &mut dyn Read) -> Result<()> {
        let mut value = [0];
        r.read_exact(&mut value).unwrap();
        self.loads.fetch_add(1, SeqCst);
        self.value.store(value[0], SeqCst);
        if value[0] == 255 {
            return Err(VmmError::Device("invalid external payload".into()));
        }
        if self.fail_load.swap(0, SeqCst) != 0 {
            return Err(VmmError::Device("late load failure".into()));
        }
        Ok(())
    }
}
struct Function(Arc<Device>);
impl PciFunction for Function {
    fn config_read(&self, _: u16, _: usize) -> Result<u32> {
        Ok(0)
    }
    fn config_write(&mut self, _: &BarMapper<'_>, _: u16, _: usize, _: u32) -> Result<Access> {
        Ok(Handled)
    }
    fn codec(&self) -> Option<Arc<dyn VmStateCodec>> {
        Some(self.0.clone())
    }
    fn staging_codec(&self) -> Option<Arc<dyn VmStateCodec>> {
        Some(Arc::new(Device::default()))
    }
}

fn snapshot(m: &mut Machine) -> (Vec<u8>, Vec<VmStateSection>) {
    let mut data = Cursor::new(vec![]);
    let info = m.save(&mut data).unwrap();
    (data.into_inner(), info)
}

fn fixture() -> (Machine, Arc<Device>, Vec<u8>, Vec<VmStateSection>) {
    with_hv(Arc::new(MockHypervisorVm::default()))
}

fn with_hv(
    hv: Arc<dyn fyrun_hypervisor::HypervisorVm>,
) -> (Machine, Arc<Device>, Vec<u8>, Vec<VmStateSection>) {
    let mut m = Machine::with_platform(
        topology(),
        hv,
        Boot::Ovmf {
            code: &[0xea; 4096],
            vars: &[0x11; 4096],
        },
        PlatformOptions {
            clock: Arc::new(Clock::default()),
            osk: Some(Osk::new([42; 64])),
            ..Default::default()
        },
    )
    .unwrap();
    let dev = Arc::new(Device::default());
    m.register_pci(PciSlot::Xhci, Function(dev.clone()))
        .unwrap();
    let (saved, info) = snapshot(&mut m);
    out(&m, 0xcf8, &0x80000000u32.to_le_bytes());
    out(&m, 0xcf9, &[0x0a]);
    out(&m, 0x3ff, &[37]);
    out(&m, 0x70, &[0x41]);
    out(&m, 0x71, &[0x99]);
    out(&m, 0x43, &[0xb0]);
    out(&m, 0x42, &[0x34]);
    out(&m, 0x510, &[0, 0]);
    assert_eq!(input(&m, 0x511), [b'Q']);
    select_osk(&m, b"OSK0");
    out(&m, 0x602, &[0, 1]);
    m.acpi_pm().press_power_button().unwrap();
    let (gsi, pin) = m.pci_irq(PciSlot::Xhci, 0).unwrap();
    mmio(&m, 0xfec00000, 0x10 + 2 * gsi);
    mmio(&m, 0xfec00010, 0x8052);
    pin.set_gsi_level(gsi, true).unwrap();
    m.memory().write_gpa(Gpa(0x2000), &[0x5a]).unwrap();
    m.memory().write_gpa(Gpa(0xffffe000), &[0x98]).unwrap();
    m.with_cpu(0, |cpu| {
        cpu.set_x86_regs(&X86CoreRegs {
            rax: 76,
            ..Default::default()
        })
    })
    .unwrap();
    dev.value.store(17, SeqCst);
    (m, dev, saved, info)
}

fn unchanged(m: &mut Machine, before: &[u8], dev: &Device) {
    assert!(m.is_stopped());
    assert!(m.resume().is_err());
    assert_eq!(u32::from_le_bytes(input(m, 0xcf8)), 0x80000000);
    assert_eq!(input(m, 0x3ff), [37]);
    assert_eq!(input(m, 0x71), [0x99]);
    assert_eq!(input(m, 0xcf9), [0xa]);
    assert_eq!(read(m, 0xfec00010), 0xc052);
    assert!(m.acpi_pm().sci_asserted().unwrap());
    let mut ram = [0];
    m.memory().read_gpa(Gpa(0x2000), &mut ram).unwrap();
    assert_eq!(ram, [0x5a]);
    assert_eq!(m.with_cpu(0, |cpu| cpu.get_x86_regs()).unwrap().rax, 76);
    assert_eq!(dev.value.load(SeqCst), 17);
    // Includes every CPU field, INTx source mask, VARS and pending ISA, SMC and fw_cfg bytes.
    let (after, _) = snapshot(m);
    assert_eq!(before.len(), after.len());
    assert_eq!(before.iter().zip(&after).position(|(a, b)| a != b), None);
}

#[test]
fn changed_final_code_byte_and_later_invalid_device_leave_live_state_untouched() {
    let (mut m, dev, saved, info) = fixture();
    let (before, _) = snapshot(&mut m);
    let (_, q35) = section::q35(&saved, &info);
    let len = info
        .iter()
        .find(|s| s.device_kind == "q35")
        .unwrap()
        .payload_len as usize;
    // Q35 streams CODE and then the 4096-byte VARS image.
    let final_code = q35 + len - 4096 - 1;
    assert_eq!(saved[final_code], 0xea);
    assert_eq!(saved[final_code + 1], 0x11);
    assert_eq!(info.last().unwrap().device_kind, "zzz-late-device");
    for (at, reason) in [
        (final_code, "firmware CODE mismatch"),
        (saved.len() - 9, "invalid external payload"),
    ] {
        let mut corrupt = saved.clone();
        corrupt[at] ^= 0xff;
        let error = m.restore(&mut Cursor::new(corrupt)).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert_eq!(dev.loads.load(SeqCst), 0);
        unchanged(&mut m, &before, &dev);
    }
    m.restore(&mut Cursor::new(saved)).unwrap();
    assert_eq!(m.with_cpu(0, |cpu| cpu.get_x86_regs()).unwrap().rax, 0);
    m.resume().unwrap();
    m.join().unwrap();
}

#[test]
fn undo_includes_failing_codec_and_resumed_peers() {
    let (mut m, dev, saved, _) = fixture();
    let (before, _) = snapshot(&mut m);
    for (flag, reason) in [
        (&dev.fail_load, "late load failure"),
        (&dev.fail_resume, "late resume failure"),
    ] {
        flag.store(1, SeqCst);
        let error = m.restore(&mut Cursor::new(&saved)).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        unchanged(&mut m, &before, &dev);
    }
    assert_eq!(dev.loads.load(SeqCst), 4);
}

use fyrun_hypervisor::HypervisorVcpu;
use fyrun_types::{MsrEntry, VcpuExitHandler, X86PendingEvent, X86SpecialRegs, X86VcpuRunState};
use std::sync::atomic::AtomicBool;

struct FailRegs(Box<dyn HypervisorVcpu>, Arc<AtomicBool>);
impl HypervisorVcpu for FailRegs {
    fn vcpu_id(&self) -> u32 {
        self.0.vcpu_id()
    }
    fn run(&mut self, h: &dyn VcpuExitHandler) -> Result<Run> {
        self.0.run(h)
    }
    fn get_x86_regs(&self) -> Result<X86CoreRegs> {
        self.0.get_x86_regs()
    }
    fn set_x86_regs(&mut self, r: &X86CoreRegs) -> Result<()> {
        self.0.set_x86_regs(r)?;
        if self.1.swap(false, SeqCst) {
            return Err(VmmError::Device(
                "injected post-write register failure".into(),
            ));
        }
        Ok(())
    }
    fn get_x86_sregs(&self) -> Result<X86SpecialRegs> {
        self.0.get_x86_sregs()
    }
    fn set_x86_sregs(&mut self, s: &X86SpecialRegs) -> Result<()> {
        self.0.set_x86_sregs(s)
    }
    fn get_msrs(&self, i: &[u32]) -> Result<Vec<MsrEntry>> {
        self.0.get_msrs(i)
    }
    fn set_msrs(&mut self, m: &[MsrEntry]) -> Result<()> {
        self.0.set_msrs(m)
    }
    fn get_run_state(&self) -> Result<X86VcpuRunState> {
        self.0.get_run_state()
    }
    fn set_run_state(&mut self, s: X86VcpuRunState) -> Result<()> {
        self.0.set_run_state(s)
    }
    fn get_xsave(&self) -> Result<Vec<u8>> {
        self.0.get_xsave()
    }
    fn set_xsave(&mut self, b: &[u8]) -> Result<()> {
        self.0.set_xsave(b)
    }
    fn get_lapic_state(&self) -> Result<Vec<u8>> {
        self.0.get_lapic_state()
    }
    fn set_lapic_state(&mut self, b: &[u8]) -> Result<()> {
        self.0.set_lapic_state(b)
    }
    fn get_pending_event(&self) -> Result<X86PendingEvent> {
        self.0.get_pending_event()
    }
    fn set_pending_event(&mut self, e: X86PendingEvent) -> Result<()> {
        self.0.set_pending_event(e)
    }
    fn request_interrupt_window(&mut self, enable: bool) -> Result<()> {
        self.0.request_interrupt_window(enable)
    }
}

#[test]
fn rollback_after_hypervisor_mutates_registers_then_fails() {
    let fail = Arc::new(AtomicBool::new(false));
    let trigger = fail.clone();
    let hv = Arc::new(Recorder {
        wrap_vcpu: Some(Box::new(move |mut h| {
            h.vcpu = Box::new(FailRegs(h.vcpu, trigger.clone()));
            h
        })),
        ..Default::default()
    });
    let (mut m, dev, saved, _) = with_hv(hv);
    let (before, _) = snapshot(&mut m);
    fail.store(true, SeqCst);
    let err = m.restore(&mut Cursor::new(&saved)).unwrap_err();
    assert!(
        err.to_string().contains("post-write register failure"),
        "{err}"
    );
    assert_eq!(dev.loads.load(SeqCst), 2);
    unchanged(&mut m, &before, &dev);
}

#[test]
fn four_disks_rollback_on_resume_failure_and_reset_individually() {
    let (mut m, dev, _, _) = fixture();
    let mut devices = vec![];
    for slot in [
        PciSlot::VirtioBlk,
        PciSlot::VirtioBlk2,
        PciSlot::VirtioBlk3,
        PciSlot::VirtioBlk4,
    ] {
        let n = slot as u8;
        let disk = fyrun_storage::MemoryImageBackend::new(vec![n; 512]).unwrap();
        let ctrl = m
            .attach_virtio_blk_at(slot, Arc::new(disk), [n; 20])
            .unwrap();
        let cfg = 0xe0000000 + (u64::from(n) << 15);
        let bar = 0xc0000000 + (u32::from(n) << 16);
        mmio(&m, cfg + 16, bar);
        mmio(&m, cfg + 4, 6);
        devices.push((cfg, bar, ctrl));
    }
    let (saved, _) = snapshot(&mut m);
    for (cfg, bar, _) in &devices {
        mmio(&m, cfg + 16, bar + 0x100000);
        assert_eq!(
            m.bus().mmio_write(Gpa(u64::from(*bar) + 0x100014), &[1]),
            Handled
        );
    }
    let (before, _) = snapshot(&mut m);
    dev.fail_resume.store(1, SeqCst);
    let err = m.restore(&mut Cursor::new(&saved)).unwrap_err();
    assert!(err.to_string().contains("late resume failure"), "{err}");
    assert!(before == snapshot(&mut m).0);
    for (_, bar, d) in &devices {
        assert_eq!(d.config_read(16, 4).unwrap() & !15, bar + 0x100000);
        let status = Gpa(u64::from(*bar) + 0x100014);
        let mut byte = [0];
        assert_eq!(m.bus().mmio_read(status, &mut byte), Handled);
        assert_eq!(byte, [1]);
        assert_eq!(m.bus().mmio_write(status, &[0]), Handled);
        assert_eq!(m.bus().mmio_read(status, &mut byte), Handled);
        assert_eq!(byte, [0]);
    }
    m.restore(&mut Cursor::new(saved)).unwrap();
    m.close().unwrap();
}
