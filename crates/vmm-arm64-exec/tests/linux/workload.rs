//! Rebuild the original Linux payloads and pin their FNV-1a digests.
use crate::common::Bus;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
use std::time::{Duration, Instant};
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
use vmm_arm64_exec::jit::{JitStats, Tier1JitEngine};
use vmm_arm64_exec::*;

const IMAGE: u64 = 0x4008_0000;
const OFF: [u32; 4] = [0x52800100, 0x72b08000, 0xd4000002, 0x14000000];

// Output of the unmodified build_mmu_payload at c2cf86d, in loop order below.
pub const CHECKS: [u64; 12] = [
    0x13cad6744d4e6701,
    0x330c0385538cc341,
    0x1ecb4299ccaa5cb3,
    0x63ad1c9d21ad0973,
    0x8433a3c70c17cdad,
    0x224e94d220786d6d,
    0x2fff6965808d5e2f,
    0xd893df17da6a7f6f,
    0x013909e93ca6ecc5,
    0xb593b3389a663505,
    0xc76b336d88d69ec2,
    0xe480bade8da29f82,
];

fn tables(page: usize) -> Vec<u8> {
    let mut bytes = vec![0; 2 * page];
    let shift = page.trailing_zeros();
    let stride = shift - 3;
    let mut map = |va: u64, pa: u64, flags: u64| {
        let mut table = page;
        for level in (0..=2).rev() {
            let index = (va >> (shift + level * stride)) as usize & (page / 8 - 1);
            let slot = table + 8 * index;
            if level == 0 {
                bytes[slot..slot + 8].copy_from_slice(&(pa | flags | 3).to_le_bytes());
                break;
            }
            let mut entry = u64::from_le_bytes(bytes[slot..slot + 8].try_into().unwrap());
            if entry == 0 {
                entry = IMAGE + bytes.len() as u64 + 3;
                bytes[slot..slot + 8].copy_from_slice(&entry.to_le_bytes());
                bytes.resize(bytes.len() + page, 0);
            }
            table = ((entry & !3) - IMAGE) as usize;
        }
    };
    let page = page as u64;
    let xn = 3 << 53;
    map(IMAGE, IMAGE, (1 << 54) | 0x784);
    map(0x09000000, 0x09000000, xn | 0x600);
    map(0x41000000 - page, 0x41000000 - page, xn | 0x704);
    for i in 0..256 {
        let pa = 0x42000000 + i * page;
        map(pa, pa, xn | 0x704);
        map((1 << 36) + i * page, pa, xn | 0x704);
    }
    bytes
}

fn image(page: usize, mixed: bool, full: bool, count: u32, prefix: &str) -> Vec<u8> {
    let mut bytes = tables(page);
    let size = bytes.len() as u64;
    let header = [
        0xd503201f_14000010u64,
        0x80000,
        size,
        if page == 4096 { 2 } else { 4 },
        0,
        0,
        0,
        0x644d5241,
    ];
    let root = 0xd2800000 | (page as u32) << 5;
    let tcr = if page == 4096 { 0xd286a322 } else { 0xd296a322 };
    // Register setup, TLBI and readback checks. The failure paths issue HVC without UART.
    let mut w = vec![
        0xd29fe000, 0xd518a200, tcr, 0xf2b01322, 0xf2c00042, 0xd5182042, root, 0xf2a80100,
        0xd5182000, 0xd5033f9f, 0xd5033fdf, 0xd508871f, 0xd5033f9f, 0xd5033fdf, 0xd5381000,
        0xd28200a1, 0xf2b00001, 0xaa010000, 0xd5181000, 0xd5033fdf, 0xd5381000, 0xd28200a1,
        0x8a010000, 0xeb01001f, 0x540000a0,
    ];
    w.extend(OFF);
    w.extend([0xd5382040, 0xeb02001f, 0x540000a0]);
    w.extend(OFF);
    // Seed descending page values through the identity mapping.
    w.extend([
        root | 15,
        0xd280000a,
        0xf2a8400a,
        0xaa0a03ec,
        0xd280200d,
        0xf900018d,
        0x8b0f018c,
        0xf10005ad,
        0x54ffffa1,
        0xd5033f9f,
    ]);
    if mixed {
        w.extend([
            0xd2800000, 0xf2a00600, 0xd5181040, 0xd5033fdf, 0xd29ffe01, 0xf2a81fe1, 0x9100003f,
            0xd2800018,
        ]);
    }
    w.extend([
        0xd2800009,
        0xf2c00209,
        0xd280000b | (count << 5),
        0xaa0903ec,
        0xd280200d,
        0xf940018e,
    ]);
    if mixed {
        // Indirect branch table, NEON update, PAC/AUT and CNTVCT_EL0.
        w.extend([
            0xf90003ee,
            0x924001a0,
            0xd503201f,
            0x10000070,
            0xf8607a11,
            0xd61f0220,
            0x40080158,
            0,
            0x40080160,
            0,
            0xd2800023,
            0x14000003,
            0xd2800063,
            0x14000001,
            0xf94003ee,
            0x4e040dc0,
            0x4e040c61,
            0x4ea18400,
            0x0e043c0e,
            0xaa0c03fe,
            if full { 0xdac103fe } else { 0xd503233f },
            0xca0c03c0,
            0xaa000318,
            if full { 0xdac113fe } else { 0xd50323bf },
            0xeb0c03df,
            0x540000a0,
        ]);
        w.extend(OFF);
        w.push(0xd53be041);
    } else {
        w.push(0x910005ce);
    }
    w.extend([
        0xf900018e,
        0x8b0f018c,
        0xf10005ad,
        if mixed { 0x54fffba1 } else { 0x54ffff61 },
        0xf100056b,
        if mixed { 0x54fffb21 } else { 0x54fffee1 },
        0xd5033f9f,
    ]);
    if mixed {
        w.extend([0xeb1f031f, 0x540000a0 | u32::from(full)]);
        w.extend(OFF);
    }
    // Sum the original aliases. Only the prefix is emitted as fixed text.
    w.extend([
        0xd2800008, 0xaa0a03ec, 0xd280200d, 0xf940018e, 0x8b0e0108, 0x8b0f018c, 0xf10005ad,
        0x54ffff81, 0xd2a12013,
    ]);
    let uart = |b: u8| [0x52800014 | (u32::from(b) << 5), 0xb9000274];
    w.extend(prefix.bytes().flat_map(uart));
    for bit in (0..64u32).step_by(4).rev() {
        w.extend([
            0xd3400114 | (bit << 16) | ((bit + 3) << 10),
            0xf1002a9f,
            0x54000043,
            0x91009e94,
            0x9100c294,
            0xb9000274,
        ]);
    }
    w.extend(uart(10));
    w.extend(OFF);
    let code: Vec<_> = header
        .into_iter()
        .flat_map(u64::to_le_bytes)
        .chain(w.into_iter().flat_map(u32::to_le_bytes))
        .collect();
    assert!(code.len() < page);
    bytes[..code.len()].copy_from_slice(&code);
    bytes
}

pub const KINDS: [(&str, usize); 3] = [
    ("MmuTlbWalk4K", 4),
    ("MmuTlbWalk16K", 16),
    ("XnuMixedTrace", 16),
];
pub const POLICIES: [PauthPolicy; 2] = [PauthPolicy::FullQarma5, PauthPolicy::NullCompat];

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
type Comparison = (Duration, Duration, u64, JitStats);
#[cfg(not(all(target_arch = "x86_64", any(windows, target_os = "linux"))))]
type Comparison = ();

pub fn compare(kind: usize, policy: usize, count: u32) -> Comparison {
    let index = 4 * kind + 2 * policy + usize::from(count == 3);
    let (name, kib) = KINDS[kind];
    let policy = POLICIES[policy];
    let mixed = kind == 2;
    let full = policy == PauthPolicy::FullQarma5;
    let prefix = format!("E003:MMU=ON:TG={kib}K:{name}:{policy:?}:SUM=");
    let bytes = image(kib * 1024, mixed, full, count, &prefix);
    if matches!(count, 1 | 3) {
        let hash = bytes.iter().fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
        });
        assert_eq!(hash, CHECKS[index]);
    }
    let config = Arm64ExecConfig {
        pauth_policy: policy,
        jit_code_cache_mib: 16,
        ..default_macos_config()
    };
    let mut bus = Bus::new(36 << 20);
    bus.start = 0x40000000;
    bus.ram[0x80000..0x80000 + bytes.len()].copy_from_slice(&bytes);
    let state = CpuState {
        pc: IMAGE,
        ..Default::default()
    };
    let mut vm = Interpreter::new(config, TranslationMode::SoftTlb, bus.clone(), 0).unwrap();
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    let mut jit = Tier1JitEngine::new(config, crate::common::LeaseBus::from_bus(&bus), 0).unwrap();
    vm.replace_state(state.clone()).unwrap();
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    jit.replace_state(state.clone()).unwrap();
    let budget = 10000 + u64::from(count) * 10000;
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    let start = Instant::now();
    let a = vm.run(budget).unwrap();
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    let interpreter = start.elapsed();
    if matches!(count, 1 | 3) {
        let mut uncached = Interpreter::new(config, TranslationMode::Uncached, bus, 0).unwrap();
        uncached.replace_state(state).unwrap();
        assert_eq!(uncached.run(50000).unwrap(), a);
        assert_eq!(uncached.state(), vm.state());
        assert_eq!(uncached.stats().exceptions, 0);
        assert_eq!(vm.stats().exceptions, 0);
        assert_eq!(vm.state().x[24] != 0, full && mixed);
        assert_eq!(
            vm.platform().clocks,
            if mixed { u64::from(count) * 256 } else { 0 }
        );
        assert_eq!(uncached.platform().clocks, vm.platform().clocks);
        assert_eq!(uncached.platform().uart, vm.platform().uart);
        assert!(uncached.platform().ram == vm.platform().ram);
    }
    assert_eq!(a.reason, ExitReason::SystemOff);
    let expected = 32896 + count * if mixed { 512 } else { 256 };
    assert_eq!(
        vm.platform().uart,
        format!("{prefix}{expected:016x}\n").as_bytes()
    );
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    {
        let start = Instant::now();
        let b = jit.run(budget).unwrap();
        let native = start.elapsed();
        assert_eq!(a, b, "{prefix} count={count} {:?}", jit.state());
        assert_eq!(vm.state(), jit.state(), "{prefix} count={count}");
        assert!(
            vm.platform().ram == jit.platform().to_bytes(),
            "{prefix} RAM mismatch"
        );
        assert_eq!(vm.platform().uart, jit.platform().uart);
        assert_eq!(vm.platform().clocks, jit.platform().clocks);
        let stats = jit.stats();
        assert!(stats.native_retired > 0 && stats.fast_hits > 0 && stats.fast_misses > 0);
        (interpreter, native, b.retired, stats)
    }
}

#[test]
fn twelve_images_match_across_translation_modes() {
    for kind in 0..KINDS.len() {
        for policy in 0..POLICIES.len() {
            for count in [1, 3] {
                compare(kind, policy, count);
            }
        }
    }
}
