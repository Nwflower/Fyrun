//! Snapshot quiesce-window tests for ARM64 native GPU RAM import:
//! devices stay quiesced until all guest RAM is written, and always resume on failure.
use super::fixture::{POOL, Trace, api, config};
use fyrun_machine_arm64::Arm64Machine;
use fyrun_machine_arm64::platform::{
    Arm64MachineBackends, Arm64MachineConfig, NativeArm64GpuLibrary, RAM_BASE, gpu_abi::*, snapshot,
};
use fyrun_types::{Gpa, GuestMemory, VmmError};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};

const PRE_SAVE_MARKER: &[u8] = b"BEFORE-SNAPSHOT-SAVE";
const POST_RESUME_MARKER: &[u8] = b"AFTER-UNQUIESCE-TEST";

thread_local! {
    static SNAP_BASE: Cell<Option<RvgVtable>> = const { Cell::new(None) };
    static SNAP_HOST_PTR: Cell<*mut u8> = const { Cell::new(std::ptr::null_mut()) };
    #[cfg(windows)]
    static SNAP_SECTION: Cell<Handle> = const { Cell::new(std::ptr::null_mut()) };
    static QUIESCE_CALLS: Cell<Option<Arc<AtomicU32>>> = const { Cell::new(None) };
    static UNQUIESCE_CALLS: Cell<Option<Arc<AtomicU32>>> = const { Cell::new(None) };
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn MapViewOfFile(
        mapping: Handle,
        access: u32,
        hi: u32,
        lo: u32,
        size: usize,
    ) -> *mut std::ffi::c_void;
    fn UnmapViewOfFile(ptr: *mut std::ffi::c_void) -> i32;
}

extern "C" fn snap_create(raw: *const RvgGraphicsDeviceConfig, out: *mut Handle) -> Status {
    // SAFETY: The adapter lends an initialized device config for the duration of create.
    let cfg = unsafe { &*raw };
    if !cfg.memory_map.is_null() {
        // SAFETY: Non-null map contains one valid RAM range for this machine.
        let range = unsafe { &*(*cfg.memory_map).ranges };
        SNAP_HOST_PTR.set(range.host_address.cast::<u8>());
    }
    #[cfg(windows)]
    if !cfg.memory_files.is_null() {
        // SAFETY: Non-null `memory_files` holds one `RvgMemoryRangeFile`.
        let file = unsafe { &*cfg.memory_files.cast::<RvgMemoryRangeFile>() };
        SNAP_SECTION.set(file.handle);
    }
    let Some(base) = SNAP_BASE.get() else {
        return RVG_ERR_INVALID_ARGUMENT;
    };
    // SAFETY: Forward borrowed arguments unchanged to the static fixture.
    unsafe { (base.create)(raw, out) }
}

extern "C" fn snap_quiesce(h: Handle, err: *mut std::ffi::c_char, len: usize) -> Status {
    QUIESCE_CALLS.with(|c| {
        if let Some(counter) = c.take() {
            counter.fetch_add(1, SeqCst);
            c.set(Some(counter));
        }
    });
    let Some(base) = SNAP_BASE.get() else {
        return RVG_ERR_INVALID_ARGUMENT;
    };
    // SAFETY: Forward handle and error buffer to the static fixture.
    unsafe { (base.quiesce)(h, err, len) }
}

extern "C" fn snap_unquiesce(h: Handle) -> Status {
    UNQUIESCE_CALLS.with(|c| {
        if let Some(counter) = c.take() {
            counter.fetch_add(1, SeqCst);
            c.set(Some(counter));
        }
    });
    let Some(base) = SNAP_BASE.get() else {
        return RVG_ERR_INVALID_ARGUMENT;
    };
    // SAFETY: Forward live handle to the static fixture.
    let status = unsafe { (base.unquiesce)(h) };
    // Simulate a native GPU worker writing into guest RAM via its imported section
    // immediately after unquiesce. This write must NEVER land inside the snapshot.
    #[cfg(windows)]
    {
        let section = SNAP_SECTION.get();
        assert!(
            !section.is_null(),
            "expected shared Windows section handle during snapshot test"
        );
        // SAFETY: `section` is the retained RAM section handle; FILE_MAP_WRITE = 2.
        let view = unsafe { MapViewOfFile(section, 2, 0, 0, 4096) };
        assert!(!view.is_null(), "MapViewOfFile failed on imported section");
        // SAFETY: Page 0 is mapped writable for 4096 bytes.
        unsafe {
            fyrun_types::guest_mem_ops::guest_write_bytes(
                view.cast::<u8>().add(128),
                POST_RESUME_MARKER,
            );
            assert_ne!(UnmapViewOfFile(view), 0);
        }
    }
    #[cfg(not(windows))]
    {
        let ptr = SNAP_HOST_PTR.get();
        assert!(!ptr.is_null());
        // SAFETY: Page 0 of the retained imported RAM range is writable.
        unsafe {
            fyrun_types::guest_mem_ops::guest_write_bytes(ptr.add(128), POST_RESUME_MARKER);
        }
    }
    status
}

fn temp_snap_path(tag: &str) -> std::path::PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, SeqCst);
    std::env::temp_dir().join(format!(
        "fyrun-arm64-gpu-snap-{tag}-{}-{n}.snap",
        std::process::id()
    ))
}

fn build_snapshot_machine() -> (Arm64Machine, Arc<Trace>, Arc<AtomicU32>, Arc<AtomicU32>) {
    let trace = Arc::new(Trace::default());
    let base = api(trace.clone());
    let q_calls = Arc::new(AtomicU32::new(0));
    let u_calls = Arc::new(AtomicU32::new(0));
    SNAP_BASE.set(Some(base));
    SNAP_HOST_PTR.set(std::ptr::null_mut());
    #[cfg(windows)]
    SNAP_SECTION.set(std::ptr::null_mut());
    QUIESCE_CALLS.set(Some(q_calls.clone()));
    UNQUIESCE_CALLS.set(Some(u_calls.clone()));
    let wrapped = RvgVtable {
        create: snap_create,
        quiesce: snap_quiesce,
        unquiesce: snap_unquiesce,
        ..base
    };
    let cfg = Arm64MachineConfig::vmapple(16 << 20).with_pool_room(POOL, config().pool_size);
    let backends = Arm64MachineBackends {
        // SAFETY: Static fixture exports follow the pinned ABI contract.
        native_gpu: Some(unsafe {
            NativeArm64GpuLibrary::from_static_vtable(wrapped, Default::default())
        }),
        ..Default::default()
    };
    let m = Arm64Machine::new_with_backends(cfg, backends).unwrap();
    (m, trace, q_calls, u_calls)
}

#[test]
fn snapshot_keeps_gpu_quiesced_until_ram_written() {
    let (m, trace, q_calls, u_calls) = build_snapshot_machine();
    m.memory()
        .write_gpa(Gpa(RAM_BASE + 64), PRE_SAVE_MARKER)
        .unwrap();

    let path = temp_snap_path("quiesce");
    let _ = std::fs::remove_file(&path);
    snapshot::save_snapshot(&m, &[m.initial_cpu_state()], &path).unwrap();

    // GPU was quiesced once and resumed once after RAM persistence completed.
    assert_eq!(q_calls.load(SeqCst), 1);
    assert_eq!(u_calls.load(SeqCst), 1);
    assert!(!trace.stopped.load(SeqCst));

    // Confirm unquiesce actually wrote the post-resume marker into live guest RAM.
    let mut live_marker = [0u8; POST_RESUME_MARKER.len()];
    m.memory()
        .read_gpa(Gpa(RAM_BASE + 128), &mut live_marker)
        .unwrap();
    assert_eq!(&live_marker, POST_RESUME_MARKER);

    // Inspect the saved snapshot RAM section: pre-save marker MUST be present,
    // while the post-resume marker written inside unquiesce MUST NOT appear.
    let data = std::fs::read(&path).unwrap();
    let vmstate_len = u64::from_le_bytes(data[28..36].try_into().unwrap()) as usize;
    let ram_section = &data[36 + vmstate_len..];
    assert!(
        ram_section
            .windows(PRE_SAVE_MARKER.len())
            .any(|w| w == PRE_SAVE_MARKER),
        "expected pre-save RAM marker in snapshot"
    );
    assert!(
        !ram_section
            .windows(POST_RESUME_MARKER.len())
            .any(|w| w == POST_RESUME_MARKER),
        "post-unquiesce marker leaked into snapshot RAM"
    );

    let _ = std::fs::remove_file(&path);
    m.devices().gpu.transport().close().unwrap();
}

#[test]
fn failed_snapshot_save_resumes_quiesced_devices() {
    let (m, trace, q_calls, u_calls) = build_snapshot_machine();

    // 1. Failure inside persist due to VMState cap violation.
    let cap_path = temp_snap_path("cap-fail");
    let _ = std::fs::remove_file(&cap_path);
    let err = snapshot::save_snapshot_with_cap(&m, &[m.initial_cpu_state()], &cap_path, 1)
        .expect_err("cap=1 must fail");
    assert!(err.to_string().contains("outside 1..=1"), "{err}");
    assert_eq!(q_calls.load(SeqCst), 1);
    assert_eq!(u_calls.load(SeqCst), 1);
    assert!(!trace.stopped.load(SeqCst));
    assert!(!cap_path.exists());

    // 2. Failure inside persist during staging file creation (non-existent parent directory).
    let missing_dir = std::env::temp_dir()
        .join(format!("fyrun-missing-parent-{}", std::process::id()))
        .join("out.snap");
    let err = snapshot::save_snapshot(&m, &[m.initial_cpu_state()], &missing_dir)
        .expect_err("missing parent dir must fail");
    assert!(!err.to_string().is_empty());
    assert_eq!(q_calls.load(SeqCst), 2);
    assert_eq!(u_calls.load(SeqCst), 2);
    assert!(!trace.stopped.load(SeqCst));

    m.devices().gpu.transport().close().unwrap();
}

#[test]
fn snapshot_save_rejects_running_unpaused_vcpus() {
    let m = Arc::new(Arm64Machine::new(Arm64MachineConfig::vmapple(16 << 20)).unwrap());
    let session = m.begin_external_run(false).unwrap();
    let path = temp_snap_path("active-vcpus");
    let _ = std::fs::remove_file(&path);
    let err = snapshot::save_snapshot(&m, &[m.initial_cpu_state()], &path)
        .expect_err("must reject snapshot while vCPUs are active and unpaused");
    assert!(matches!(err, VmmError::VmState(ref msg) if msg.contains("paused")));
    assert!(!path.exists());
    drop(session);
}
