//! PSCI v1.1 and VMApple CPU services on the ARM64 HVC/SMC conduit.
use crate::gic::snapshot::{Reader, Writer};
use crate::gic::state::mpidr_to_vcpu as mpidr_to_vcpu_checked;
use crate::platform::apple::pac_hvc::PacState;
use crate::platform::codec::{read_u128, write_u128};
use crate::{HvcOutcome, PauthKeys};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use vmm_contracts::{VmStateCodec, VmmError};

pub const PSCI_VERSION: u64 = 0x8400_0000;
pub const PSCI_CPU_SUSPEND: u64 = 0x8400_0001;
pub const PSCI_CPU_SUSPEND_64: u64 = 0xC400_0001;
pub const PSCI_CPU_OFF: u64 = 0x8400_0002;
pub const PSCI_CPU_ON: u64 = 0x8400_0003;
pub const PSCI_CPU_ON_64: u64 = 0xC400_0003;
pub const PSCI_AFFINITY_INFO: u64 = 0x8400_0004;
pub const PSCI_AFFINITY_INFO_64: u64 = 0xC400_0004;
pub const PSCI_MIGRATE_INFO_TYPE: u64 = 0x8400_0006;
pub const PSCI_SYSTEM_OFF: u64 = 0x8400_0008;
pub const PSCI_SYSTEM_RESET: u64 = 0x8400_0009;
pub const PSCI_FEATURES: u64 = 0x8400_000A;

/// XNU VMAPPLE_PAC_SET_INITIAL_STATE.
pub const VMAPPLE_CPU_INITIALIZE: u64 = 0xc100_0000;
pub const VMAPPLE_PAC_SET_B_KEYS: u64 = 0xc100_0003;

const RET_SUCCESS: u64 = 0;
pub(in crate::platform) const RET_NOT_SUPPORTED: u64 = u64::MAX;
pub(in crate::platform) const RET_INVALID_PARAMS: u64 = u64::MAX - 1;
const RET_ALREADY_ON: u64 = u64::MAX - 3;
const RET_INVALID_ADDRESS: u64 = u64::MAX - 8;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PowerState {
    On = 0,
    Off = 1,
    OnPending = 2,
}

impl PauthKeys {
    pub(in crate::platform) fn write_to(&self, w: &mut Writer) {
        for key in [self.ia, self.ib, self.da, self.db, self.ga] {
            write_u128(w, key);
        }
    }

    pub(in crate::platform) fn read_from(r: &mut Reader<'_>) -> Result<Self, VmmError> {
        Ok(Self {
            ia: read_u128(r)?,
            ib: read_u128(r)?,
            da: read_u128(r)?,
            db: read_u128(r)?,
            ga: read_u128(r)?,
        })
    }
}

// Platform::hvc/smc exposes only the register file. Scope the extra input
// to that exact synchronous call, including nested calls and unwinding.
// The address is an identity token only and is never dereferenced.
struct CallKeys {
    registers: *const [u64; 31],
    keys: PauthKeys,
}

thread_local! {
    static CALL: std::cell::Cell<Option<CallKeys>> = const { std::cell::Cell::new(None) };
}

pub(crate) struct CpuOnGuard(Option<CallKeys>);

impl CpuOnGuard {
    pub(crate) fn enter(imm: u16, cpu: &crate::CpuState) -> Option<Self> {
        (imm == 0 && matches!(cpu.x[0], PSCI_CPU_ON | PSCI_CPU_ON_64)).then(|| {
            Self(CALL.replace(Some(CallKeys {
                registers: &cpu.x,
                keys: cpu.keys.clone(),
            })))
        })
    }

    fn consume(registers: &[u64; 31]) -> PauthKeys {
        if let Some(call) = CALL.take() {
            if std::ptr::eq(call.registers, registers) {
                return call.keys;
            }
            CALL.set(Some(call));
        }
        PauthKeys::default()
    }
}

impl Drop for CpuOnGuard {
    fn drop(&mut self) {
        CALL.set(self.0.take());
    }
}

#[derive(Clone)]
pub struct SecondaryStart {
    pub entry: u64,
    pub context_id: u64,
    pub keys: PauthKeys,
}

struct PsciState {
    pac: Option<PacState>,
    power: Vec<PowerState>,
    starts: Vec<Option<SecondaryStart>>,
    system_off: bool,
    system_reset: bool,
    last_cpu_off: Option<u16>,
}

pub struct Psci {
    strict_vmapple_smccc: bool,
    state: Mutex<PsciState>,
}

fn supported(fn_id: u64) -> bool {
    matches!(
        fn_id,
        PSCI_VERSION
            | PSCI_CPU_SUSPEND
            | PSCI_CPU_SUSPEND_64
            | PSCI_CPU_OFF
            | PSCI_CPU_ON
            | PSCI_CPU_ON_64
            | PSCI_AFFINITY_INFO
            | PSCI_AFFINITY_INFO_64
            | PSCI_MIGRATE_INFO_TYPE
            | PSCI_SYSTEM_OFF
            | PSCI_SYSTEM_RESET
            | PSCI_FEATURES
    )
}

fn mpidr_to_vcpu(mpidr: u64, vcpus: usize) -> Option<usize> {
    mpidr_to_vcpu_checked(mpidr).filter(|vcpu| *vcpu < vcpus)
}

impl Psci {
    pub fn new(vcpu_count: u16) -> Result<Arc<Self>, VmmError> {
        Self::for_board(vcpu_count, false, 0)
    }

    pub(in crate::platform) fn for_board(
        vcpu_count: u16,
        strict_vmapple_smccc: bool,
        ecid: u64,
    ) -> Result<Arc<Self>, VmmError> {
        if vcpu_count == 0 || vcpu_count > 64 {
            return Err(VmmError::InvalidConfig(format!(
                "PSCI vcpu_count {vcpu_count} outside 1..=64"
            )));
        }
        let count = usize::from(vcpu_count);
        let mut power = vec![PowerState::Off; count];
        if let Some(first) = power.first_mut() {
            *first = PowerState::On;
        }
        Ok(Arc::new(Self {
            strict_vmapple_smccc,
            state: Mutex::new(PsciState {
                pac: strict_vmapple_smccc.then(|| PacState::new(ecid, count)),
                power,
                starts: vec![None; count],
                system_off: false,
                system_reset: false,
                last_cpu_off: None,
            }),
        }))
    }

    fn lock(&self) -> Result<MutexGuard<'_, PsciState>, VmmError> {
        self.state
            .lock()
            .map_err(|_| VmmError::Device("PSCI lock poisoned".into()))
    }

    pub(in crate::platform) fn set_pac_ecid(&self, ecid: u64) -> Result<(), VmmError> {
        if self.strict_vmapple_smccc {
            let mut st = self.lock()?;
            st.pac = Some(PacState::new(ecid, st.power.len()));
        }
        Ok(())
    }

    pub(in crate::platform) fn pac_hvc(
        &self,
        vcpu: u16,
        x: &mut [u64; 31],
        keys: &mut PauthKeys,
    ) -> Result<bool, VmmError> {
        if !self.strict_vmapple_smccc || !(VMAPPLE_CPU_INITIALIZE..=0xc100_00ff).contains(&x[0]) {
            return Ok(false);
        }
        let mut st = self.lock()?;
        let pac = st
            .pac
            .as_mut()
            .ok_or_else(|| VmmError::Device("missing VMApple PAC state".into()))?;
        pac.handle(vcpu, x, keys);
        Ok(true)
    }

    pub fn handle(&self, vcpu: u16, registers: &mut [u64; 31]) -> Result<HvcOutcome, VmmError> {
        let fn_id = registers[0];
        // Register-only callers (including SMC) cannot install keys.
        if (VMAPPLE_CPU_INITIALIZE..=0xc100_00ff).contains(&fn_id) {
            registers[0] = if !self.strict_vmapple_smccc && fn_id == VMAPPLE_CPU_INITIALIZE {
                RET_SUCCESS
            } else {
                RET_NOT_SUPPORTED
            };
            return Ok(HvcOutcome::Continue);
        }
        let mut st = self.lock()?;
        let count = st.power.len();
        let vcpu_index = usize::from(vcpu);
        match fn_id {
            PSCI_VERSION => registers[0] = 0x0001_0001,
            PSCI_FEATURES => {
                registers[0] = if supported(registers[1]) {
                    RET_SUCCESS
                } else {
                    RET_NOT_SUPPORTED
                };
            }
            PSCI_MIGRATE_INFO_TYPE => registers[0] = 2,
            PSCI_CPU_SUSPEND | PSCI_CPU_SUSPEND_64 => {
                // VirtualMac accepts a state ID and power type. LinuxVirt is standby-only.
                let allowed = if self.strict_vmapple_smccc {
                    0x1_ffff
                } else {
                    0
                };
                if registers[1] & !allowed != 0 {
                    registers[0] = RET_INVALID_PARAMS;
                    return Ok(HvcOutcome::Continue);
                }
                registers[0] = RET_SUCCESS;
                return Ok(HvcOutcome::Wfi);
            }
            PSCI_CPU_OFF => {
                if let Some(slot) = st.power.get_mut(vcpu_index) {
                    *slot = PowerState::Off;
                }
                if let Some(start) = st.starts.get_mut(vcpu_index) {
                    *start = None;
                }
                st.last_cpu_off = Some(vcpu);
                return Ok(HvcOutcome::CpuOff);
            }
            PSCI_CPU_ON | PSCI_CPU_ON_64 => {
                let Some(target) = mpidr_to_vcpu(registers[1], count) else {
                    registers[0] = RET_INVALID_PARAMS;
                    return Ok(HvcOutcome::Continue);
                };
                let entry = registers[2];
                let context_id = registers[3];
                if entry & 3 != 0 {
                    registers[0] = RET_INVALID_ADDRESS;
                } else if target == vcpu_index || st.power[target] != PowerState::Off {
                    registers[0] = RET_ALREADY_ON;
                } else {
                    st.power[target] = PowerState::On;
                    st.starts[target] = Some(SecondaryStart {
                        entry,
                        context_id,
                        keys: CpuOnGuard::consume(registers),
                    });
                    registers[0] = RET_SUCCESS;
                }
            }
            PSCI_AFFINITY_INFO | PSCI_AFFINITY_INFO_64 => {
                let level = registers[2];
                if level != 0 {
                    registers[0] = RET_INVALID_PARAMS;
                } else {
                    match mpidr_to_vcpu(registers[1], count) {
                        Some(target) => registers[0] = st.power[target] as u64,
                        None => registers[0] = RET_INVALID_PARAMS,
                    }
                }
            }
            PSCI_SYSTEM_OFF => {
                st.system_off = true;
                return Ok(HvcOutcome::SystemOff);
            }
            PSCI_SYSTEM_RESET => {
                st.system_reset = true;
                return Ok(HvcOutcome::SystemReset);
            }
            _ => registers[0] = RET_NOT_SUPPORTED,
        }
        Ok(HvcOutcome::Continue)
    }

    pub(in crate::platform) fn reset(&self) -> Result<(), VmmError> {
        let mut st = self.lock()?;
        if let Some(pac) = &mut st.pac {
            pac.reset();
        }
        st.power.fill(PowerState::Off);
        st.power[0] = PowerState::On;
        st.starts.fill(None);
        st.system_off = false;
        st.system_reset = false;
        st.last_cpu_off = None;
        Ok(())
    }

    pub fn power_state(&self, vcpu: u16) -> Result<Option<u8>, VmmError> {
        Ok(self
            .lock()?
            .power
            .get(usize::from(vcpu))
            .map(|state| *state as u8))
    }

    pub fn is_online(&self, vcpu: u16) -> Result<bool, VmmError> {
        Ok(self
            .lock()?
            .power
            .get(usize::from(vcpu))
            .is_some_and(|state| *state == PowerState::On))
    }

    pub fn secondary_start(&self, vcpu: u16) -> Result<Option<SecondaryStart>, VmmError> {
        Ok(self
            .lock()?
            .starts
            .get(usize::from(vcpu))
            .cloned()
            .flatten())
    }

    pub fn take_secondary_start(&self, vcpu: u16) -> Result<Option<SecondaryStart>, VmmError> {
        let mut st = self.lock()?;
        Ok(st.starts.get_mut(usize::from(vcpu)).and_then(Option::take))
    }

    pub fn last_cpu_off(&self) -> Result<Option<u16>, VmmError> {
        Ok(self.lock()?.last_cpu_off)
    }

    pub fn system_off(&self) -> Result<bool, VmmError> {
        Ok(self.lock()?.system_off)
    }

    pub fn system_reset(&self) -> Result<bool, VmmError> {
        Ok(self.lock()?.system_reset)
    }
}

fn read_flag(r: &mut Reader<'_>) -> Result<bool, VmmError> {
    match r.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(VmmError::VmState("invalid PSCI system flag".into())),
    }
}

impl VmStateCodec for Psci {
    fn device_kind(&self) -> &'static str {
        "arm64-psci"
    }
    fn instance_id(&self) -> String {
        "psci0".into()
    }
    fn state_version(&self) -> u32 {
        if self.strict_vmapple_smccc { 3 } else { 2 }
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        let st = self.lock()?;
        let mut w = Writer::new();
        w.u16(st.power.len() as u16);
        for state in &st.power {
            w.u8(*state as u8);
        }
        for start in &st.starts {
            match start {
                Some(start) => {
                    w.u8(1);
                    w.u64(start.entry);
                    w.u64(start.context_id);
                    start.keys.write_to(&mut w);
                }
                None => {
                    w.u8(0);
                    w.u64(0);
                    w.u64(0);
                }
            }
        }
        w.u8(u8::from(st.system_off));
        w.u8(u8::from(st.system_reset));
        w.u16(st.last_cpu_off.unwrap_or(u16::MAX));
        if let Some(pac) = &st.pac {
            pac.save(&mut w);
        }
        writer
            .write_all(&w.buf)
            .map_err(|e| VmmError::VmState(format!("write PSCI state: {e}")))
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        if !(1..=self.state_version()).contains(&version) {
            return Err(VmmError::VmState(format!(
                "unsupported PSCI state version {version}"
            )));
        }
        let mut bytes = Vec::new();
        reader
            .take(1024 * 1024)
            .read_to_end(&mut bytes)
            .map_err(|e| VmmError::VmState(format!("read PSCI state: {e}")))?;
        let mut r = Reader::new(&bytes);
        let count = usize::from(r.u16()?);
        let expected = self.lock()?.power.len();
        if count != expected {
            return Err(VmmError::VmState("PSCI state vcpu count mismatch".into()));
        }
        let mut power = Vec::with_capacity(count);
        for _ in 0..count {
            power.push(match r.u8()? {
                0 => PowerState::On,
                1 => PowerState::Off,
                2 => PowerState::OnPending,
                _ => return Err(VmmError::VmState("invalid PSCI power state".into())),
            });
        }
        let mut starts = Vec::with_capacity(count);
        for state in &power {
            let valid = match r.u8()? {
                0 => false,
                1 if *state == PowerState::On => true,
                _ => return Err(VmmError::VmState("invalid PSCI start".into())),
            };
            let entry = r.u64()?;
            if valid && entry & 3 != 0 {
                return Err(VmmError::VmState("unaligned PSCI CPU_ON entry".into()));
            }
            let context_id = r.u64()?;
            let keys = if valid && version >= 2 {
                PauthKeys::read_from(&mut r)?
            } else {
                PauthKeys::default()
            };
            starts.push(valid.then_some(SecondaryStart {
                entry,
                context_id,
                keys,
            }));
        }
        let system_off = read_flag(&mut r)?;
        let system_reset = read_flag(&mut r)?;
        let last_cpu_off = match r.u16()? {
            u16::MAX => None,
            id if usize::from(id) < count => Some(id),
            _ => return Err(VmmError::VmState("invalid PSCI last_cpu_off".into())),
        };
        let pac = (version == 3)
            .then(|| PacState::load(&mut r, count))
            .transpose()?;
        if !r.finished() {
            return Err(VmmError::VmState("trailing bytes in PSCI state".into()));
        }
        let mut st = self.lock()?;
        if pac.is_some() {
            st.pac = pac;
        } else if let Some(old) = &mut st.pac {
            old.reset();
        }
        st.power = power;
        st.starts = starts;
        st.system_off = system_off;
        st.system_reset = system_reset;
        st.last_cpu_off = last_cpu_off;
        Ok(())
    }
}
