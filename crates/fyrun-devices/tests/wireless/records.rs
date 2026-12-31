use fyrun_devices::wireless::{awdl, station::*};
#[test]
fn station_requests_exact_offsets_and_headers() {
    let records = [
        Request::Scan(b"abc"),
        Request::ScanStop,
        Request::Join {
            ssid: b"N",
            bssid: [5; 6],
            security: 1,
            key_kind: 1,
            key: &[7; 32],
        },
        Request::Leave,
        Request::Power(3),
        Request::Address([6; 6]),
    ];
    for (i, r) in records.into_iter().enumerate() {
        let mut b = r.encode(0x12345678).unwrap();
        let n = [52, 16, 124, 16, 20, 24][i];
        assert_eq!(
            &b[..16],
            &[
                i as u8 + 1,
                0,
                0,
                0,
                n,
                0,
                0,
                0,
                120,
                86,
                52,
                18,
                0,
                0,
                0,
                0
            ]
        );
        assert_eq!(b.len(), n as usize);
        if i == 2 {
            assert_eq!(&b[48..60], &[5, 5, 5, 5, 5, 5, 1, 1, 1, 32, 0, 0]);
            assert_eq!(&b[60..92], &[7; 32]);
            assert_eq!(&b[92..], &[0; 32])
        }
        assert!(Request::decode(&b).unwrap() == (0x12345678, r));
        b[12] = 1;
        assert!(Request::decode(&b).is_err())
    }
}
#[test]
fn station_network_quality_and_ie_lengths() {
    let n = Network {
        ssid: b"Net".to_vec(),
        bssid: [7; 6],
        band: 2,
        channel: 44,
        center: 42,
        width: 80,
        signal: -31,
        noise: -90,
        beacon_interval: 100,
        capability: 17,
        elements: vec![0xab; 2048],
    };
    let q = Quality {
        transmit_kbps: 12345,
        receive_kbps: 3,
        signal: -25,
        noise: -78,
        width: 160,
        phy: 3,
        mcs: 11,
        streams: 2,
        short_guard: true,
    };
    let events = [
        Event::Network(n.clone()),
        Event::ScanDone {
            status: 1,
            count: 2,
        },
        Event::JoinFailed(3),
        Event::LinkUp(n, q.clone()),
        Event::Quality(q),
        Event::Ready,
        Event::LinkDown(2),
    ];
    for (i, e) in events.into_iter().enumerate() {
        let mut b = e.encode(5).unwrap();
        assert_eq!(b.len(), [2128, 24, 20, 2156, 36, 16, 108][i]);
        assert_eq!(b[0], [1, 2, 3, 4, 5, 6, 4][i]);
        assert_eq!(Event::decode(&b).unwrap(), (5, e));
        if i == 3 {
            assert_eq!(&b[62..72], &[3, 2, 44, 42, 80, 0, 225, 255, 166, 255]);
            assert_eq!(&b[76..80], &2048u32.to_le_bytes());
            assert_eq!(&b[88..92], &12345u32.to_le_bytes());
            assert_eq!(&b[108..], &[171; 2048]);
            b[76] = 1;
            assert!(Event::decode(&b).is_err())
        }
        assert!(Event::decode(&b[..b.len() - 1]).is_err())
    }
}
#[test]
fn awdl_requests_all_kinds() {
    use awdl::{Channel, Request as R};
    let ch = Channel {
        channel: 149,
        band: 2,
        width: 80,
    };
    let items = [
        R::Power {
            on: true,
            address: [1; 6],
        },
        R::Template {
            period: 64,
            records: &[1; 1828],
        },
        R::Repeat {
            offset: 13,
            windows: 7,
            records: &[2; 1200],
        },
        R::Send {
            to: [255; 6],
            subtype: 3,
            when: 1,
            window: 8,
            offset: 9,
            within: 10,
            records: &[4; 1200],
        },
        R::Role {
            role: 2,
            master: [1; 6],
            top: [2; 6],
            top_metric: 3,
            metric: 4,
            election: 5,
            depth: 6,
            flags: 7,
        },
        R::Sequence {
            master: ch,
            windows: [ch; 16],
        },
    ];
    for (i, r) in items.into_iter().enumerate() {
        let b = r.encode(3).unwrap();
        assert_eq!(b[0], i as u8 + 1);
        assert_eq!(b.len(), [28, 1848, 1224, 1236, 44, 84][i]);
        if i == 3 {
            assert_eq!(&b[22..36], &[3, 1, 8, 0, 0, 0, 9, 0, 0, 0, 10, 0, 0, 0])
        }
        assert_eq!(R::decode(&b).unwrap(), (3, r));
        assert!(R::decode(&b[..15]).is_err())
    }
    assert!(
        R::Template {
            period: 1,
            records: &[0; 1829]
        }
        .encode(1)
        .is_err()
    )
}
#[test]
fn awdl_events_clock_padding_and_frame_body() {
    use awdl::{Channel, Event as E};
    let c = Channel {
        channel: 44,
        band: 2,
        width: 80,
    };
    let events = [
        E::State {
            state: 2,
            address: [9; 6],
        },
        E::Frame {
            time: 0x123456789,
            channel: c,
            signal: -33,
            from: [3; 6],
            flags: 3,
            body: vec![1; 2304],
        },
        E::Clock {
            now: 10,
            start: 4,
            window: 3,
            master: [1; 6],
            windows: [c; 16],
        },
        E::Sent(2),
    ];
    for (i, e) in events.into_iter().enumerate() {
        let mut b = e.encode(9).unwrap();
        assert_eq!(b.len(), [28, 2344, 112, 20][i]);
        assert_eq!(b[0], i as u8 + 1);
        assert_eq!(E::decode(&b).unwrap(), (9, e));
        if i == 2 {
            assert_eq!(&b[104..], &[44, 2, 80, 0, 0, 0, 0, 0]);
            b[111] = 1;
            assert!(E::decode(&b).is_err())
        }
    }
}
