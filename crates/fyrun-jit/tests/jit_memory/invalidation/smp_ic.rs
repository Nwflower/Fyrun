use super::*;

fn engines(
    b: &Bus,
    hub: Option<Arc<TlbiBroadcast>>,
    tlbi_on_ic: Option<u64>,
) -> [Tier1JitEngine<HookBus>; 2] {
    let cache = Arc::new(SharedCodeCache::new(1 << 20).unwrap());
    let monitor = ExclusiveMonitor::shared(2);
    let bus = LeaseBus::from_bus(b);
    [0, 1].map(|id| {
        let platform = HookBus {
            bus: bus.clone(),
            hub: hub.clone(),
            smp: Arc::new(AtomicBool::new(true)),
            monitor: monitor.clone(),
            writes: Arc::new(AtomicU64::new(0)),
            ic_on_fetch: None,
            tlbi_on_ic,
        };
        Tier1JitEngine::new_shared(default_macos_config(), platform, id, cache.clone()).unwrap()
    })
}

#[test]
fn shared_ic_ivau_broadcasts_once_for_256_lines_even_after_code_eviction() {
    for compiled in [false, true] {
        let (mut b, mut s) = mapped_16k(0x60000);
        pte(&mut b, 0xc000, 0x24000, 0x34407);
        put_words(&mut b, 0x34000, &[ADD1, RET]);
        put_words(
            &mut b,
            0x20000,
            &[IC_X1, 0x9101_0021, 0xf100_0442, 0x54ff_ffa1, DSB, ISB],
        );
        (s.x[1], s.x[2]) = (0x24000, 256);
        let hub = TlbiBroadcast::shared();
        let [mut peer, mut jit] = engines(&b, Some(hub.clone()), None);
        let mut vm =
            Interpreter::new(default_macos_config(), TranslationMode::SoftTlb, b, 1).unwrap();
        vm.replace_state(s.clone()).unwrap();
        jit.replace_state(s.clone()).unwrap();
        s.pc = 0x24000;
        peer.replace_state(s).unwrap();
        if compiled {
            assert_eq!(peer.run(2).unwrap().retired, 2);
        }
        for n in [1, 255 * 4 + 3 + 2] {
            assert_eq!(jit.run(n).unwrap(), vm.run(n).unwrap());
            assert_eq!(jit.state(), vm.state());
            assert_eq!(jit.stats().slow_steps, 1);
            assert_eq!(jit.stats().cache_flushes, u64::from(compiled));
            assert_eq!(hub.ic_epoch(), 1);
        }
        assert_eq!((jit.state().x[1], jit.state().x[2]), (0x28000, 0));
    }
}

#[test]
fn shared_ic_ivau_loses_clean_tag_on_peer_publish_and_observes_patch() {
    for patch in [false, true] {
        let (mut b, mut s) = mapped_16k(0x60000);
        pte(&mut b, 0xc000, 0x24000, 0x34407);
        // Code in the last 4 KiB slice must protect the entire 16 KiB mapping.
        put_words(&mut b, 0x37000, &[ADD1, RET]);
        put_words(&mut b, 0x20000, &[LDR6, IC_X1]);
        let next = if patch {
            // Prime the writer's own target too, then STR W5,[X1] and DC CVAU.
            put_words(&mut b, 0x20008, &[BLR9, 0xb900_0025, 0xd50b_7b21, DSB]);
            0x20018
        } else {
            // Only the peer publication can force a miss.
            0x20008
        };
        put_words(&mut b, next, &[IC_X1, IC_X1, DSB, ISB, BLR9]);
        put_words(&mut b, 0x20080, &[BLR9, BLR9]);
        (s.x[1], s.x[4], s.x[5], s.x[9]) = (0x27000, 0x24000, ADD7.into(), 0x27000);
        let hub = TlbiBroadcast::shared();
        let [mut reader, mut writer] = engines(&b, Some(hub.clone()), None);
        writer.replace_state(s.clone()).unwrap();
        s.pc = 0x20080;
        reader.replace_state(s).unwrap();
        assert_eq!(writer.run(2).unwrap().retired, 2);
        assert_eq!((writer.stats().slow_steps, hub.ic_epoch()), (1, 0));
        assert_eq!(reader.run(3).unwrap().retired, 3);
        assert_eq!(reader.state().x[0], 1);
        if patch {
            assert_eq!(writer.run(6).unwrap().retired, 6);
            assert_eq!(writer.state().x[0], 1);
        }
        assert_eq!(writer.stats().cache_flushes, u64::from(patch));
        let before = writer.stats().slow_steps;
        assert_eq!(writer.run(1).unwrap().retired, 1);
        assert_eq!(writer.stats().cache_flushes, 1 + u64::from(patch));
        assert_eq!(writer.run(3).unwrap().retired, 3);
        assert_eq!((writer.stats().slow_steps - before, hub.ic_epoch()), (1, 1));
        let delta = if patch { 7 } else { 1 };
        assert_eq!(reader.run(3).unwrap().retired, 3);
        assert_eq!(reader.state().x[0], 1 + delta);
        assert_eq!(writer.run(3).unwrap().retired, 3);
        assert_eq!(writer.state().x[0], u64::from(patch) + delta);
    }
}

#[test]
fn shared_ic_ivau_cannot_refill_across_targeted_tlbi() {
    let (mut b, mut s) = mapped_16k(0x60000);
    pte(&mut b, 0xc000, 0x24000, 0x34407);
    put_words(&mut b, 0x20000, &[IC_X1, LDR6]);
    put_u64(&mut b, 0x34000, 1);
    put_u64(&mut b, 0x38000, 2);
    (s.x[1], s.x[4]) = (0x24000, 0x24000);
    // Inject the TLBI after translation and before the JIT's slow-step replay.
    let [mut jit, _peer] = engines(&b, Some(TlbiBroadcast::shared()), Some(s.x[1]));
    jit.replace_state(s).unwrap();
    assert_eq!(jit.run(1).unwrap().retired, 1);
    let mut lease = jit.platform().bus.clone();
    lease
        .write(Gpa(0xc000 + 9 * 8), &0x38407u64.to_le_bytes())
        .unwrap();
    assert_eq!(jit.run(1).unwrap().retired, 1);
    assert_eq!((jit.state().x[6], jit.stats().slow_steps), (2, 2));
}

#[test]
fn shared_smp_without_broadcast_hub_stays_slow() {
    let (mut b, mut s) = mapped_16k(0x60000);
    pte(&mut b, 0xc000, 0x24000, 0x34407);
    put_words(&mut b, 0x20000, &[LDR6, IC_X1, IC_X1]);
    (s.x[1], s.x[4]) = (0x24000, 0x24000);
    let [mut jit, _peer] = engines(&b, None, None);
    jit.replace_state(s).unwrap();
    assert_eq!(jit.run(3).unwrap().retired, 3);
    assert_eq!(jit.stats().slow_steps, 3);
}
