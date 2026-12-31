//! Exit snapshots and control RPCs share the same ARM64 snapshot format.
pub(crate) use vmm_arm64_exec::platform::snapshot::{
    PAGE, combine, load_snapshot, publish_with, save_snapshot, validate_new_target,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};
    use vmm_arm64_exec::platform::{
        Arm64Machine,
        snapshot::{load_snapshot_with_cap, save_snapshot_with_cap},
    };
    use vmm_contracts::VmmError;
    type Result<T> = std::result::Result<T, VmmError>;
    use crate::arm64::io::flush_writable_disks;
    use std::sync::Arc;
    use vmm_arm64_exec::platform::{Arm64MachineConfig, RAM_BASE};
    use vmm_contracts::{BlockBackend, BlockCaps, DiskFormat};

    struct FailFlushDisk;
    impl BlockBackend for FailFlushDisk {
        fn caps(&self) -> BlockCaps {
            BlockCaps {
                format: DiskFormat::RawSparse,
                capacity_bytes: 4096,
                sector_size: 512,
                read_only: false,
                supports_trim: false,
                supports_flush: true,
            }
        }
        fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> Result<()> {
            Ok(())
        }
        fn write_at(&self, _offset: u64, _buf: &[u8]) -> Result<()> {
            Ok(())
        }
        fn flush(&self) -> Result<()> {
            Err(VmmError::Storage("injected flush failure".into()))
        }
        fn discard(&self, _offset: u64, _len: u64) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn vmstate_cap_is_symmetric_and_flush_failure_aborts_snapshot() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!(".debug/tmp/snap-unit-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("mkdir");
        let cfg = Arm64MachineConfig::new(RAM_BASE, 16 << 20);
        let machine = Arm64Machine::new(cfg).expect("machine");
        let cpu = machine.initial_cpu_state();
        let exact_cap = machine
            .save_smp_vmstate(std::slice::from_ref(&cpu))
            .expect("measure")
            .len() as u64;
        let ok_path = dir.join("ok.snap");
        let over_path = dir.join("over.snap");
        save_snapshot_with_cap(&machine, std::slice::from_ref(&cpu), &ok_path, exact_cap)
            .expect("exact cap save");
        assert!(load_snapshot_with_cap(&machine, &ok_path, &[], exact_cap).is_ok());
        assert!(
            save_snapshot_with_cap(&machine, &[cpu], &over_path, exact_cap - 1).is_err(),
            "save must reject len > cap"
        );
        assert!(!over_path.exists());
        assert!(
            load_snapshot_with_cap(&machine, &ok_path, &[], exact_cap - 1).is_err(),
            "restore must reject len > cap"
        );
        let flush_path = dir.join("flush-fail.snap");
        let disks: Vec<Arc<dyn BlockBackend>> = vec![Arc::new(FailFlushDisk)];
        let res = flush_writable_disks(&disks)
            .and_then(|()| save_snapshot(&machine, &[machine.initial_cpu_state()], &flush_path));
        assert!(res.is_err());
        assert!(!flush_path.exists());
        if let Err(e) = fs::remove_dir_all(&dir) {
            eprintln!("cleanup {}: {e}", dir.display());
        }
    }
}
