//! Native GPU ABI boundaries, shared-memory atomics and callback lifetimes.
use super::fixture;
use crate::common::{ENTRY_PA, PCI_MMIO_BASE, VECTOR_PA, ecam, write_words};
use fixture::*;
use fyrun_arm64::atomic::AtomicOp;
use fyrun_arm64::{
    CpuState, ExitReason, Interpreter, Platform, TranslationMode, default_macos_config,
};
use fyrun_gpu_reims::{DoorbellSite, ReimsGpuBackend, ReimsGpuHost, ScanoutSpan};
use fyrun_host::HostLibrary;
use fyrun_jit::Tier1JitEngine;
use fyrun_machine_arm64::Arm64Machine;
use fyrun_machine_arm64::platform::{
    Arm64MachineBackends, Arm64MachineConfig, NativeArm64GpuLibrary, NativeArm64GpuOptions,
    NativeArm64ReimsGpuBackend, RAM_BASE,
};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{Gpa, GuestMemory, NotifierHandle};
use std::{io::Write, ptr::NonNull, sync::Arc, sync::atomic::Ordering::SeqCst};

// Registration and drop take LIVE.write(). Exclude them while testing the
// exact scanout result: LIVE.try_read() conservatively returns dirty on contention.
// The gate protects no data, so a failed writer cannot invalidate later fixtures.
static LIVE_TEST_GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());

struct Host;
impl ReimsGpuHost for Host {
    fn raise_interrupt(&self, _: u32) {
        panic!("injected host interrupt panic")
    }
    unsafe fn pool_add(&self, _: Gpa, _: NonNull<u8>, _: u64) {
        panic!("unexpected add")
    }
    fn pool_remove(&self, _: Gpa, _: u64) {
        panic!("unexpected remove")
    }
    fn scanout_written(&self, i: u32, span: Option<ScanoutSpan>) -> bool {
        i == 0 && span.is_some_and(|s| s.offset == 256 && s.length == 4096)
    }
    fn route_doorbell(
        &self,
        id: u64,
        site: DoorbellSite,
        ring: u32,
        bell: Option<NotifierHandle>,
    ) -> bool {
        id == 1 && site == DoorbellSite::Page(2) && ring == 3 && bell.is_none()
    }
}

#[test]
fn rejects_missing_library_and_missing_symbols() {
    assert!(HostLibrary::open("absent-vmapple-arm64-reims-vgpu-00.dll").is_err());
    #[cfg(windows)]
    let name = "kernel32.dll";
    #[cfg(target_os = "linux")]
    let name = "libc.so.6";
    let lib = Arc::new(HostLibrary::open(name).unwrap());
    // SAFETY: The system module has no matching graphics exports. No function is called.
    let result =
        unsafe { Arm64MachineBackends::default().with_native_gpu_library(lib, Default::default()) };
    assert!(matches!(result,Err(e) if e.to_string().contains("rvg_graphics_device_create")));
}

#[test]
fn rejects_arm64_connected_displays_before_create() {
    let _gate = LIVE_TEST_GATE.read().unwrap_or_else(|e| e.into_inner());
    let t = Arc::new(Trace::default());
    let opts = NativeArm64GpuOptions {
        connected_displays: 1,
        loads_snapshot: false,
    };
    // SAFETY: Static fixture exports match the pinned ABI and reject unexpected input.
    let result = unsafe {
        NativeArm64ReimsGpuBackend::from_vtable(
            api(t.clone()),
            None,
            Arc::new(Host),
            &config(),
            opts,
        )
    };
    assert!(matches!(result,Err(e) if e.to_string().contains("display mask")));
    assert!(!t.released.load(SeqCst));
}

fn faulting_backend(at: InterruptAt) -> (NativeArm64ReimsGpuBackend, Arc<Trace>) {
    let trace = Arc::new(Trace {
        interrupt_at: Some(at),
        ..Trace::default()
    });
    // SAFETY: The static fixture owns the BAR and retains the callback cookie until release.
    let backend = unsafe {
        NativeArm64ReimsGpuBackend::from_vtable(
            api(trace.clone()),
            None,
            Arc::new(Host),
            &config(),
            Default::default(),
        )
    }
    .unwrap();
    (backend, trace)
}

#[test]
fn quiesce_reports_native_transition_even_when_callback_faults() {
    let _gate = LIVE_TEST_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (backend, trace) = faulting_backend(InterruptAt::Quiesce);
    backend.quiesce().unwrap();
    assert!(trace.stopped.load(SeqCst));
    assert!(backend.snapshot_check().is_err());
    backend.unquiesce().unwrap();
    assert!(!trace.stopped.load(SeqCst));
    assert!(backend.quiesce().is_err());
    assert!(!trace.stopped.load(SeqCst));
}

#[test]
fn callback_fault_during_load_stops_native_device_before_error() {
    let _gate = LIVE_TEST_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (backend, trace) = faulting_backend(InterruptAt::Load);
    backend.quiesce().unwrap();
    let mut image = &b"\x2a\0\0\0end"[..];
    let error = backend.snapshot_load(&mut image).unwrap_err();
    assert!(error.to_string().contains("GPU host callback failed"));
    assert!(image.is_empty());
    assert_eq!(trace.value.load(SeqCst), 42);
    assert!(trace.stopped.load(SeqCst));
}

#[test]
fn callback_fault_during_save_allows_unquiesce_and_remains_sticky() {
    let _gate = LIVE_TEST_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (backend, trace) = faulting_backend(InterruptAt::Save);
    backend.quiesce().unwrap();
    let mut image = Vec::new();
    let error = backend.snapshot_save(&mut image).unwrap_err();
    assert!(error.to_string().contains("GPU host callback failed"));
    assert_eq!(image, b"\0\0\0\0end");
    assert!(trace.stopped.load(SeqCst));
    backend.unquiesce().unwrap();
    assert!(!trace.stopped.load(SeqCst));
    assert!(backend.snapshot_check().is_err());
}

struct BadWriter;
impl Write for BadWriter {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        panic!("injected stream panic")
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn imported_ram_and_callback_faults_have_distinct_lifetimes() {
    let _gate = LIVE_TEST_GATE.write().unwrap_or_else(|e| e.into_inner());
    let t = Arc::new(Trace::default());
    let layout = Arm64MachineConfig::new(RAM_BASE, 16 << 20)
        .memory_layout()
        .unwrap();
    let mem = GuestMemoryManager::new_ram(layout, 0x4000).unwrap();
    mem.write_gpa(Gpa(RAM_BASE), &[42, 0]).unwrap();
    let lease = mem.acquire_lease(Gpa(RAM_BASE), 0x4000).unwrap();
    // SAFETY: Static ABI fixture with shared BAR storage and a lease over ordinary writable RAM.
    let backend = unsafe {
        NativeArm64ReimsGpuBackend::from_vtable_with_ram(
            api(t.clone()),
            None,
            Arc::new(Host),
            &config(),
            Default::default(),
            Some(lease),
        )
    }
    .unwrap();
    let mut pair = [0; 2];
    mem.read_gpa(Gpa(RAM_BASE), &mut pair).unwrap();
    assert_eq!(pair, [42, 42]);
    let cb = CALLBACKS.get().unwrap();
    // SAFETY: The fixture retained the copied table and passes only its cookie and scalar values.
    unsafe {
        #[cfg(windows)]
        assert!(cb.route_doorbell.is_none());
        #[cfg(target_os = "linux")]
        assert!(cb.route_doorbell.unwrap()(cb.ctx, 1, 2, 3, -1));
        #[cfg(target_os = "linux")]
        assert!(!cb.route_doorbell.unwrap()(cb.ctx, 1, 256, 3, -1));
        assert!(cb.scanout_written.unwrap()(cb.ctx, 0, 2, 256, 4096));
        assert!(!cb.scanout_written.unwrap()(cb.ctx, 0, 0, 0, 0));
    }
    backend.quiesce().unwrap();
    assert!(
        backend
            .snapshot_save(&mut BadWriter)
            .unwrap_err()
            .to_string()
            .contains("stream panicked")
    );
    backend.unquiesce().unwrap();
    backend.snapshot_check().unwrap();
    backend.mmio_write(32, 7);
    assert!(backend.snapshot_check().is_err());
    assert!(backend.reset().is_err());
    drop(backend);
    assert!(t.released.load(SeqCst));
    // SAFETY: Late scalar callbacks use the original never-reused cookie and no device pointer.
    unsafe {
        cb.raise_interrupt.unwrap()(cb.ctx, 0);
        #[cfg(target_os = "linux")]
        assert!(!cb.route_doorbell.unwrap()(cb.ctx, 1, 2, 3, -1));
    }
}

const BAR2: u64 = 0x8000_0000;
const REGISTER: u64 = PCI_MMIO_BASE + 4;
const SLICE: u64 = 65536;
const HVC_1: u32 = 0xd400_0022;

fn gpu_machine() -> (Arm64Machine, Arc<Trace>) {
    let trace = Arc::new(Trace::default());
    let cfg = Arm64MachineConfig::new(RAM_BASE, 16 << 20).with_pool_room(POOL, config().pool_size);
    let backends = Arm64MachineBackends {
        // SAFETY: The static fixture owns the BAR until the device is released.
        native_gpu: Some(unsafe {
            NativeArm64GpuLibrary::from_static_vtable(api(trace.clone()), Default::default())
        }),
        ..Default::default()
    };
    let mut m = Arm64Machine::new_with_backends(cfg, backends).unwrap();
    let gpu = fyrun_devices::PciSlot::ReimsGraphics as u8;
    for (offset, value) in [(0x10, PCI_MMIO_BASE), (0x18, BAR2), (4, 6)] {
        m.write_u32(ecam(gpu, 0, offset), value as u32).unwrap();
    }
    (m, trace)
}

fn execute(m: &Arm64Machine, jit: bool, cpu: CpuState, exit: ExitReason) -> CpuState {
    let platform = m.vcpu_platform(0).unwrap();
    let cfg = default_macos_config();
    if jit {
        let mut vm = Tier1JitEngine::new(cfg, platform, 0).unwrap();
        vm.replace_state(cpu).unwrap();
        assert_eq!(vm.run(64).unwrap().reason, exit);
        if exit == ExitReason::Hvc(1) {
            assert!(vm.stats().native_retired > 0);
        }
        vm.state().clone()
    } else {
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, platform, 0).unwrap();
        vm.replace_state(cpu).unwrap();
        assert_eq!(vm.run(64).unwrap().reason, exit);
        vm.state().clone()
    }
}

fn check_shared_word(m: &mut Arm64Machine, addr: u64, jit: bool) {
    let pa = Gpa(addr);
    let word = m.memory().acquire_lease(pa, 8).unwrap();
    let initial = 0x8123_4567_ffff_ffff_u64;
    let mut buf = [0; 8];
    // Check the hardware paths explicitly: a split bus read/write could also pass in one thread.
    assert!(m.write_ram_scalar(pa, &initial.to_le_bytes()).unwrap());
    assert!(m.read_ram_scalar(pa, &mut buf).unwrap());
    assert_eq!(u64::from_le_bytes(buf), initial);
    assert_eq!(
        m.atomic_ram(pa, AtomicOp::LdAdd, 1, 0, 8).unwrap(),
        Some(initial)
    );
    word.read(0, &mut buf).unwrap();
    assert_eq!(u64::from_le_bytes(buf), initial + 1);
    word.write(0, &initial.to_le_bytes()).unwrap();

    let mut cpu = m.initial_cpu_state();
    cpu.pc = ENTRY_PA;
    cpu.x[1] = addr;
    cpu.x[2] = 3;
    cpu.x[5] = 0x1122_3344_5566_7788;
    cpu.x[6] = 0x8877_6655_4433_2211;
    cpu.x[9] = 0xffff_ffff_0000_0001;
    cpu.x[10] = u64::MAX;
    cpu.x[12] = 0xdead_beef_1234_5678;
    let out = execute(m, jit, cpu.clone(), ExitReason::Hvc(1));
    assert_eq!(out.x[3], initial);
    assert_eq!(out.x[4], initial + 3);
    assert_eq!(out.x[7], cpu.x[5]);
    assert_eq!(out.x[8], cpu.x[6]);
    assert_eq!(out.x[10], 0);
    assert_eq!(out.x[11], cpu.x[9]);
    assert_eq!(out.x[13], cpu.x[12]);
    word.read(0, &mut buf).unwrap();
    assert_eq!(u64::from_le_bytes(buf), cpu.x[12]);
}

#[test]
fn interpreter_and_jit_share_atomic_words_with_bar2_and_live_pool() {
    let _gate = LIVE_TEST_GATE.write().unwrap_or_else(|e| e.into_inner());
    let pool = fyrun_host::SharedRegion::new(SLICE as usize).unwrap();
    let (mut m, trace) = gpu_machine();
    let cb = CALLBACKS.get().unwrap();
    assert!(!m.is_ram_pa(Gpa(POOL), 8));
    // SAFETY: The page-aligned allocation outlives removal acknowledgement and the machine.
    unsafe { cb.pool_add.unwrap()(cb.ctx, POOL, pool.as_ptr().cast(), SLICE) };
    m.devices().gpu.transport().flush_pool().unwrap();
    assert!(trace.added.load(SeqCst));
    assert!(!m.is_ram_pa(Gpa(POOL), 0));
    assert!(!m.is_ram_pa(Gpa(POOL + SLICE - 8), 16));
    write_words(
        m.memory(),
        ENTRY_PA,
        &[
            0xf8e2_0023, // LDADDAL X2, X3, [X1]
            0x9100_0c64, // ADD X4, X3, #3
            0xc8e4_fc25, // CASAL X4, X5, [X1]
            0xf8e6_8027, // SWPAL X6, X7, [X1]
            0xc85f_fc28, // LDAXR X8, [X1]
            0xc80a_fc29, // STLXR W10, X9, [X1]
            0xc8df_fc2b, // LDAR X11, [X1]
            0xc89f_fc2c, // STLR X12, [X1]
            0xc8df_fc2d, // LDAR X13, [X1]
            HVC_1,
        ],
    );
    for jit in [false, true] {
        check_shared_word(&mut m, BAR2 + 0x6520, jit);
        check_shared_word(&mut m, POOL + SLICE - 8, jit);
    }
    // SAFETY: Revoke exactly the live slice and retain its backing through flush.
    unsafe { cb.pool_remove.unwrap()(cb.ctx, POOL, SLICE) };
    m.devices().gpu.transport().flush_pool().unwrap();
    assert!(trace.removed.load(SeqCst));
    assert!(!m.is_ram_pa(Gpa(POOL + SLICE - 8), 8));
}

#[test]
fn dynamic_read_only_lease_rejects_writes_and_rmw() {
    use fyrun_memory::AlignedBacking;
    use fyrun_types::{AddressRangeKind, MemoryProt, VmmError};

    let mut m = crate::common::build_machine(16, 1);
    let pa = Gpa(POOL);
    m.memory()
        .map_region_slice(
            pa,
            Arc::new(AlignedBacking::allocate(4096).unwrap()),
            0,
            4096,
            AddressRangeKind::Firmware,
            MemoryProt::RX,
            false,
        )
        .unwrap();
    assert!(m.is_ram_pa(pa, 8));
    let mut buf = [0; 8];
    assert!(m.read_ram_scalar(pa, &mut buf).unwrap());
    let initial = u64::from_le_bytes(buf);
    assert!(matches!(
        m.write_ram_scalar(pa, &(!initial).to_le_bytes()),
        Err(VmmError::MemoryMap(_))
    ));
    assert!(matches!(
        m.atomic_ram(pa, AtomicOp::Cas, !initial, initial, 8),
        Err(VmmError::MemoryMap(_))
    ));
    assert_eq!(m.read_u64(pa.0).unwrap(), initial);
}

#[test]
fn interpreter_and_jit_abort_before_touching_bar0_or_unmapped_pool() {
    let _gate = LIVE_TEST_GATE.write().unwrap_or_else(|e| e.into_inner());
    let (mut m, trace) = gpu_machine();
    m.write_u32(REGISTER, 0x1234_5678).unwrap();
    assert_eq!(trace.value.load(SeqCst), 0x1234_5678);
    for (el, vector, esr) in [(0, 0x400, 0x9200_0010), (1, 0x200, 0x9600_0010)] {
        write_words(m.memory(), VECTOR_PA + vector, &[0xd400_0042]); // HVC #2
        for (insn, wnr) in [
            (0xb8e2_0023, 0x40), // LDADDAL W2, W3, [X1]
            (0x885f_7c23, 0),    // LDXR W3, [X1]
            (0x8803_7c22, 0x40), // STXR W3, W2, [X1]
        ] {
            write_words(m.memory(), ENTRY_PA, &[insn, HVC_1]);
            for addr in [REGISTER, POOL] {
                for jit in [false, true] {
                    let mut cpu = m.initial_cpu_state();
                    cpu.pc = ENTRY_PA;
                    cpu.sys.vbar_el1 = VECTOR_PA;
                    cpu.pstate.el = el;
                    cpu.pstate.spsel = el != 0;
                    cpu.x[1] = addr;
                    cpu.x[2] = 1;
                    cpu.x[3] = u64::MAX;
                    let out = execute(&m, jit, cpu, ExitReason::Hvc(2));
                    assert_eq!(out.sys.esr_el1, esr | wnr);
                    assert_eq!(out.sys.far_el1, addr);
                    assert_eq!(out.sys.elr_el1, ENTRY_PA);
                    assert_eq!(out.x[3], u64::MAX);
                    assert_eq!(trace.value.load(SeqCst), 0x1234_5678);
                }
            }
        }
    }
}
