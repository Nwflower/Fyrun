use fyrun_host::{
    IpcAddress,
    wireless::{Reception as Rx, Transmission as Tx, *},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(8);
fn bus(tag: &str) -> (WirelessBusHub, IpcAddress) {
    let name = format!("rf-{tag}-{}", std::process::id());
    #[cfg(windows)]
    let addr = IpcAddress::local(&name).unwrap();
    #[cfg(target_os = "linux")]
    let addr = IpcAddress::UnixSocket(std::path::Path::new("../../.debug").join(name));
    (WirelessBusHub::bind(&addr).unwrap(), addr)
}
fn peer(addr: &IpcAddress, n: u8) -> WirelessBusPeer {
    WirelessBusPeer::connect(addr, [n; 6]).unwrap()
}
fn send(p: &WirelessBusPeer, tx: Tx) {
    assert!(p.try_send(tx).unwrap());
    p.flush(WAIT).unwrap();
}
fn wait<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(start.elapsed() < WAIT, "wireless timeout");
        thread::sleep(Duration::from_millis(2));
    }
}
fn recv(p: &WirelessBusPeer, q: Queue) -> Rx {
    wait(|| p.try_recv(q).unwrap())
}
fn h4(p: &WirelessBusPeer) -> Vec<u8> {
    let Rx::H4(b) = recv(p, Queue::Bluetooth) else {
        panic!()
    };
    b
}
fn scan(p: &WirelessBusPeer) {
    send(
        p,
        Tx::Scan {
            enabled: true,
            filter_duplicates: true,
        },
    );
}

#[test]
fn ble_scanners_late_join_no_echo_and_acl() {
    let (_hub, addr) = bus("ble");
    let (a, b, c) = (peer(&addr, 1), peer(&addr, 2), peer(&addr, 3));
    scan(&a);
    scan(&b);
    let mut beacon = vec![23, 0xff, 0x4c, 0, 5, 18];
    beacon.extend(0..18);
    let mut report = vec![4, 0x3e, 36, 2, 1, 0, 0];
    report.extend([1; 6]);
    report.push(24);
    report.extend(&beacon);
    report.push(214);
    let adv = Advertising {
        kind: 0,
        random: false,
        address: a.address(),
        channels: 7,
        interval: 160,
        data: beacon,
    };
    send(&a, Tx::Advertise(Some(adv)));
    assert_eq!(h4(&b), report);
    assert_eq!(a.try_recv(Queue::Bluetooth).unwrap(), None);
    assert_eq!(c.try_recv(Queue::Bluetooth).unwrap(), None);
    scan(&c);
    assert_eq!(h4(&c), report);
    send(&b, Tx::Connect(a.address()));
    let (central, peripheral) = (h4(&b), h4(&a));
    assert_eq!(&central[..8], &[4, 62, 19, 1, 0, 1, 0, 0]);
    assert_eq!(&peripheral[..8], &[4, 62, 19, 1, 0, 1, 0, 1]);
    assert_eq!(&peripheral[9..15], &b.address());
    let acl = vec![2, 1, 32, 7, 0, 3, 0, 4, 0, 0x0a, 1, 0];
    send(&a, Tx::Acl(acl.clone()));
    assert_eq!(h4(&b), acl);
    assert_eq!(h4(&a), [4, 0x13, 5, 1, 1, 0, 1, 0]);
    assert_eq!(c.try_recv(Queue::Bluetooth).unwrap(), None);
    assert!(a.try_send(Tx::Acl(vec![2, 1, 0, 6, 0])).is_err());
    drop(b);
    assert_eq!(h4(&a), [4, 5, 4, 0, 1, 0, 8]);
    let b = peer(&addr, 2);
    assert!(!b.stats().unwrap().connected_acl);
}

#[test]
fn awdl_discovery_data_action_and_clean_rebind() {
    let (hub, addr) = bus("awdl");
    let (a, b, c) = (peer(&addr, 4), peer(&addr, 6), peer(&addr, 8));
    let wakes = Arc::new(AtomicUsize::default());
    let w = wakes.clone();
    b.set_wake(Some(Arc::new(move |_| {
        w.fetch_add(1, Ordering::Relaxed);
    })))
    .unwrap();
    let ad = Announcement {
        mac: a.address(),
        sequence: [[6, 1, 20, 0]; 16],
        metric: 123,
        he: Some(vec![0; 21]),
    };
    send(&a, Tx::Subscribe(true));
    send(&a, Tx::Announce(ad.clone()));
    send(&b, Tx::Subscribe(true));
    assert_eq!(recv(&b, Queue::Management), Rx::Peer(ad));
    send(&c, Tx::Subscribe(true));
    assert!(matches!(recv(&c, Queue::Management), Rx::Peer(_)));
    send(
        &a,
        Tx::Action {
            to: b.address(),
            body: vec![3, 4],
        },
    );
    assert_eq!(
        recv(&b, Queue::Management),
        Rx::Action {
            from: a.address(),
            body: vec![3, 4]
        }
    );
    send(&a, Tx::Data(vec![22; 1518]));
    for p in [&b, &c] {
        assert_eq!(recv(p, Queue::Data), Rx::Data(vec![22; 1518]));
    }
    assert!(wakes.load(Ordering::Relaxed) >= 3);
    assert_eq!(c.try_recv(Queue::Management).unwrap(), None);
    assert_eq!(a.try_recv(Queue::Data).unwrap(), None);
    send(&c, Tx::Subscribe(false));
    send(&a, Tx::Data(vec![1; 14]));
    assert_eq!(recv(&b, Queue::Data), Rx::Data(vec![1; 14]));
    assert_eq!(c.try_recv(Queue::Data).unwrap(), None);
    drop((a, b, c, hub));
    let _again = WirelessBusHub::bind(&addr).unwrap();
}

#[test]
fn bounded_backpressure_and_hub_disconnect() {
    let (mut hub, addr) = bus("drops");
    let (a, b) = (peer(&addr, 1), peer(&addr, 2));
    send(&b, Tx::Subscribe(true));
    let batch = vec![Tx::Data(vec![3; 100]); CAPACITY];
    let transaction = a.stage().unwrap();
    assert!(a.try_batch(batch.clone()).unwrap());
    assert!(!a.try_batch(batch).unwrap());
    transaction.publish().unwrap();
    a.flush(WAIT).unwrap();
    assert_eq!(a.stats().unwrap().tx_full, 1);
    wait(|| {
        (b.stats().unwrap().hub_dropped + b.stats().unwrap().rx_dropped > 0)
            .then_some(())
            .or_else(|| {
                thread::sleep(Duration::from_millis(5));
                send(&a, Tx::Data(vec![4; 100]));
                None
            })
    });
    hub.shutdown().unwrap();
    wait(|| b.stats().err());
    assert!(a.shutdown().is_err());
    assert!(b.shutdown().is_err());
}

#[test]
fn aborted_publication_and_duplicate_address_are_isolated() {
    let (_hub, addr) = bus("rollback");
    let a = peer(&addr, 10);
    let b = peer(&addr, 12);
    assert!(WirelessBusPeer::connect(&addr, a.address()).is_err());
    send(&b, Tx::Subscribe(true));
    {
        let _aborted = a.stage().unwrap();
        assert!(a.try_send(Tx::Data(vec![0; 14])).unwrap());
    }
    send(&a, Tx::Data(vec![1; 14]));
    assert_eq!(recv(&b, Queue::Data), Rx::Data(vec![1; 14]));
    a.shutdown().unwrap();
    let replacement = peer(&addr, 10);
    send(&replacement, Tx::Data(vec![2; 14]));
    assert_eq!(recv(&b, Queue::Data), Rx::Data(vec![2; 14]));
}
