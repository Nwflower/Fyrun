use super::support::*;
use std::{
    sync::mpsc::{Sender, channel},
    thread::{self, JoinHandle},
    time::Duration,
};

const LIMIT: Duration = Duration::from_secs(10);

// Block a single callback after it is entered. The main thread can now
// perform a competing write before allowing the owner to return.
fn pause(
    h: &Arc<XhciController>,
    f: &Fabric,
    msi: bool,
    db: u64,
    value: u32,
) -> (Sender<()>, JoinHandle<Bus>) {
    let (entered, ready) = channel();
    let (release, wait) = channel();
    let hook = if msi { &f.on_irq } else { &f.on_read };
    *hook.lock().unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        wait.recv_timeout(LIMIT).unwrap();
    }));
    let h = h.clone();
    let owner = thread::spawn(move || h.mmio_write(db, &value.to_le_bytes()));
    ready.recv_timeout(LIMIT).unwrap();
    (release, owner)
}
fn finish((release, owner): (Sender<()>, JoinHandle<Bus>)) {
    release.send(()).unwrap();
    assert_eq!(owner.join().unwrap(), Bus::Handled);
}

#[test]
fn erdp_ack_during_msi_rearms_next_interrupt() {
    let (h, f) = new();
    init(&h, &f);
    h.config_write(0x92, 2, 0x8000).unwrap();
    ptr(&h, 0x3000, 0xfee0_0000);
    write(&h, 0x3008, 0x55);
    write(&h, 0x300c, 0);
    f.trb(CMD, 0, 0, kind(23));
    let owner = pause(&h, &f, true, DB, 0);
    assert_eq!(read(&h, INTR + 24) & 8, 8);
    ptr(&h, INTR + 24, EVENTS + 24);
    finish(owner);
    assert_eq!(read(&h, INTR + 24) as u64, EVENTS + 16);
    f.trb(CMD + 16, 0, 0, kind(23));
    write(&h, DB, 0);
    assert_eq!(f.msi.lock().unwrap().len(), 2);
    assert_eq!(f.cc(1), 1);
}
#[test]
fn command_doorbell_during_transfer_dma_is_drained() {
    let (h, f) = keyboard();
    h.key(8, 4, true).unwrap();
    f.trb(EP1, DATA, 8, kind(1) | IOC);
    f.trb(CMD + 48, 0, 0, kind(23));
    let owner = pause(&h, &f, false, DB + 4, 3);
    write(&h, DB, 0);
    finish(owner);
    assert_eq!(f.qword(EVENTS + 48), EP1);
    assert_eq!(f.qword(EVENTS + 64), CMD + 48);
    assert_eq!(f.event(4), kind(33));
}
#[test]
fn queued_tick_config_and_host_inputs_keep_order() {
    let (h, f) = keyboard();
    h.attach_tablet(9).unwrap();
    f.trb(EP1, DATA, 8, kind(1) | IOC);
    f.trb(EP1 + 16, DATA + 8, 8, kind(1) | IOC);
    let owner = pause(&h, &f, false, DB + 4, 3);
    h.key(8, 4, true).unwrap();
    h.advance_microframes(12).unwrap();
    h.pointer(9, 2, 32, 16, -1).unwrap();
    h.config_write(0x3c, 1, 21).unwrap();
    h.key(8, 4, false).unwrap();
    finish(owner);
    assert_eq!(read(&h, 0x1000), 400 + 12);
    assert_eq!(h.config_read(0x3c, 1).unwrap(), 21);
    assert_eq!(f.bytes::<8>(DATA), [0, 0, 4, 0, 0, 0, 0, 0]);
    assert_eq!(f.bytes::<8>(DATA + 8), [0; 8]);
    assert_eq!(f.cc(5), 1);
    assert_eq!(f.qword(EVENTS + 80), EP1 + 16);
    h.quiesce().unwrap();
    let mut saved = Vec::new();
    h.save_to(&mut saved).unwrap();
    assert!(saved.windows(8).any(|r| r == [2, 32, 0, 16, 0, 255, 0, 0]));
}
#[test]
fn quiesce_drains_accepted_doorbell_before_freezing() {
    let (h, f) = keyboard();
    f.trb(CMD + 48, 0, 0, kind(23));
    let owner = pause(&h, &f, false, DB + 4, 3);
    write(&h, DB, 0);
    let (entered, ready) = channel();
    let worker = h.clone();
    let guard = thread::spawn(move || {
        entered.send(()).unwrap();
        worker.quiesce()
    });
    ready.recv_timeout(LIMIT).unwrap();
    finish(owner);
    guard.join().unwrap().unwrap();
    assert_eq!(f.cc(3), 1);
    assert!(h.advance_microframes(1).is_err());
    h.save_to(&mut Vec::new()).unwrap();
    h.resume().unwrap();
    h.advance_microframes(1).unwrap();
}
