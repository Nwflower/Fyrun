//! CPU-state VMState codec (v5 with v1-v4 migration) and machine-wide SMP snapshot helpers.
use super::codec_pci::{GpuRestoreProxy, PciStateCodec};
use super::machine::Arm64Machine;
use super::{
    radio::Fence,
    snapshot::{combine, restore_with_rollback},
};
use crate::gic::snapshot::{Reader, Writer};
use crate::{CpuState, PauthKeys, Pstate, SystemRegisters};
use fyrun_core::vmstate::VmStateManager;
use fyrun_types::{
    ContractVersion, GuestArch, VMSTATE_MAGIC, VMSTATE_SCHEMA_V1, VmStateCodec, VmStateHeader,
    VmmError,
};
use std::io::{Cursor, Read, Write};
use std::sync::{Arc, Mutex};

const CPU_STATE_V1: u32 = 1;
const CPU_STATE_VERSION: u32 = 5;

pub struct CpuStateCodec {
    id: String,
    state: Mutex<CpuState>,
    machine: bool,
}

impl CpuStateCodec {
    pub fn new(id: impl Into<String>, state: CpuState) -> Self {
        Self {
            id: id.into(),
            state: Mutex::new(state),
            machine: false,
        }
    }

    // Keep the existing v3/v4 formats whenever all three new flags are clear.
    fn wire_version(&self, cpu: &CpuState) -> u32 {
        if cpu.uao || cpu.dit || cpu.ssbs {
            CPU_STATE_VERSION
        } else if self.machine || cpu.pan {
            4
        } else {
            3
        }
    }

    pub fn take(&self) -> Result<CpuState, VmmError> {
        self.state
            .lock()
            .map(|state| state.clone())
            .map_err(|_| VmmError::VmState("CPU state lock poisoned".into()))
    }
}

pub(super) fn write_pauth(w: &mut Writer, keys: &PauthKeys) {
    for key in [keys.ia, keys.ib, keys.da, keys.db, keys.ga] {
        write_u128(w, key);
    }
}

pub(super) fn read_pauth(r: &mut Reader<'_>) -> Result<PauthKeys, VmmError> {
    Ok(PauthKeys {
        ia: read_u128(r)?,
        ib: read_u128(r)?,
        da: read_u128(r)?,
        db: read_u128(r)?,
        ga: read_u128(r)?,
    })
}

pub(super) fn write_u128(w: &mut Writer, value: u128) {
    w.u64(value as u64);
    w.u64((value >> 64) as u64);
}

pub(super) fn read_u128(r: &mut Reader<'_>) -> Result<u128, VmmError> {
    let low = r.u64()?;
    let high = r.u64()?;
    Ok(u128::from(low) | (u128::from(high) << 64))
}

fn serialize_cpu(cpu: &CpuState, version: u32) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(version);
    for value in &cpu.x {
        w.u64(*value);
    }
    w.u64(cpu.sp_el0);
    w.u64(cpu.sp_el1);
    w.u64(cpu.pc);
    w.u8(cpu.pstate.nzcv);
    w.u8(cpu.pstate.daif);
    w.u8(cpu.pstate.el);
    w.u8(u8::from(cpu.pstate.spsel));
    for value in &cpu.v {
        write_u128(&mut w, *value);
    }
    w.u32(cpu.fpcr);
    w.u32(cpu.fpsr);
    let sys = &cpu.sys;
    for value in [
        sys.sctlr_el1,
        sys.tcr_el1,
        sys.ttbr0_el1,
        sys.ttbr1_el1,
        sys.mair_el1,
        sys.vbar_el1,
        sys.esr_el1,
        sys.far_el1,
        sys.elr_el1,
        sys.spsr_el1,
        sys.cpacr_el1,
        sys.tpidr_el0,
        sys.tpidrro_el0,
        sys.tpidr_el1,
        sys.cntfrq_el0,
        sys.cntkctl_el1,
    ] {
        w.u64(value);
    }
    write_pauth(&mut w, &cpu.keys);
    let ext = &cpu.system_state;
    for value in [
        ext.csselr_el1,
        ext.contextidr_el1,
        ext.par_el1,
        ext.actlr_el1,
        ext.afsr0_el1,
        ext.afsr1_el1,
        ext.amair_el1,
        ext.mdscr_el1,
    ] {
        w.u64(value);
    }
    if version >= 4 {
        w.u8(u8::from(cpu.pan));
    }
    if version >= 5 {
        w.bytes(&[cpu.uao.into(), cpu.dit.into(), cpu.ssbs.into()]);
    }
    w.buf
}

fn read_flag(r: &mut Reader<'_>) -> Result<bool, VmmError> {
    match r.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(VmmError::VmState("invalid CPU PSTATE flag".into())),
    }
}

fn deserialize_cpu(expected_version: u32, bytes: &[u8]) -> Result<CpuState, VmmError> {
    let mut r = Reader::new(bytes);
    let version = r.u32()?;
    if version != expected_version || !matches!(version, CPU_STATE_V1..=CPU_STATE_VERSION) {
        return Err(VmmError::VmState("unsupported CPU state version".into()));
    }
    let mut x = [0u64; 31];
    for value in &mut x {
        *value = r.u64()?;
    }
    let sp_el0 = r.u64()?;
    let sp_el1 = r.u64()?;
    let pc = r.u64()?;
    let pstate = Pstate {
        nzcv: r.u8()?,
        daif: r.u8()?,
        el: r.u8()?,
        spsel: read_flag(&mut r)?,
    };
    if pstate.el > 1 || (pstate.el == 0 && pstate.spsel) {
        return Err(VmmError::VmState("invalid CPU pstate".into()));
    }
    let mut v = [0u128; 32];
    for value in &mut v {
        *value = read_u128(&mut r)?;
    }
    let (fpcr, fpsr) = if version >= 2 {
        (r.u32()?, r.u32()?)
    } else {
        (0, 0)
    };
    let mut sys_values = [0u64; 16];
    for value in &mut sys_values {
        *value = r.u64()?;
    }
    let sys = SystemRegisters {
        sctlr_el1: sys_values[0],
        tcr_el1: sys_values[1],
        ttbr0_el1: sys_values[2],
        ttbr1_el1: sys_values[3],
        mair_el1: sys_values[4],
        vbar_el1: sys_values[5],
        esr_el1: sys_values[6],
        far_el1: sys_values[7],
        elr_el1: sys_values[8],
        spsr_el1: sys_values[9],
        cpacr_el1: sys_values[10],
        tpidr_el0: sys_values[11],
        tpidrro_el0: sys_values[12],
        tpidr_el1: sys_values[13],
        cntfrq_el0: sys_values[14],
        cntkctl_el1: sys_values[15],
    };
    let keys = read_pauth(&mut r)?;
    let system_state = if version >= 3 {
        crate::SystemState {
            csselr_el1: r.u64()?,
            contextidr_el1: r.u64()?,
            par_el1: r.u64()?,
            actlr_el1: r.u64()?,
            afsr0_el1: r.u64()?,
            afsr1_el1: r.u64()?,
            amair_el1: r.u64()?,
            mdscr_el1: r.u64()?,
        }
    } else {
        crate::SystemState::default()
    };
    let pan = version >= 4 && read_flag(&mut r)?;
    let uao = version >= 5 && read_flag(&mut r)?;
    let dit = version >= 5 && read_flag(&mut r)?;
    let ssbs = version >= 5 && read_flag(&mut r)?;
    if !r.finished() {
        return Err(VmmError::VmState("trailing bytes in CPU state".into()));
    }
    Ok(CpuState {
        x,
        sp_el0,
        sp_el1,
        pc,
        pstate,
        pan,
        uao,
        dit,
        ssbs,
        v,
        fpcr,
        fpsr,
        sys,
        keys,
        system_state,
    })
}

impl VmStateCodec for CpuStateCodec {
    fn device_kind(&self) -> &'static str {
        "arm64-cpu"
    }
    fn instance_id(&self) -> String {
        self.id.clone()
    }
    fn state_version(&self) -> u32 {
        self.state
            .lock()
            .map_or(CPU_STATE_VERSION, |s| self.wire_version(&s))
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        let state = self
            .state
            .lock()
            .map_err(|_| VmmError::VmState("CPU state lock poisoned".into()))?;
        writer
            .write_all(&serialize_cpu(&state, self.wire_version(&state)))
            .map_err(|e| VmmError::VmState(format!("write CPU state: {e}")))
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        let mut bytes = Vec::new();
        reader
            .take(16 * 1024)
            .read_to_end(&mut bytes)
            .map_err(|e| VmmError::VmState(format!("read CPU state: {e}")))?;
        let restored = deserialize_cpu(version, &bytes)?;
        *self
            .state
            .lock()
            .map_err(|_| VmmError::VmState("CPU state lock poisoned".into()))? = restored;
        Ok(())
    }
}

fn machine_header(machine: &Arm64Machine) -> VmStateHeader {
    let config = machine.config();
    VmStateHeader {
        magic: VMSTATE_MAGIC,
        schema_version: VMSTATE_SCHEMA_V1,
        contract_version: ContractVersion::CURRENT,
        guest_arch: GuestArch::Arm64,
        vcpu_count: config.vcpu_count,
        ram_bytes: config.platform.ram_size,
        arm64_pauth_policy: Some(config.exec_config.pauth_policy),
        disk_bindings: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Save,
    Capture,
    Restore,
    Rollback,
}

pub(super) type Codec = Arc<dyn VmStateCodec>;

// Outer save and restore transactions own readiness, quiesce and resume across
// VMState serialization, RAM persistence/writes, and PCI mapping commits.
struct DeferredResumeCodec(Codec);

impl VmStateCodec for DeferredResumeCodec {
    fn device_kind(&self) -> &'static str {
        self.0.device_kind()
    }
    fn instance_id(&self) -> String {
        self.0.instance_id()
    }
    fn state_version(&self) -> u32 {
        self.0.state_version()
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        self.0.save_to(writer)
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        self.0.load_from(version, reader)
    }
}

// Match VmStateManager's key order and unwind only the successfully stopped prefix.
pub(super) struct DevicePause {
    devices: Vec<Codec>,
    paused: usize,
    pub(super) unwind_on_drop: bool,
}

impl DevicePause {
    pub(super) fn new(mut devices: Vec<Codec>) -> Self {
        devices.sort_by_cached_key(|c| (c.device_kind(), c.instance_id()));
        Self {
            devices,
            paused: 0,
            unwind_on_drop: true,
        }
    }

    pub(super) fn check_save_ready(&self) -> Result<(), VmmError> {
        for codec in &self.devices {
            codec.check_save_ready()?;
        }
        Ok(())
    }

    pub(super) fn quiesce(&mut self) -> Result<(), VmmError> {
        for codec in &self.devices {
            codec.quiesce()?;
            self.paused += 1;
        }
        Ok(())
    }

    pub(super) fn resume(&mut self) -> Result<(), VmmError> {
        let prefix = std::mem::take(&mut self.paused);
        let mut result = Ok(());
        for codec in self.devices[..prefix].iter().rev() {
            result = combine(result, codec.resume());
        }
        result
    }
}

impl Drop for DevicePause {
    fn drop(&mut self) {
        if self.unwind_on_drop
            && self.paused > 0
            && let Err(e) = self.resume()
        {
            eprintln!("device quiesce unwind failed: {e}");
        }
    }
}

fn register_codecs(
    machine: &Arm64Machine,
    cpus: &[Arc<CpuStateCodec>],
    phase: Phase,
) -> Result<(VmStateManager, Vec<Codec>), VmmError> {
    let mut manager = VmStateManager::new(machine_header(machine))?;
    let devices = machine.devices();
    let gpu: Codec = if phase == Phase::Save {
        devices.gpu.clone()
    } else {
        Arc::new(GpuRestoreProxy(devices.gpu.clone()))
    };
    let mut codecs: Vec<Codec> = vec![
        machine.gic().clone(),
        machine.timer().clone(),
        machine.uart().clone(),
        machine.rtc().clone(),
        machine.psci().clone(),
        gpu,
        devices.nvme.clone(),
        devices.xhci.clone(),
        devices.virtio_blk.clone(),
        devices.virtio_net.clone(),
        devices.virtio_gpu.clone(),
    ];
    // Preserve codec order for existing snapshots.
    for sound in &devices.virtio_sound {
        codecs.push(sound.clone());
    }
    codecs.push(devices.virtio_input_keyboard.clone());
    codecs.push(devices.virtio_input_tablet.clone());
    codecs.push(devices.virtio_rng.clone());
    codecs.push(match &devices.radio {
        Some(radio) => radio.codec.clone(),
        None => devices.wlan.clone(),
    });
    codecs.push(Arc::new(PciStateCodec {
        host: machine.pci().clone(),
    }));
    if let Some(profile) = &machine.profile {
        codecs.push(Arc::new(profile.clone()));
    }
    for cpu in cpus {
        codecs.push(cpu.clone());
    }
    match machine.vmapple() {
        None => codecs.push(machine.aux().clone()),
        Some(avp) => {
            codecs.push(avp.clone());
            if let Some(blk) = &avp.aux_blk {
                codecs.push(blk.clone());
            }
        }
    }
    for device in [&devices.virtio_fs, &devices.virtio_console]
        .into_iter()
        .flatten()
    {
        codecs.push(device.clone());
    }
    if let Some(plugin) = &devices.plugin {
        codecs.push(plugin.clone());
    }
    if let Some(vsock) = &devices.virtio_vsock {
        codecs.push(Arc::new(super::codec_pci::VsockCodec {
            device: vsock.clone(),
            bridge: devices.stream_bridge.clone(),
            rollback: phase == Phase::Rollback,
        }));
    }
    for codec in &codecs {
        manager.register(Arc::new(DeferredResumeCodec(codec.clone())))?;
    }
    Ok((manager, codecs))
}

fn save_with_cpus<T>(
    machine: &Arm64Machine,
    cpus: &[CpuState],
    persist: impl FnOnce(Vec<u8>) -> Result<T, VmmError>,
) -> Result<T, VmmError> {
    if machine.gate.vcpus_active() {
        return Err(VmmError::VmState(
            "vCPUs must be paused before saving state".into(),
        ));
    }
    let fence = Fence::acquire(machine.devices().radio.as_ref())?;
    let saved = save_manager(machine, cpus, Phase::Save).and_then(|(manager, devices)| {
        let mut pause = DevicePause::new(devices);
        pause.check_save_ready()?;
        let body = pause.quiesce().and_then(|()| {
            let mut cursor = Cursor::new(Vec::new());
            manager.save(&mut cursor)?;
            persist(cursor.into_inner())
        });
        combine(body, pause.resume())
    });
    combine(saved, fence.release())
}

pub(super) fn save_manager(
    machine: &Arm64Machine,
    cpus: &[CpuState],
    phase: Phase,
) -> Result<(VmStateManager, Vec<Codec>), VmmError> {
    let codecs: Vec<_> = cpus
        .iter()
        .enumerate()
        .map(|(i, c)| {
            Arc::new(CpuStateCodec {
                machine: true,
                ..CpuStateCodec::new(format!("cpu{i}"), c.clone())
            })
        })
        .collect();
    register_codecs(machine, &codecs, phase)
}

pub(super) fn restore_once(
    machine: &Arm64Machine,
    bytes: &[u8],
    cpu_count: usize,
    phase: Phase,
) -> Result<Vec<CpuState>, VmmError> {
    let codecs: Vec<_> = (0..cpu_count)
        .map(|i| Arc::new(CpuStateCodec::new(format!("cpu{i}"), CpuState::default())))
        .collect();
    let (manager, _) = register_codecs(machine, &codecs, phase)?;
    machine.pci().vacate_bars()?;
    manager.restore(&mut Cursor::new(bytes))?;
    machine.pci().commit_restored_mappings()?;
    codecs.iter().map(|c| c.take()).collect()
}

pub fn save_machine_vmstate(machine: &Arm64Machine, cpu: &CpuState) -> Result<Vec<u8>, VmmError> {
    save_with_cpus(machine, std::slice::from_ref(cpu), Ok)
}

pub fn restore_machine_vmstate(machine: &Arm64Machine, bytes: &[u8]) -> Result<CpuState, VmmError> {
    let mut cpus = restore_with_rollback(machine, bytes, 1, None)?;
    cpus.pop()
        .ok_or_else(|| VmmError::VmState("missing cpu0 in restored state".into()))
}

pub fn save_smp_vmstate(machine: &Arm64Machine, cpus: &[CpuState]) -> Result<Vec<u8>, VmmError> {
    save_smp_with(machine, cpus, Ok)
}

pub(super) fn save_smp_with<T>(
    machine: &Arm64Machine,
    cpus: &[CpuState],
    persist: impl FnOnce(Vec<u8>) -> Result<T, VmmError>,
) -> Result<T, VmmError> {
    if cpus.len() != usize::from(machine.config().vcpu_count) {
        return Err(VmmError::VmState(format!(
            "SMP snapshot expected {} CPUs, got {}",
            machine.config().vcpu_count,
            cpus.len()
        )));
    }
    save_with_cpus(machine, cpus, persist)
}

pub fn restore_smp_vmstate(
    machine: &Arm64Machine,
    bytes: &[u8],
) -> Result<Vec<CpuState>, VmmError> {
    restore_with_rollback(
        machine,
        bytes,
        usize::from(machine.config().vcpu_count),
        None,
    )
}
