//! Live WHP tests of capabilities, vCPU state round trips, and guest memory management.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::common::*;
use fyrun_hypervisor::{HypervisorFactory, HypervisorVm};
use fyrun_hypervisor_whp::caps::probe_host_caps;
use fyrun_hypervisor_whp::{WhpFactory, WhpVm};
use fyrun_types::{
    ExitCompletion, Gpa, GsiRoute, GsiTarget, GuestArch, IrqFdToken, MappingToken, MemoryProt,
    MsiMessage, MsrEntry, NotifierHandle, VcpuExitReason, VmmError, X86CoreRegs, X86PendingEvent,
    X86TableReg, X86VcpuRunState,
};

#[test]
fn capabilities_match_the_live_host() {
    let _slot = serialize_vms();
    let start = Instant::now();
    let caps = probe_host_caps().expect("probe");
    // It delays the first VM of a process. A 240-vCPU scratch partition takes seconds to set up.
    assert!(start.elapsed() < Duration::from_secs(1), "slow probe");
    assert_eq!(probe_host_caps(), Ok(caps), "probing is repeatable");
    assert!(caps.local_apic_emulation && caps.x2apic_emulation && caps.dirty_page_tracking);
    assert_eq!(caps.max_vcpus, 64);
    // The exports arrived together after Win10 19045 (P001, P002); that build also refuses the
    // TSC-deadline register on Intel (P008).
    if caps.doorbell_unique_match_only {
        assert!(!caps.async_gpa_prefault && !caps.map_gpa_range2 && !caps.reset_partition);
        assert!(!caps.tsc_deadline_supported);
    }
}

#[test]
fn invalid_configurations_are_rejected() {
    let _slot = serialize_vms();
    let mut arm = config(1);
    arm.arch = GuestArch::Arm64;
    let max = probe_host_caps().expect("probe").max_vcpus as u16;
    for bad in [arm, config(0), config(max + 1)] {
        assert!(matches!(
            WhpFactory.create_vm(bad),
            Err(VmmError::InvalidConfig(_))
        ));
    }
    let vm = WhpVm::create(config(2)).expect("create VM");
    assert!(vm.create_vcpu(2).is_err(), "index beyond the count");
    let first = vm.create_vcpu(1).expect("vCPU 1");
    assert!(vm.create_vcpu(1).is_err(), "index in use");
    assert_eq!(first.vcpu.vcpu_id(), 1);

    assert_eq!(
        vm.register_irqfd(5, NotifierHandle::WindowsEvent(0)),
        Ok(None)
    );
    assert!(vm.unregister_irqfd(IrqFdToken(1)).is_err());
    let routes = [GsiRoute {
        gsi: 5,
        target: GsiTarget::Msi(MsiMessage {
            address: 0xFEE0_0000,
            data: 0x41,
        }),
    }];
    vm.set_gsi_routes(&routes).expect("routes");
    assert_eq!(vm.gsi_routes(), Ok(routes.to_vec()));
    if vm.caps().reset_partition {
        vm.reset().expect("reset");
    } else {
        assert_eq!(vm.reset(), Err(VmmError::Unsupported("WHvResetPartition")));
    }
}

#[test]
fn core_and_special_registers_round_trip() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    let regs = X86CoreRegs {
        rax: 1,
        rbx: 2,
        rcx: 3,
        rdx: 4,
        rsi: 5,
        rdi: 6,
        rbp: 7,
        rsp: 8,
        r8: 0x8888_0000_0000_0008,
        r9: 9,
        r10: 10,
        r11: 11,
        r12: 12,
        r13: 13,
        r14: 14,
        r15: 0xFFFF_0000_0000_000F,
        rip: 0xFFFF_8000_0000_1000,
        rflags: 0x246,
    };
    cpu.vcpu.set_x86_regs(&regs).expect("set");
    assert_eq!(cpu.vcpu.get_x86_regs(), Ok(regs));
    cpu.vcpu
        .set_x86_regs(&X86CoreRegs::default())
        .expect("clear");
    assert_eq!(
        cpu.vcpu.get_x86_regs().expect("get").rflags,
        2,
        "rflags 0 clears every flag but the hardwired bit"
    );

    let mut sregs = cpu.vcpu.get_x86_sregs().expect("get");
    for (i, seg) in [
        &mut sregs.ds,
        &mut sregs.es,
        &mut sregs.fs,
        &mut sregs.gs,
        &mut sregs.ss,
    ]
    .into_iter()
    .enumerate()
    {
        seg.base = 0x1000 * (i as u64 + 1);
        seg.selector = 8 * (i as u16 + 1);
    }
    sregs.ldtr.base = 0x7000;
    sregs.ldtr.limit = 0x27;
    sregs.ldtr.selector = 0x30;
    sregs.ldtr.attributes = 0x82;
    sregs.gdtr = X86TableReg {
        base: 0x6000,
        limit: 0x3F,
    };
    sregs.idtr = X86TableReg {
        base: 0x5000,
        limit: 0x1FF,
    };
    sregs.cr2 = 0xDEAD_B000;
    sregs.cr3 = 0x3000;
    sregs.cr4 |= 1 << 18;
    sregs.cr8 = 5;
    sregs.xcr0 = 7;
    cpu.vcpu.set_x86_sregs(&sregs).expect("set");
    assert_eq!(cpu.vcpu.get_x86_sregs(), Ok(sregs));

    let before = sregs;
    sregs.xcr0 = 0;
    sregs.cr2 = 1;
    assert!(cpu.vcpu.set_x86_sregs(&sregs).is_err(), "XCR0 needs x87");
    assert_eq!(cpu.vcpu.get_x86_sregs(), Ok(before), "nothing was applied");
}

#[test]
fn msrs_round_trip_and_unknown_indices_are_named() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    let entries: Vec<MsrEntry> = [
        (0x174, 0x10),
        (0x175, 0xFFFF_8000_0000_1000),
        (0x176, 0xFFFF_8000_0000_2000),
        (0x277, 0x0007_0406_0007_0406),
        (0x2FF, 0xC06),
        (0x200, 0xC000_0000),
        (0x201, 0x0F_C000_0800),
        (0x250, 0x0606_0606_0606_0606),
        (0x26F, 0x0505_0505_0505_0505),
        (0xC000_0081, 0x0023_0010_0000_0000),
        (0xC000_0082, 0xFFFF_8000_0000_3000),
        (0xC000_0083, 0xFFFF_8000_0000_4000),
        (0xC000_0084, 0x4_7700),
        (0xC000_0102, 0xFFFF_8000_0000_5000),
        (0xC000_0103, 3),
    ]
    .into_iter()
    .map(|(index, value)| MsrEntry { index, value })
    .collect();
    let indices: Vec<u32> = entries.iter().map(|e| e.index).collect();
    cpu.vcpu.set_msrs(&entries).expect("set");
    assert_eq!(cpu.vcpu.get_msrs(&indices), Ok(entries));

    let one = |index, value| [MsrEntry { index, value }];
    cpu.vcpu.set_msrs(&one(0x10, 1 << 40)).expect("set TSC");
    let tsc = cpu.vcpu.get_msrs(&[0x10]).expect("get TSC")[0].value;
    assert!((1 << 40..1 << 41).contains(&tsc), "TSC {tsc:#x}");
    let fixed = cpu.vcpu.get_msrs(&[0x1B, 0xFE, 0xC000_0080]).expect("get");
    assert_eq!(fixed[0].value, 0xFEE0_0900, "APIC base, BSP");
    assert_eq!(fixed[2].value, 0x500, "EFER");
    cpu.vcpu
        .set_msrs(&fixed)
        .expect("read-only MTRRCAP, same value");
    assert!(cpu.vcpu.set_msrs(&one(0xFE, 0)).is_err(), "MTRRCAP change");

    // WHP has no register for IA32_MISC_ENABLE; the guest's own RDMSR still works.
    let missing = cpu.vcpu.get_msrs(&[0x277, 0x1A0]).expect_err("0x1A0");
    assert!(missing.to_string().contains("0x1a0"), "{missing}");
    guest.program(&[0x0F, 0x32]);
    let mut regs = start_regs(0);
    regs.rcx = 0x1A0;
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    run_ok(&mut cpu, unexpected);
    assert_ne!(cpu.vcpu.get_x86_regs().expect("regs").rax, u64::MAX);
    if !guest.vm.caps().tsc_deadline_supported {
        assert!(cpu.vcpu.get_msrs(&[0x6E0]).is_err(), "P008");
    }
}

#[test]
fn run_state_xsave_and_lapic_round_trip() {
    let guest = Guest::new(config(2));
    let mut ap = guest.vcpu(1);
    assert_eq!(ap.vcpu.get_run_state(), Ok(X86VcpuRunState::WaitForSipi));
    for state in [
        X86VcpuRunState::WaitForInit,
        X86VcpuRunState::Halted,
        X86VcpuRunState::WaitForSipi,
        X86VcpuRunState::Runnable,
        X86VcpuRunState::Halted,
        X86VcpuRunState::Runnable,
    ] {
        ap.vcpu.set_run_state(state).expect("set");
        assert_eq!(ap.vcpu.get_run_state(), Ok(state));
    }

    // The vCPU that waited for SIPI now runs, and leaves FPU and APIC state to save:
    // fninit; fld1; enable APIC; mov dword [0xFEE00080], 0x20 (TPR).
    let mut code = vec![0xDB, 0xE3, 0xD9, 0xE8];
    code.extend(ENABLE_APIC);
    code.extend([0xBB, 0x80, 0x00, 0xE0, 0xFE, 0xC7, 0x03, 0x20, 0, 0, 0]);
    guest.program(&code);
    run_ok(&mut ap, unexpected);

    let xsave = ap.vcpu.get_xsave().expect("get XSAVE");
    assert!(xsave.len() >= 576, "legacy area and header");
    let one = [0, 0, 0, 0, 0, 0, 0, 0x80, 0xFF, 0x3F];
    assert_eq!(xsave[32..42], one, "ST0 holds 1.0");
    let lapic = ap.vcpu.get_lapic_state().expect("get LAPIC");
    assert_eq!(lapic.len(), 4096);
    let word =
        |blob: &[u8], at: usize| u32::from_le_bytes(blob[at..at + 4].try_into().expect("4 bytes"));
    assert_eq!(word(&lapic, 0xF0), 0x1FF, "SVR");
    assert_eq!(word(&lapic, 0x80), 0x20, "TPR");

    // Restore both onto the other, untouched vCPU. Its APIC ID stays its own.
    let mut bsp = guest.vcpu(0);
    assert_ne!(bsp.vcpu.get_xsave().expect("get")[32..42], one);
    bsp.vcpu.set_xsave(&xsave).expect("set XSAVE");
    assert_eq!(bsp.vcpu.get_xsave().expect("get")[32..42], one);
    let mut own = lapic;
    own[0x20..0x24].copy_from_slice(&[0; 4]);
    bsp.vcpu.set_lapic_state(&own).expect("set LAPIC");
    let restored = bsp.vcpu.get_lapic_state().expect("get LAPIC");
    assert_eq!(word(&restored, 0xF0), 0x1FF);
    assert_eq!(word(&restored, 0x80), 0x20);

    assert!(bsp.vcpu.set_xsave(&[]).is_err());
    assert!(bsp.vcpu.set_xsave(&xsave[..512]).is_err());
    assert!(bsp.vcpu.set_lapic_state(&own[..1024]).is_err());
}

#[test]
fn pending_events_round_trip_and_undeliverable_ones_are_refused() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    assert_eq!(cpu.vcpu.get_pending_event(), Ok(X86PendingEvent::None));
    let interrupt = X86PendingEvent::Interrupt { vector: 0x41 };
    assert!(
        cpu.vcpu.set_pending_event(interrupt).is_err(),
        "RFLAGS.IF is clear, and WHP would drop it"
    );
    let mut regs = start_regs(0);
    regs.rflags = 0x202;
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    for event in [
        interrupt,
        X86PendingEvent::Exception {
            vector: 6,
            error_code: None,
            payload: 0,
        },
        X86PendingEvent::Exception {
            vector: 14,
            error_code: Some(5),
            payload: 0xDEAD_1000,
        },
        X86PendingEvent::None,
        X86PendingEvent::Nmi,
    ] {
        cpu.vcpu.set_pending_event(event).expect("set");
        assert_eq!(cpu.vcpu.get_pending_event(), Ok(event));
    }
    // The hypervisor latches a written NMI, so it is neither queued twice nor withdrawn.
    cpu.vcpu
        .set_pending_event(X86PendingEvent::Nmi)
        .expect("same event");
    assert!(cpu.vcpu.set_pending_event(X86PendingEvent::None).is_err());
    assert!(cpu.vcpu.set_pending_event(interrupt).is_err());
    guest.program(&[0x90]);
    let vectors = Mutex::new(Vec::new());
    run_ok(&mut cpu, |exit| match exit {
        VcpuExitReason::IoPort(io) if io.port == PORT_VECTOR => {
            vectors.lock().expect("vectors").push(io.data);
            Ok(ExitCompletion::Continue)
        }
        other => unexpected(other),
    });
    assert_eq!(
        *vectors.lock().expect("vectors"),
        [2],
        "one NMI, nothing stale"
    );
    assert_eq!(cpu.vcpu.get_pending_event(), Ok(X86PendingEvent::None));
}

#[test]
fn refused_replacement_keeps_the_queued_event() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    let exception = |vector, error_code, payload| X86PendingEvent::Exception {
        vector,
        error_code,
        payload,
    };
    let undefined = exception(6, None, 0);
    let interrupt = X86PendingEvent::Interrupt { vector: 0x41 };
    // RFLAGS.IF is clear, so the interrupt cannot replace what is queued.
    for queued in [exception(14, Some(2), 0xDEAD_2000), undefined] {
        cpu.vcpu.set_pending_event(queued).expect("queue");
        assert!(cpu.vcpu.set_pending_event(interrupt).is_err());
        assert_eq!(cpu.vcpu.get_pending_event(), Ok(queued));
        let not_an_exception = exception(0x41, None, 0);
        assert!(cpu.vcpu.set_pending_event(not_an_exception).is_err());
        assert_eq!(cpu.vcpu.get_pending_event(), Ok(queued));
    }
    guest.program(&[0x90]);
    let vectors = Mutex::new(Vec::new());
    run_ok(&mut cpu, |exit| match exit {
        VcpuExitReason::IoPort(io) if io.port == PORT_VECTOR => {
            vectors.lock().expect("vectors").push(io.data);
            Ok(ExitCompletion::Continue)
        }
        other => unexpected(other),
    });
    assert_eq!(*vectors.lock().expect("vectors"), [6], "#UD is delivered");

    // A refused event must not wake a halted vCPU either.
    cpu.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
    cpu.vcpu
        .set_run_state(X86VcpuRunState::Halted)
        .expect("halt");
    assert!(cpu.vcpu.set_pending_event(interrupt).is_err());
    assert_eq!(cpu.vcpu.get_run_state(), Ok(X86VcpuRunState::Halted));
}

#[test]
fn mapping_lifecycle_rejects_misuse_and_survives_vm_drop() {
    // Declared first so it outlives every VM that maps it, also when an assertion unwinds.
    let extra = HostRam::new(0x4000);
    let guest = Guest::new(config(1));
    let vm = &guest.vm;
    let good = extra.mapping(MemoryProt::RWX, false);
    let try_map = |gpa: u64, mapping| {
        // SAFETY: `extra` outlives the VM.
        unsafe { vm.map_region(Gpa(gpa), mapping) }
    };
    let with = |f: &dyn Fn(&mut fyrun_types::HostMapping)| {
        let mut m = good;
        f(&mut m);
        m
    };
    assert!(try_map(0x10_0001, good).is_err(), "unaligned GPA");
    assert!(try_map(0x10_0000, with(&|m| m.host_ptr += 8)).is_err());
    assert!(try_map(0x10_0000, with(&|m| m.byte_len = 0)).is_err());
    assert!(try_map(0x10_0000, with(&|m| m.byte_len = 100)).is_err());
    assert!(try_map(0x10_0000, with(&|m| m.host_ptr = 0)).is_err());
    assert!(try_map(u64::MAX - 0xFFF, good).is_err(), "GPA overflow");
    assert!(try_map(0x3_F000, good).is_err(), "overlaps RAM's last page");

    let token = try_map(0x10_0000, good).expect("map");
    assert!(try_map(0x10_3000, good).is_err(), "overlap");
    assert!(
        vm.query_dirty_bitmap(token, 0, 0x1000, &mut [0]).is_err(),
        "an untracked mapping must not report clean pages"
    );
    vm.prefault_region(token, 0, 0x4000).expect("prefault hint");
    assert!(vm.prefault_region(token, 0x1000, 0x4000).is_err());
    vm.unmap_region(token).expect("unmap");
    assert!(vm.unmap_region(token).is_err(), "stale token");
    assert!(vm.unmap_region(MappingToken(999)).is_err());
    let again = try_map(0x10_0000, good).expect("map again");
    assert_ne!(again, token);

    // Win10 allows one partition with mapped memory per process; the error has to say so.
    let second = WhpVm::create(config(1)).expect("second partition");
    // SAFETY: `extra` outlives `second`.
    let shared = unsafe { second.map_region(Gpa(0), good) };
    if vm.caps().doorbell_unique_match_only {
        let err = shared.expect_err("Win10 refuses a second mapped partition");
        assert!(err.to_string().contains("per process"), "{err}");
    }
    drop(second);

    // A vCPU that outlives its VM sees no guest memory, so the host may free it.
    let mut cpu = guest.vcpu(0);
    let Guest {
        vm,
        ram,
        slot: _slot,
        ..
    } = guest;
    drop(vm);
    drop(ram);
    assert!(run(&mut cpu, unexpected).is_err());
}

#[test]
fn dirty_bitmap_reports_guest_and_emulated_writes_in_the_sub_range() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    let query = |offset: u64, pages: u64| {
        let mut bits = [u64::MAX; 2];
        guest
            .vm
            .query_dirty_bitmap(guest.ram_token, offset, pages * 4096, &mut bits)
            .expect("query");
        assert_eq!(bits[1], u64::MAX, "words past the range stay untouched");
        bits[0]
    };
    query(0, 64);
    assert_eq!(query(0, 64), 0, "a query clears what it reports");

    // mov [rbx], eax into page 0x25.
    guest.program(&[0x89, 0x03]);
    let mut regs = start_regs(0);
    regs.rbx = 0x2_5010;
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    run_ok(&mut cpu, unexpected);
    assert_eq!(query(0x2_4000, 1), 0, "neighbouring page");
    assert_eq!(query(0x2_4000, 4), 0b0010, "second page of the sub-range");
    assert_eq!(query(0x2_4000, 4), 0, "cleared by the previous query");

    // rep insb is written by the emulator from the host side, where WHP does not look.
    guest.program(&[0xF3, 0x6C]);
    let mut regs = start_regs(0);
    (regs.rdx, regs.rcx, regs.rdi) = (0x1E9, 4, 0x2_6FFE);
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    run_ok(&mut cpu, |exit| match exit {
        VcpuExitReason::IoPort(_) => Ok(ExitCompletion::IoRead { value: 0x5A }),
        other => unexpected(other),
    });
    assert_eq!(guest.ram.read(0x2_6FFE, 4), [0x5A; 4]);
    assert_eq!(query(0x2_5000, 4), 0b0110, "both pages of the straddle");
    assert_eq!(query(0x2_5000, 4), 0);

    let bad = |offset, len, words: usize| {
        let mut bits = vec![0; words];
        guest
            .vm
            .query_dirty_bitmap(guest.ram_token, offset, len, &mut bits)
            .is_err()
    };
    assert!(bad(0x800, 0x1000, 1), "unaligned offset");
    assert!(bad(0, 0x800, 1), "unaligned length");
    assert!(bad(0, 0, 1), "empty range");
    assert!(bad(0x3_F000, 0x2000, 1), "past the mapping");
    assert!(bad(u64::MAX - 0xFFF, 0x1000, 1), "overflow");
    assert!(bad(0, 0x1000, 0), "bitmap too small");
}
