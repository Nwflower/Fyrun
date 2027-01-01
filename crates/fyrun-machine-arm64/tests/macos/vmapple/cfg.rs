use super::*;

#[test]
fn mapped_cfg_shares_writes_reset_and_board_state() {
    use fyrun_types::VmStateCodec;
    let m = Arm64Machine::new_with_backends(
        Arm64MachineConfig::vmapple(RAM),
        Arm64MachineBackends {
            vmapple_cfg_memory: true,
            vmapple_ecid: ECID,
            ..Default::default()
        },
    )
    .unwrap();
    let board = m.vmapple().unwrap();
    let at = Gpa(CFG + 24);
    let cpu = m.memory().acquire_lease(at, 16).unwrap();
    let mut buf = [0; 16];
    cpu.read(0, &mut buf).unwrap();
    assert_eq!(&buf[..8], &ECID.to_le_bytes());
    cpu.write(0, &[42; 16]).unwrap();
    assert_eq!(m.bus().mmio_read(at, &mut buf), BusAccessResult::Handled);
    assert_eq!(buf, [42; 16]);
    let mut saved = Vec::new();
    board.save_to(&mut saved).unwrap();
    assert_eq!(m.bus().mmio_write(at, &[99; 16]), BusAccessResult::Handled);
    m.memory().read_gpa(at, &mut buf).unwrap();
    assert_eq!(buf, [99; 16]);
    board.cfg.reset().unwrap();
    cpu.read(0, &mut buf).unwrap();
    assert_eq!(&buf[..8], &ECID.to_le_bytes());
    board
        .load_from(board.state_version(), &mut saved.as_slice())
        .unwrap();
    cpu.read(0, &mut buf).unwrap();
    assert_eq!(buf, [42; 16]);
    assert!(machine(vec![]).memory().acquire_lease(at, 1).is_err());
}
