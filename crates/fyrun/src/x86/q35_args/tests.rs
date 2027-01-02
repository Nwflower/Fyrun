use super::*;

#[test]
fn window_title_survives_consuming_the_apple_profile() -> Result<(), String> {
    for (flags, expected) in [
        (vec![], "FyRun"),
        (vec!["--apple-profile", "macos"], "Reims macOS"),
        (
            vec!["--window-title", "测试 guest", "--apple-profile", "macos"],
            "测试 guest",
        ),
    ] {
        let mut args = vec!["--kernel", "unused", "--window"];
        args.extend(flags);
        let raw = args.into_iter().map(String::from).collect::<Vec<_>>();
        let mut a = parse(&raw)?;
        a.apple.take();
        assert_eq!(a.window_title, expected);
    }
    Ok(())
}

#[test]
fn net_mac_overrides_all_host_modes() -> Result<(), String> {
    let bridge = if cfg!(windows) {
        "bridge:00112233-4455-6677-8899-aabbccddeeff"
    } else {
        "bridge:tap0"
    };
    for mode in ["nat", "switch:q35-test", bridge] {
        let raw = [
            "--kernel",
            "unused",
            "--net-mac",
            "02:AB:00:Cd:45:01",
            "--net-mode",
            mode,
        ]
        .map(String::from);
        let a = parse(&raw)?;
        let expected = Some([2, 0xab, 0, 0xcd, 0x45, 1]);
        assert_eq!(super::super::devices::guest_mac(&a.devices), expected);
        assert_eq!(a.devices.network.as_ref().map(|n| n.guest_mac), expected);
        if mode == "nat" {
            let devices = super::super::devices::open(&a.devices).map_err(|e| e.to_string())?;
            assert_eq!(devices.net.map(|(_, mac)| mac), expected);
        }
    }
    for bad in [
        "00:00:00:00:00:00",
        "ff:ff:ff:ff:ff:ff",
        "03:00:00:00:00:01",
        "2:0:3",
        "zz",
    ] {
        let raw = ["--kernel", "k", "--net-mac", bad].map(String::from);
        assert!(matches!(parse(&raw), Err(e) if e.contains("--net-mac")));
    }
    Ok(())
}

#[test]
fn extra_disks_keep_order_and_check_every_pair() -> Result<(), String> {
    let mut raw = [
        "--kernel",
        "k",
        "--nvme-extra",
        "a,ro",
        "--nvme",
        "sys",
        "--nvme-extra",
        "b",
        "--nvme-opencore",
        "oc",
        "--nvme-extra",
        "c,ro",
        "--nvme-extra",
        "d",
        "--virtio-blk",
        "blk",
    ]
    .map(String::from)
    .to_vec();
    let a = parse(&raw)?;
    let list: Vec<_> = a.nvme_disks().map(|(s, d)| (s as u8, d.ro)).collect();
    assert_eq!(
        list,
        [
            (10, false),
            (11, false),
            (21, true),
            (22, false),
            (23, true),
            (24, false)
        ]
    );
    assert_eq!(a.disk_pairs().count(), 21);
    raw.extend(["--nvme-extra", "e"].map(String::from));
    assert!(parse(&raw).is_err());
    for other in ["--nvme", "--nvme-opencore", "--nvme-extra", "--virtio-blk"] {
        let raw = ["--kernel", "k", "--nvme-extra", "a,ro", other, "a"].map(String::from);
        assert!(parse(&raw).is_err());
    }
    Ok(())
}

#[test]
fn backing_root_repeats_in_order() -> Result<(), Box<dyn std::error::Error>> {
    let roots = [std::env::temp_dir(), std::env::current_dir()?];
    let mut raw = ["--kernel", "k"].map(String::from).to_vec();
    let mut want = Vec::new();
    for root in roots {
        raw.extend(["--backing-root".into(), root.to_string_lossy().into_owned()]);
        want.push(root.canonicalize()?);
    }
    assert_eq!(parse(&raw)?.devices.backing_roots, want);
    Ok(())
}
