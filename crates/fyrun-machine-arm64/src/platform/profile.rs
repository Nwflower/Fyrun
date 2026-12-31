//! Only performance knobs cross this boundary. The fingerprint describes the
//! requested profile, so a different host can safely renegotiate its SIMD tier.
use fyrun_types::{
    Arm64ExecConfig, CpuAffinityPolicy, HostSimdCap, TuningProfile, VmStateCodec, VmmError,
};
use std::io::{Read, Write};

#[derive(Clone)]
pub(super) struct RuntimeProfile {
    pub digest: [u8; 32],
    pub cap: HostSimdCap,
}

fn affinity(policy: CpuAffinityPolicy) -> u8 {
    match policy {
        CpuAffinityPolicy::Auto => 0,
        CpuAffinityPolicy::PerformancePreferred => 1,
        CpuAffinityPolicy::EfficiencyPreferred => 2,
        CpuAffinityPolicy::NumaLocal => 3,
    }
}

fn clamp(cap: HostSimdCap) -> HostSimdCap {
    use HostSimdCap::*;
    #[cfg(target_arch = "x86_64")]
    if cap != Sse2 && is_x86_feature_detected!("avx2") {
        if cap != Avx2 && is_x86_feature_detected!("avx512f") {
            return Avx512;
        }
        return Avx2;
    }
    Sse2
}

impl RuntimeProfile {
    pub fn apply(profile: TuningProfile, cfg: &mut Arm64ExecConfig) -> Result<Self, VmmError> {
        profile.validate()?;
        let TuningProfile {
            schema,
            id,
            vcpu_affinity,
            io_affinity,
            host_simd_cap,
            jit_code_cache_mib,
            tlb_entries_per_vcpu,
            audio_period_frames,
            gpu_quirks,
        } = profile;
        if let Some(mib) = jit_code_cache_mib {
            cfg.jit_code_cache_mib = mib;
        }
        if let Some(entries) = tlb_entries_per_vcpu {
            cfg.tlb_entries_per_vcpu = entries;
        }

        // Schema 1 forbids NUL in identifiers and zero in numeric options.
        let mut bytes = schema.to_le_bytes().to_vec();
        bytes.extend(id.bytes());
        bytes.extend([
            0,
            affinity(vcpu_affinity),
            affinity(io_affinity),
            match host_simd_cap {
                HostSimdCap::Auto => 0,
                HostSimdCap::Sse2 => 1,
                HostSimdCap::Avx2 => 2,
                HostSimdCap::Avx512 => 3,
            },
        ]);
        for knob in [
            jit_code_cache_mib,
            tlb_entries_per_vcpu,
            audio_period_frames,
        ] {
            bytes.extend(knob.unwrap_or_default().to_le_bytes());
        }
        for quirk in gpu_quirks {
            bytes.extend(quirk.bytes());
            bytes.push(0);
        }
        Ok(Self {
            digest: fyrun_core::sha256::digest(&bytes),
            cap: clamp(host_simd_cap),
        })
    }
}

impl VmStateCodec for RuntimeProfile {
    fn device_kind(&self) -> &'static str {
        "meta"
    }
    fn instance_id(&self) -> String {
        "runtime_profile".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        writer
            .write_all(&self.digest)
            .map_err(|e| VmmError::VmState(e.to_string()))
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        let mut saved = Vec::new();
        reader
            .take(33)
            .read_to_end(&mut saved)
            .map_err(|e| VmmError::VmState(e.to_string()))?;
        if version != 1 || saved != self.digest {
            return Err(VmmError::VmState("runtime profile SHA-256 mismatch".into()));
        }
        Ok(())
    }
}
