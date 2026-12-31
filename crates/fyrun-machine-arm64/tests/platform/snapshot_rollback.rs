#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use fyrun_gpu_reims::MockEvent::{self, Load, Quiesce, Resume, Save};
use fyrun_machine_arm64::platform::snapshot::{
    PAGE, load_snapshot, load_snapshot_with_cap, save_snapshot,
};
use fyrun_types::{Gpa, GuestMemory, VmStateCodec, VmmError};

fn assert_continuous_pause(events: &[MockEvent], loads: usize) {
    // GPU load may save an internal backup. Only count real stops, loads and restarts.
    assert!(events.starts_with(&[Quiesce, Save]), "{events:?}");
    let lifecycle: Vec<_> = events
        .iter()
        .copied()
        .filter(|e| matches!(e, Quiesce | Load | Resume))
        .collect();
    let mut expected = vec![Quiesce];
    expected.extend(std::iter::repeat_n(Load, loads));
    expected.push(Resume);
    assert_eq!(lifecycle, expected);
}

#[test]
fn capture_refusal_resumes_the_quiesced_prefix() {
    let machine = build_machine(4, 1);
    let cpu = machine.initial_cpu_state();
    let gpu = machine.devices().gpu.mock_backend().unwrap();
    let start = gpu.events().len();
    let bytes = machine.save_vmstate(&cpu).unwrap();
    assert_eq!(&gpu.events()[start..], &[Quiesce, Save, Resume]);
    gpu.refuse_quiesce(true);
    let error = machine.restore_vmstate(&bytes).unwrap_err();
    assert!(
        error.to_string().contains("mock quiesce refused"),
        "{error}"
    );
    // NVMe sorts before the GPU. Its serializer accepts only a paused controller.
    let nvme = &machine.devices().nvme;
    assert!(nvme.device_kind() < machine.devices().gpu.device_kind());
    assert!(nvme.save_to(&mut std::io::sink()).is_err());
    gpu.refuse_quiesce(false);
    assert_eq!(machine.restore_vmstate(&bytes).unwrap(), cpu);
}

#[test]
fn invalid_ranges_and_late_pci_failure_preserve_ram_and_devices() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .join(".debug")
        .join(format!("r2-restore-{}.snapshot", std::process::id()));
    let mut machine = build_machine(4, 1);
    let cpu = machine.initial_cpu_state();
    let mem = machine.memory().clone();
    mem.write_gpa(Gpa(RESULT_PA), &[0x55; PAGE]).unwrap();
    mem.write_gpa(Gpa(SCRATCH_PA), &[0x88; PAGE]).unwrap();
    save_snapshot(&machine, std::slice::from_ref(&cpu), &path).unwrap();
    let mut snapshot = std::fs::read(&path).unwrap();
    machine.write_u32(GICD_CTLR, 0x32).unwrap();
    let old_state = machine.save_vmstate(&cpu).unwrap();
    let mut old = vec![0; 4 << 20];
    mem.write_gpa(Gpa(RESULT_PA - 20), &[0xa5; PAGE + 20])
        .unwrap();
    mem.write_gpa(Gpa(SCRATCH_PA), &[0; PAGE]).unwrap();
    mem.read_gpa(Gpa(RAM_BASE), &mut old).unwrap();
    let check = || {
        let mut actual = vec![0; old.len()];
        mem.read_gpa(Gpa(RAM_BASE), &mut actual).unwrap();
        assert!(actual == old, "guest RAM changed on rejected restore");
        assert_eq!(machine.save_vmstate(&cpu).unwrap(), old_state);
    };
    for invalid in [
        (RAM_BASE - 1, 1),
        (RAM_BASE + (4 << 20) - 1, 2),
        (RESULT_PA, usize::MAX),
    ] {
        let error = load_snapshot(&machine, &path, &[(RESULT_PA, PAGE), invalid]).unwrap_err();
        assert!(error.to_string().contains("zero range outside RAM"));
        check();
    }

    // Corrupt the last codec's slot count, keeping the envelope and sparse pages valid.
    let vm_len = u64::from_le_bytes(snapshot[28..36].try_into().unwrap()) as usize;
    let pci = snapshot[..36 + vm_len]
        .windows(4)
        .rposition(|s| s == b"pci0")
        .unwrap();
    let count = pci + 4 + 4 + 8; // instance ID, version, payload length
    let valid_count = snapshot[count..count + 4].to_vec();
    snapshot[count..count + 4].copy_from_slice(&33u32.to_le_bytes());
    std::fs::write(&path, &snapshot).unwrap();
    let ranges = [(RESULT_PA - 13, PAGE + 30), (RESULT_PA, 2 * PAGE)];
    let error = load_snapshot(&machine, &path, &ranges).unwrap_err();
    assert!(
        error.to_string().contains("invalid PCI slot count"),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("rolled back to pre-restore state")
    );
    check();

    snapshot[count..count + 4].copy_from_slice(&valid_count);
    std::fs::write(&path, &snapshot).unwrap();
    let result = load_snapshot(&machine, &path, &ranges);
    std::fs::remove_file(path).unwrap();
    assert_eq!(result.unwrap(), [cpu]);
    let mut actual = vec![0; 20 + 2 * PAGE];
    mem.read_gpa(Gpa(RESULT_PA - 20), &mut actual).unwrap();
    assert_eq!(&actual[..7], &[0xa5; 7]);
    assert_eq!(&actual[7..20], &[0; 13]);
    assert_eq!(&actual[20..20 + PAGE], &[0x55; PAGE]);
    assert_eq!(&actual[20 + PAGE..], &[0x88; PAGE]);
}

// Queue a Get Features command with bus mastering off so the source never
// services it. Enable BME in the saved v1 device section for resume on load.
fn enable_pending_nvme(snapshot: &mut [u8]) {
    let start = snapshot.windows(4).position(|w| w == b"NVM1").unwrap();
    let section = &mut snapshot[start..start + 1076];
    let (payload, checksum) = section.split_at_mut(1072);
    assert_eq!(payload[27], 2);
    payload[27] |= 4;
    let mut crc = u32::MAX;
    for &byte in payload.iter() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    checksum.copy_from_slice(&(!crc).to_le_bytes());
}

#[test]
fn pci_commit_failure_cannot_publish_nvme_completion_outside_sparse_ram() {
    const BAR: u64 = PCI_MMIO_PA + 0x100_0000;
    const SQ: u64 = RESULT_PA;
    const CQ: u64 = SCRATCH_PA;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .join(".debug")
        .join(format!("r2-nvme-{}.snapshot", std::process::id()));
    let mut source = build_machine(4, 1);
    source.write_u32(ecam(0xa, 0, 0x10), BAR as u32).unwrap();
    source.write_u16(ecam(0xa, 0, 4), 2).unwrap();
    source.write_u32(BAR + 0x24, 0x0003_0003).unwrap();
    source.write_u64(BAR + 0x28, SQ).unwrap();
    source.write_u64(BAR + 0x30, CQ).unwrap();
    source.write_u32(BAR + 0x14, 0x0046_0001).unwrap();
    assert_eq!(source.read_u32(BAR + 0x1c).unwrap(), 1);
    source.write_u32(SQ, 0xabcd_000a).unwrap();
    source.write_u32(SQ + 40, 7).unwrap();
    source.write_u32(BAR + 0x1000, 1).unwrap();
    assert_eq!(source.read_u64(CQ + 8).unwrap(), 0);
    save_snapshot(&source, &[source.initial_cpu_state()], &path).unwrap();
    drop(source);
    let mut bytes = std::fs::read(&path).unwrap();
    enable_pending_nvme(&mut bytes);
    std::fs::write(&path, bytes).unwrap();

    let mut target = build_machine(4, 1);
    let cpu = target.initial_cpu_state();
    let mem = target.memory().clone();
    mem.write_gpa(Gpa(SQ), &[0x33; PAGE]).unwrap();
    // The source CQ page was all zeros and is absent from the sparse file.
    mem.write_gpa(Gpa(CQ), &[0x5a; PAGE]).unwrap();
    let mut before = vec![0; 4 << 20];
    mem.read_gpa(Gpa(RAM_BASE), &mut before).unwrap();
    let state = target.save_vmstate(&cpu).unwrap();
    let gpu = target.devices().gpu.mock_backend().unwrap().clone();
    let start = gpu.events().len();
    let conflict = target
        .bus()
        .register_mmio(Gpa(BAR), PAGE as u64, target.devices().nvme.clone())
        .unwrap();
    let error = load_snapshot(&target, &path, &[]).unwrap_err().to_string();
    let failed_restore = gpu.events();
    assert!(error.contains("overlaps another MMIO region"), "{error}");
    assert!(
        error.contains("rolled back to pre-restore state"),
        "{error}"
    );
    let mut after = vec![0; before.len()];
    mem.read_gpa(Gpa(RAM_BASE), &mut after).unwrap();
    assert_eq!(target.read_u64(CQ + 8).unwrap(), 0x5a5a_5a5a_5a5a_5a5a);
    assert!(before == after, "failed PCI commit changed guest RAM");
    assert_eq!(target.save_vmstate(&cpu).unwrap(), state);

    target.bus().unregister_mmio(conflict).unwrap();
    let retry = gpu.events().len();
    let loaded = load_snapshot(&target, &path, &[]);
    std::fs::remove_file(path).unwrap();
    assert_continuous_pause(&failed_restore[start..], 2);
    assert_continuous_pause(&gpu.events()[retry..], 1);
    assert_eq!(loaded.unwrap(), [cpu]);
    assert_eq!(target.read_u16(CQ + 12).unwrap(), 0xabcd);
    assert_eq!(target.read_u16(CQ + 14).unwrap(), 1);
}

#[test]
fn oversized_vmstate_allocation_is_fallible_even_with_unlimited_cap() {
    let machine = build_machine(4, 1);
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .join(".debug")
        .join(format!("r2-capacity-{}.snapshot", std::process::id()));
    // usize::MAX exceeds Vec's isize::MAX bound without requesting physical RAM.
    let mut header = b"RVMMAR64".to_vec();
    header.extend(1u32.to_le_bytes());
    header.extend(RAM_BASE.to_le_bytes());
    header.extend(machine.config().platform.ram_size.to_le_bytes());
    header.extend(u64::MAX.to_le_bytes());
    std::fs::write(&path, header).unwrap();
    let result = load_snapshot_with_cap(&machine, &path, &[], u64::MAX);
    std::fs::remove_file(path).unwrap();
    assert!(
        matches!(result, Err(VmmError::VmState(e)) if e.contains("snapshot buffer allocation"))
    );
}
