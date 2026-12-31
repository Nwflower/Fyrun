use crate::common::{endpoints::*, fw_trace};
use fyrun_machine_x86::{Boot, Machine, Topology, X86GuestProfile};
use fyrun_types::{GuestArch, VcpuRunControl, VmConfig};
use std::{
    fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
fn debian_ovmf_multi_device_shell() {
    // Use a private in-memory VARS copy. The source pair is never opened writable.
    let Some(dir) = std::env::var_os("FYRUN_OVMF_DIR").map(PathBuf::from) else {
        eprintln!(
            "SKIP debian_ovmf_multi_device_shell: set FYRUN_OVMF_DIR to a directory containing OVMF_CODE_4M.fd and OVMF_VARS_4M.fd"
        );
        return;
    };
    let code = fs::read(dir.join("OVMF_CODE_4M.fd")).unwrap();
    let vars = fs::read(dir.join("OVMF_VARS_4M.fd")).unwrap();
    assert_eq!(code.len() + vars.len(), 4 << 20);
    let t = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(1).unwrap(),
        256 << 20,
        None,
    )
    .unwrap();
    let config = VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: 1,
        enable_x2apic: false,
        intercept_msr_gp: true,
        cpuid_policy: vec![],
    };
    let window = fyrun_devices::pc::Window {
        base: 1 << 32,
        size: (1 << 46) - (1 << 32),
    };
    let options = fyrun_machine_x86::PlatformOptions {
        mmio64: Some(window),
        ..Default::default()
    };
    let _serial = crate::WHP_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut m = Machine::whp_with_platform(
        t,
        config,
        Boot::Ovmf {
            code: &code,
            vars: &vars,
        },
        options,
    )
    .unwrap();
    attach(
        &mut m,
        Arc::new(RamDisk::default()),
        Arc::new(Nic::default()),
    );
    use fyrun_devices::{PciSlot::*, virtio::GpuDisplayConfig};
    m.attach_virtio_gpu(GpuDisplayConfig {
        width: 1024,
        height: 768,
        scanouts: 1,
    })
    .unwrap();
    m.attach_virtio_keyboard().unwrap();
    m.attach_virtio_tablet().unwrap();
    m.attach_host_rng().unwrap();
    let trace = fw_trace::install(&m);
    let com = m.take_com1().unwrap();
    let mut log = vec![];
    let start = Instant::now();
    m.resume().unwrap();
    let banner = "UEFI Interactive Shell v2.2";
    while start.elapsed() < Duration::from_secs(30) && !m.is_stopped() {
        std::thread::sleep(Duration::from_millis(20));
        log.extend(com.try_iter());
        let output = String::from_utf8_lossy(&log);
        if output.contains(banner) || output.contains("Exception Type") {
            break;
        }
    }
    let stop = m.pause();
    log.extend(com.try_iter());
    let output = String::from_utf8_lossy(&log);
    eprintln!(
        "Debian 4 MiB OVMF, WHP {:?}, {stop:?}, COM1 {} bytes\n{output}",
        start.elapsed(),
        log.len()
    );
    let mut windows = vec![];
    for (slot, id, class, size) in DEVICES.into_iter().chain([
        (VirtioGpu, 0x1050_1af4, 0x038000, 0x8000),
        (VirtioInputKeyboard, 0x1052_1af4, 0x098000, 0x8000),
        (VirtioInputTablet, 0x1052_1af4, 0x098000, 0x8000),
        (VirtioRng, 0x1044_1af4, 0x00ff00, 0x8000),
    ]) {
        let c = cfg(slot);
        let actual = reg(&m, c);
        let cmd = reg(&m, c + 4) & 0xffff;
        let bar = u64::from(reg(&m, c + 16) & !15) | (u64::from(reg(&m, c + 20)) << 32);
        eprintln!(
            "00:{:02x}.0 {:04x}:{:04x} BAR0={bar:#x} size={size:#x} cmd={cmd:#06x}",
            slot as u8,
            actual & 65535,
            actual >> 16
        );
        assert_eq!(actual, id);
        assert_eq!(reg(&m, c + 8) >> 8, class);
        windows.push((bar, size, cmd));
    }
    assert_eq!(stop.unwrap(), VcpuRunControl::Stop);
    assert!(output.contains(banner) && !output.contains("Exception Type"));
    windows.sort();
    let mut end = 0x4000_0000;
    let snapshot = m.bus().snapshot().unwrap();
    for (base, size, cmd) in windows {
        assert!(base >= end && base.is_multiple_of(size));
        end = base + size;
        assert!(end <= 0xe000_0000 || (base >= window.base && end <= window.base + window.size));
        assert_eq!(cmd & 6, 6);
        assert!(
            snapshot
                .mmio()
                .entries()
                .iter()
                .any(|e| e.base.0 == base && e.size == size)
        );
    }
    drop(snapshot);
    let fw = trace.lock().unwrap();
    eprintln!("fw_cfg selectors {:x?}", fw.reads);
    assert!((0x20..=0x25).all(|i| fw.reads.contains(&i)));
    m.close().unwrap();
}
