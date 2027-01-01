//! Stopped interpreter checkpoint for the 100-cycle loop. Include the CPU,
//! platform devices and the entire RAM span. The separate RVMMAR64 probe
//! covers PCI and the GPU's 1 GiB BAR2 via the full machine snapshot path.
use super::{Result, ensure};
use fyrun_arm64::CpuState;
use fyrun_core::vmstate::VmStateManager;
use fyrun_machine_arm64::{
    Arm64Machine,
    platform::{RAM_BASE, codec::CpuStateCodec},
};
use fyrun_types::{
    ContractVersion, Gpa, GuestArch, GuestMemory, VMSTATE_MAGIC, VMSTATE_SCHEMA_V1, VmStateCodec,
    VmStateHeader, VmmError,
};
use std::{
    io::{Cursor, Read, Write},
    sync::Arc,
};

struct Ram {
    memory: Arc<dyn GuestMemory>,
    bytes: usize,
}

impl VmStateCodec for Ram {
    fn device_kind(&self) -> &'static str {
        "ram"
    }
    fn instance_id(&self) -> String {
        "vmapple".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    // Single-thread interpreter is stopped and no asynchronous DMA is submitted.
    fn quiesce(&self) -> std::result::Result<(), VmmError> {
        Ok(())
    }
    fn resume(&self) -> std::result::Result<(), VmmError> {
        Ok(())
    }
    fn save_to(&self, out: &mut dyn Write) -> std::result::Result<(), VmmError> {
        let mut bytes = vec![0; self.bytes];
        self.memory.read_gpa(Gpa(RAM_BASE), &mut bytes)?;
        out.write_all(&bytes)
            .map_err(|e| VmmError::VmState(e.to_string()))
    }
    fn load_from(&self, version: u32, input: &mut dyn Read) -> std::result::Result<(), VmmError> {
        let mut bytes = vec![];
        input
            .take(self.bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| VmmError::VmState(e.to_string()))?;
        if version != self.state_version() || bytes.len() != self.bytes {
            return Err(VmmError::VmState("invalid RAM section".into()));
        }
        self.memory.write_gpa(Gpa(RAM_BASE), &bytes)
    }
}

fn manager(m: &Arm64Machine, cpu: Arc<CpuStateCodec>) -> Result<VmStateManager> {
    let cfg = m.config();
    let mut vm = VmStateManager::new(VmStateHeader {
        magic: VMSTATE_MAGIC,
        schema_version: VMSTATE_SCHEMA_V1,
        contract_version: ContractVersion::CURRENT,
        guest_arch: GuestArch::Arm64,
        vcpu_count: cfg.vcpu_count,
        ram_bytes: cfg.platform.ram_size,
        arm64_pauth_policy: Some(cfg.exec_config.pauth_policy),
        disk_bindings: None,
    })?;
    vm.register(cpu)?;
    vm.register(m.gic().clone())?;
    vm.register(m.timer().clone())?;
    vm.register(m.uart().clone())?;
    vm.register(m.rtc().clone())?;
    vm.register(m.aux().clone())?;
    vm.register(m.psci().clone())?;
    vm.register(Arc::new(Ram {
        memory: m.memory().clone(),
        bytes: cfg.platform.ram_size as usize,
    }))?;
    Ok(vm)
}

pub(super) fn save(m: &Arm64Machine, state: &CpuState) -> Result<Vec<u8>> {
    let mut bytes = Cursor::new(Vec::new());
    manager(m, Arc::new(CpuStateCodec::new("cpu0", state.clone())))?.save(&mut bytes)?;
    Ok(bytes.into_inner())
}

pub(super) fn restore(m: &Arm64Machine, data: &[u8]) -> Result<CpuState> {
    let cpu = Arc::new(CpuStateCodec::new("cpu0", CpuState::default()));
    let vm = manager(m, cpu.clone())?;
    let sections = vm.restore(&mut Cursor::new(data))?;
    ensure(
        sections.len() == vm.device_count(),
        "missing vmapple section",
    )?;
    Ok(cpu.take()?)
}
