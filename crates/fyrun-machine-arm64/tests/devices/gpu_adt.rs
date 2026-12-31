//! Guest-side validation of the direct handoff and the native PCI interrupt path.
use super::fixture;
use crate::common::*;
use fixture::*;
use fyrun_arm64::ExitReason;
use fyrun_machine_arm64::Arm64Machine;
use fyrun_machine_arm64::platform::{
    AdtNode, Arm64MachineBackends, BootVideo, GITS_TRANSLATER_GPA, NativeArm64GpuLibrary,
    XnuBootSpec, XnuImage, pci_requester_id,
};
use fyrun_types::{Gpa, GuestMemory, VmStateCodec};
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;

const LOAD: u64 = RAM_BASE + 0x80000;
const ADT: u64 = RAM_BASE + 0x180000;
const ARGS: u64 = RAM_BASE + 0x1c0000;
const SIZE: u64 = 16 << 20;
const VIRT: u64 = 0xffff_ff80_0000_0000;

fn boot(data: &[u8]) -> XnuBootSpec<'_> {
    XnuBootSpec {
        image: XnuImage::Raw {
            data,
            load_gpa: LOAD,
            entry_gpa: LOAD,
        },
        virt_base: RAM_BASE,
        adt_gpa: ADT,
        boot_args_gpa: ARGS,
        command_line: "-v",
        random_seed: [0xa5; 64],
        ecid: 42,
        machine_type: 0x1234,
        boot_flags: 1,
        video: BootVideo {
            base: RAM_BASE + 0x400000,
            display: 1,
            stride: 4096,
            width: 1024,
            height: 768,
            depth: 32,
        },
    }
}

fn macho(data: &[u8]) -> Vec<u8> {
    let mut file = vec![0; 0x4000];
    for (at, value) in [
        (0, 0xfeed_facfu32),
        (4, 0x0100_000c),
        (12, 2),
        (16, 2),
        (20, 360),
        (32, 0x19),
        (36, 72),
        (88, 7),
        (92, 5),
        (104, 5),
        (108, 288),
        (112, 6),
        (116, 68),
    ] {
        file[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    file[40..46].copy_from_slice(b"__TEXT");
    let va = VIRT + (LOAD - RAM_BASE);
    for (at, value) in [
        (56, va),
        (64, 0x4000),
        (72, 0x4000),
        (80, data.len() as u64),
        (376, va + 4),
    ] {
        file[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    file.extend_from_slice(data);
    file
}

fn require(a: &mut Asm, reg: u8, value: u64) {
    a.mov_imm(15, value);
    a.cmp_reg(reg, 15);
    a.bcond(COND_NE, "fail");
}

fn guest() -> Vec<u8> {
    let mut a = Asm::new();
    a.nop(); // LC_UNIXTHREAD enters at the following instruction.
    a.ldr32(1, 0, 0);
    require(&mut a, 1, 0x0002_0002);
    a.ldr64(1, 0, 24);
    require(&mut a, 1, SIZE);
    a.ldr32(1, 0, 108);
    require(&mut a, 1, 0x762d);
    a.ldr64(1, 0, 96);
    a.ldr64(2, 0, 8);
    a.emit(0xcb02_0021); // sub x1,x1,x2
    a.ldr64(2, 0, 16);
    a.emit(0x8b02_0021); // add x1,x1,x2
    a.ldr32(10, 0, 104);
    a.emit(0x8b01_014a); // add x10,x10,x1 (tree end)
    a.mov_imm(3, 1);
    a.mov_imm(8, 0);
    // Preorder traversal. Each visited node consumes one pending node and
    // contributes its child count. Skip variable-width property data with padding.
    a.label("node");
    a.ldr32(2, 1, 0);
    a.ldr32(4, 1, 4);
    a.sub_imm(3, 3, 1);
    a.emit(0x8b04_0063); // add x3,x3,x4
    a.add_imm(1, 1, 8);
    a.mov_imm(7, 0);
    a.label("prop");
    a.cbz(2, "next", true);
    a.ldr32(4, 1, 32);
    a.ldr32(5, 1, 0);
    a.mov_imm(6, u32::from_le_bytes(*b"name").into());
    a.cmp_reg(5, 6);
    a.bcond(COND_NE, "check");
    a.ldr32(6, 1, 36);
    a.mov_imm(9, u32::from_le_bytes(*b"chos").into());
    a.cmp_reg(6, 9);
    a.bcond(COND_NE, "skip");
    a.ldr32(6, 1, 40);
    require(&mut a, 6, 0x6e65);
    a.mov_imm(7, 1);
    a.label("check");
    a.cbz(7, "skip", true);
    for (prefix, label, value, flag) in [
        (*b"boot", "seed", 0x762d, 1),
        (*b"rand", "aux", 0xa5a5_a5a5, 2),
        (*b"vmap", "skip", AUX_BASE, 4),
    ] {
        a.mov_imm(6, u32::from_le_bytes(prefix).into());
        a.cmp_reg(5, 6);
        a.bcond(COND_NE, label);
        a.ldr32(6, 1, 36);
        require(&mut a, 6, value);
        a.add_imm(8, 8, flag);
        a.b("skip");
        if label != "skip" {
            a.label(label);
        }
    }
    a.label("skip");
    a.add_imm(4, 4, 39);
    a.mov_imm(6, !3);
    a.and_reg(4, 4, 6);
    a.emit(0x8b04_0021); // add x1,x1,x4
    a.sub_imm(2, 2, 1);
    a.b("prop");
    a.label("next");
    a.cbnz(3, "node", true);
    a.cmp_reg(1, 10);
    a.bcond(COND_NE, "fail");
    require(&mut a, 8, 7);
    a.mov_imm(0, 0xc100_0000);
    a.hvc(0);
    a.cbnz(0, "fail", true);
    a.mov_imm(0, 0xc100_0003);
    a.smc(0);
    require(&mut a, 0, u64::MAX);
    a.mov_imm(1, UART_DR);
    a.mov_imm(2, b'K'.into());
    a.str32(2, 1, 0);
    hvc_system_off(&mut a);
    a.label("fail");
    a.b("fail");
    a.finish().into_iter().flat_map(u32::to_le_bytes).collect()
}

#[test]
fn guest_walks_binary_adt_on_both_engines_and_formats() {
    let raw = guest();
    let file = macho(&raw);
    for (mach, jit) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut machine = build_machine(16, 1);
        let mut spec = boot(&raw);
        if mach {
            spec.image = XnuImage::MachO(&file);
            spec.virt_base = VIRT;
            machine
                .memory()
                .write_gpa(Gpa(LOAD + 0x3fff), &[1])
                .unwrap();
        }
        let cpu = machine.load_xnu_boot(&spec).unwrap();
        assert_eq!(cpu.pc, LOAD + if mach { 4 } else { 0 });
        assert_eq!(cpu.x[0], ARGS);
        assert_eq!(
            (cpu.pstate.el, cpu.pstate.spsel, cpu.pstate.daif),
            (1, true, 15)
        );
        assert_eq!((cpu.sys.sctlr_el1, cpu.sys.cpacr_el1), (0, 3 << 20));
        let m = machine.memory();
        assert_eq!(read_u8(m, LOAD + 0x3fff), 0);
        assert_eq!(read_u64(m, ARGS + 32), RAM_BASE + 0x700000);
        for (offset, value) in [
            (40, RAM_BASE + 0x400000),
            (48, 1),
            (56, 4096),
            (64, 1024),
            (72, 768),
            (80, 32),
            (88, 0x1234),
            (96, spec.virt_base + (ADT - RAM_BASE)),
            (720, 1),
            (728, SIZE),
        ] {
            assert_eq!(read_u64(m, ARGS + offset), value);
        }
        let len = read_u32(m, ARGS + 104) as usize;
        let root = AdtNode::decode(&read_bytes(m, ADT, len)).unwrap();
        let chosen = root.child("chosen").unwrap();
        let map = chosen.child("memory-map").unwrap();
        for (key, base, size) in [
            ("Kernel", LOAD, if mach { 0x4000 } else { raw.len() as u64 }),
            ("DeviceTree", ADT, len as u64),
            ("BootArgs", ARGS, 736),
            ("FrameBuffer", RAM_BASE + 0x400000, 0x300000),
        ] {
            assert_eq!(
                map.property(key).unwrap(),
                [base.to_le_bytes(), size.to_le_bytes()].concat()
            );
        }
        // LinuxVirt keeps its legacy seed and absolute device addresses.
        assert_eq!(chosen.property("random-seed").unwrap(), spec.random_seed);
        assert_eq!(read_u32(m, ARGS), 0x0002_0002);
        assert!(
            root.child("defaults")
                .unwrap()
                .property("serial-device")
                .is_none()
        );
        assert_eq!(chosen.property("boot-args").unwrap(), b"-v\0");
        let io = root.child("arm-io").unwrap();
        assert_eq!(
            io.child("vmapple-aux").unwrap().property("reg"),
            chosen.property("vmapple-aux")
        );
        let gpu = io.child("pcie").unwrap().child("reims-vgpu").unwrap();
        let addr = u64::from_le_bytes(gpu.property("reg").unwrap()[..8].try_into().unwrap());
        assert_eq!(machine.read_u32(addr).unwrap(), 0x5247_1234);
        assert_eq!(machine.read_u32(AUX_BASE + 0x20).unwrap(), SIZE as u32);
        machine.memory().write_gpa(Gpa(ARGS), &[0]).unwrap();
        machine.reset().unwrap();
        let uart = machine.uart().clone();
        let outcome = if jit {
            run_jit(machine, cpu, 20000).1
        } else {
            run_interpreter(machine, cpu, 20000).1
        };
        assert_eq!(
            outcome.reason,
            ExitReason::SystemOff,
            "Mach-O={mach} JIT={jit}"
        );
        assert_eq!(uart.tx_bytes().unwrap(), b"K");
    }
}

#[test]
fn invalid_layout_or_image_never_partially_installs() {
    let mut machine = build_machine(16, 1);
    let raw = guest();
    let good = boot(&raw);
    let mut video = good.video;
    video.height = u64::MAX;
    let mut bad_pc = macho(&raw);
    bad_pc[376..384].copy_from_slice(&(VIRT + 0x81000).to_le_bytes());
    let long = "a".repeat(608);
    for bad in [
        XnuBootSpec {
            adt_gpa: LOAD,
            ..good
        },
        XnuBootSpec {
            adt_gpa: ARGS,
            ..good
        },
        XnuBootSpec {
            adt_gpa: ADT + 4,
            ..good
        },
        XnuBootSpec {
            boot_args_gpa: RAM_BASE + SIZE,
            ..good
        },
        XnuBootSpec {
            boot_args_gpa: good.video.base,
            ..good
        },
        XnuBootSpec {
            command_line: &long,
            ..good
        },
        XnuBootSpec {
            command_line: "x\0y",
            ..good
        },
        XnuBootSpec { video, ..good },
        XnuBootSpec {
            virt_base: VIRT,
            image: XnuImage::MachO(&bad_pc),
            ..good
        },
        XnuBootSpec {
            virt_base: VIRT,
            image: XnuImage::MachO(&bad_pc[..100]),
            ..good
        },
    ] {
        assert!(machine.load_xnu_boot(&bad).is_err());
        assert_eq!(read_u32(machine.memory(), LOAD), 0);
        assert_eq!(machine.initial_cpu_state().x[0], FDT_PA);
    }
}

const BAR0: u64 = PCI_MMIO_BASE;
const BAR2: u64 = 0x8000_0000;
const BAR4: u64 = BAR0 + 0x400000;
const GPU: u8 = fyrun_devices::PciSlot::ReimsGraphics as u8;

fn native() -> (Arm64Machine, Arc<Trace>) {
    let cfg = Arm64MachineConfig::new(RAM_BASE, SIZE).with_pool_room(POOL, config().pool_size);
    let trace = Arc::new(Trace::default());
    let api = api(trace.clone());
    let backends = Arm64MachineBackends {
        // SAFETY: Static fixture functions retain BAR storage until final release.
        native_gpu: Some(unsafe {
            NativeArm64GpuLibrary::from_static_vtable(api, Default::default())
        }),
        ..Default::default()
    };
    let mut m = Arm64Machine::new_with_backends(cfg, backends).unwrap();
    assert!(m.devices().gpu.mock_backend().is_none());
    for (off, val) in [(0x10, BAR0), (0x18, BAR2), (0x20, BAR4), (4, 6)] {
        m.write_u32(ecam(GPU, 0, off), val as u32).unwrap();
    }
    (m, trace)
}

#[test]
fn native_guest_acknowledges_msix_and_writes_bars() {
    let (mut m, t) = native();
    m.memory().write_gpa(Gpa(DATA_PA), &[0xa1]).unwrap();
    m.write_u64(GICR0_PROPBASER, DATA_PA | 0xf).unwrap();
    m.write_u64(GICR_BASE + 0x78, DATA_PA + 0x10000).unwrap();
    for (addr, val) in [
        (GICD_CTLR, 0x32),
        (GICR0_WAKER, 0),
        (GICR0_CTLR, 1),
        (ITS_CTLR, 1),
    ] {
        m.write_u32(addr, val).unwrap();
    }
    m.map_msi_event(pci_requester_id(GPU, 0), 0, 8192, 0)
        .unwrap();
    m.write_u64(BAR0 + 0x800, GITS_TRANSLATER_GPA).unwrap();
    m.write_u32(BAR0 + 0x808, 0).unwrap();
    m.write_u32(BAR0 + 0x80c, 0).unwrap();
    m.write_u32(ecam(GPU, 0, 0x40), 0x8000_0000).unwrap();
    let mut irq = Asm::new();
    irq.mrs(19, ICC_IAR1_EL1);
    store_result(&mut irq, 19, 0);
    irq.msr(ICC_EOIR1_EL1, 19);
    irq.eret();
    write_words(m.memory(), VECTOR_PA, &vector_table(&irq.finish()));
    let mut a = Asm::new();
    for (id, val) in [
        (0xc600, VECTOR_PA),
        (ICC_SRE_EL1, 7),
        (ICC_PMR_EL1, 0xf8),
        (ICC_IGRPEN1_EL1, 1),
    ] {
        a.mov_imm(1, val);
        a.msr(id, 1);
    }
    a.daif_clr(2);
    for (addr, val) in [
        (BAR2 + 16, 0xabcd),
        (BAR4 + 0x4000, 0x55),
        (BAR0 + 32, 0x1234),
    ] {
        a.mov_imm(1, addr);
        a.mov_imm(2, val);
        a.str32(2, 1, 0);
    }
    a.mov_imm(1, BAR2 + 16);
    a.ldr32(2, 1, 0);
    store_result(&mut a, 2, 1);
    hvc_system_off(&mut a);
    let image: Vec<_> = a.finish().into_iter().flat_map(u32::to_le_bytes).collect();
    let cpu = m.load_xnu_boot(&boot(&image)).unwrap();
    let seq = m.wake().current_seq();
    let (jit, out) = run_jit(m, cpu, 2000);
    assert_eq!(out.reason, ExitReason::SystemOff);
    assert_eq!(read_u64(jit.platform().memory(), RESULT_PA), 8192);
    assert_eq!(read_u64(jit.platform().memory(), RESULT_PA + 8), 0xabcd);
    assert_ne!(jit.platform().wake().current_seq(), seq);
    assert_eq!(t.bell.load(SeqCst), 0x55);
    assert_eq!(t.value.load(SeqCst), 0x1234);
}

#[test]
fn native_pool_and_failed_restore_undo_bar_and_backend() {
    let pool = fyrun_host::SharedRegion::new(65536).unwrap();
    let (mut m, t) = native();
    let gpu = m.devices().gpu.clone();
    let cb = CALLBACKS.get().unwrap();
    // SAFETY: The aligned pool allocation survives acknowledgement and device teardown.
    unsafe { cb.pool_add.unwrap()(cb.ctx, POOL, pool.as_ptr().cast(), 65536) }
    gpu.transport().flush_pool().unwrap();
    assert!(t.added.load(SeqCst));
    m.write_u32(POOL, 42).unwrap();
    assert_eq!(m.read_u32(POOL).unwrap(), 42);
    // SAFETY: Revoke exactly the live slice and retain it until flush.
    unsafe { cb.pool_remove.unwrap()(cb.ctx, POOL, 65536) }
    gpu.transport().flush_pool().unwrap();
    assert!(t.removed.load(SeqCst));
    assert!(m.memory().read_gpa(Gpa(POOL), &mut [0]).is_err());
    m.write_u32(BAR2, 11).unwrap();
    m.write_u32(BAR0 + 4, 22).unwrap();
    gpu.check_save_ready().unwrap();
    gpu.quiesce().unwrap();
    let mut bytes = vec![];
    gpu.save_to(&mut bytes).unwrap();
    gpu.resume().unwrap();
    assert!(!t.stopped.load(SeqCst));
    m.write_u32(BAR2, 33).unwrap();
    m.write_u32(BAR0 + 4, 44).unwrap();
    gpu.quiesce().unwrap();
    let mut truncated = &bytes[..bytes.len() - 1];
    assert!(gpu.load_from(gpu.state_version(), &mut truncated).is_err());
    assert_eq!(t.loads.load(SeqCst), 2);
    gpu.resume().unwrap();
    assert_eq!(m.read_u32(BAR0 + 4).unwrap(), 44);
    assert_eq!(m.read_u32(BAR2).unwrap(), 33);
    gpu.quiesce().unwrap();
    gpu.load_from(gpu.state_version(), &mut bytes.as_slice())
        .unwrap();
    assert!(t.stopped.load(SeqCst));
    gpu.resume().unwrap();
    assert_eq!(m.read_u32(BAR0 + 4).unwrap(), 22);
    assert_eq!(m.read_u32(BAR2).unwrap(), 11);
    drop(gpu);
    drop(m);
    assert!(t.released.load(SeqCst));
}

#[test]
fn native_machine_rollback_preserves_xnu_cpu_and_pci_mappings() {
    let (mut m, t) = native();
    let cpu = m.load_xnu_boot(&boot(&guest())).unwrap();
    m.write_u32(BAR0 + 4, 101).unwrap();
    m.write_u32(BAR2, 102).unwrap();
    let saved = m.save_vmstate(&cpu).unwrap();
    m.write_u32(BAR0 + 4, 201).unwrap();
    m.write_u32(BAR2, 202).unwrap();
    t.reject_next_load.store(true, SeqCst);
    let error = m.restore_vmstate(&saved).unwrap_err();
    assert!(error.to_string().contains("rolled back"), "{error}");
    assert!(!t.reject_next_load.load(SeqCst));
    assert!(!t.stopped.load(SeqCst));
    assert_eq!(m.read_u32(BAR0 + 4).unwrap(), 201);
    assert_eq!(m.read_u32(BAR2).unwrap(), 202);
    let restored = m.restore_vmstate(&saved).unwrap();
    assert_eq!((restored.pc, restored.x[0]), (LOAD, ARGS));
    assert_eq!(m.read_u32(BAR0 + 4).unwrap(), 101);
    assert_eq!(m.read_u32(BAR2).unwrap(), 102);
}
