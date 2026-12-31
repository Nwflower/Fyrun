//! Supervised RDBP attachment. Only private-copy, stateless workers can be snapshotted.
use fyrun_host::IpcAddress;
use fyrun_host::rdbp::{ChannelState, Packet, Worker};
use fyrun_types::{
    PluginStateSectionMeta, RDBP_ABI_MINOR, RdbpDescriptor, RdbpHandshake, VmStateCodec, VmmError,
    rdbp_features as feature,
};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

type Result<T> = std::result::Result<T, VmmError>;

struct Channel {
    worker: Worker,
    pending: usize,
    paused: bool,
}

pub struct Plugin {
    meta: PluginStateSectionMeta,
    handshake: RdbpHandshake,
    channel: Arc<Mutex<Channel>>,
    stop: Option<mpsc::Sender<()>>,
    supervisor: Option<JoinHandle<()>>,
}

fn failure(err: impl std::fmt::Display) -> VmmError {
    VmmError::Device(format!("RDBP: {err}"))
}

pub fn validate(hello: &RdbpHandshake) -> Result<()> {
    hello.validate()?;
    let supported = feature::PRIVATE_SHM_COPY | feature::BATCH_DOORBELL | feature::STATELESS_RESET;
    if hello.abi_minor != RDBP_ABI_MINOR
        || hello.features & !supported != 0
        || hello.worker_pid != 0
        || !hello
            .plugin_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        || hello.plugin_version.is_empty()
        || hello.plugin_version.len() > 96
        || hello.plugin_version.chars().any(char::is_control)
    {
        return Err(VmmError::InvalidConfig(
            "invalid RDBP identity, ABI or capabilities".into(),
        ));
    }
    Ok(())
}

impl Plugin {
    pub fn launch(
        path: &Path,
        sha256: &str,
        args: &[String],
        address: &IpcAddress,
        hello: RdbpHandshake,
    ) -> Result<Self> {
        validate(&hello)?;
        let epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(failure)?
            .as_nanos() as u64;
        let worker = Worker::launch(
            path,
            sha256,
            args,
            address,
            hello.clone(),
            epoch,
            Duration::from_secs(5),
        )
        .map_err(failure)?;
        let meta = PluginStateSectionMeta {
            plugin_id: hello.plugin_id.clone(),
            abi_major: hello.abi_major,
            state_version: 1,
            artifact_sha256: sha256.into(),
            stateless: hello.features & feature::STATELESS_RESET != 0,
        };
        let channel = Arc::new(Mutex::new(Channel {
            worker,
            pending: 0,
            paused: false,
        }));
        let (stop, rx) = mpsc::channel();
        let shared = channel.clone();
        let supervisor = thread::Builder::new()
            .name("arm64-rdbp".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    rx.recv_timeout(Duration::from_millis(10))
                {
                    let mut ch = shared.lock().unwrap_or_else(|p| p.into_inner());
                    match ch.worker.poll_health() {
                        Ok(ChannelState::Ready) => continue,
                        Ok(ChannelState::Degraded) => {
                            eprintln!("RDBP worker {} disconnected", ch.worker.pid())
                        }
                        Err(e) => eprintln!("RDBP worker {} health check: {e}", ch.worker.pid()),
                    }
                    ch.pending = 0;
                    break;
                }
            })
            .map_err(failure)?;
        Ok(Self {
            meta,
            handshake: hello,
            channel,
            stop: Some(stop),
            supervisor: Some(supervisor),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Channel>> {
        self.channel.lock().map_err(|_| failure("channel poisoned"))
    }

    pub fn pid(&self) -> Result<u32> {
        Ok(self.lock()?.worker.pid())
    }

    pub fn state(&self) -> Result<ChannelState> {
        Ok(self.lock()?.worker.state())
    }

    pub fn take_failed(&self) -> Result<Vec<u64>> {
        Ok(self.lock()?.worker.take_failed())
    }

    pub fn submit(&self, desc: RdbpDescriptor, data: &[u8]) -> Result<RdbpDescriptor> {
        let mut ch = self.lock()?;
        if ch.paused {
            return Err(failure("channel quiesced"));
        }
        let assigned = ch.worker.submit(desc, data).map_err(failure)?;
        ch.pending += 1;
        Ok(assigned)
    }

    pub fn try_complete(&self) -> Result<Option<Packet>> {
        let mut ch = self.lock()?;
        let packet = ch.worker.try_complete().map_err(failure)?;
        if packet.is_some() {
            ch.pending = ch
                .pending
                .checked_sub(1)
                .ok_or_else(|| failure("completion without a pending request"))?;
        }
        Ok(packet)
    }

    // Canonical v1 identity. Identifier, version and digest are validated before launch.
    fn identity(&self) -> Vec<u8> {
        let m = &self.meta;
        let h = &self.handshake;
        let mut bytes = m.plugin_id.as_bytes().to_vec();
        bytes.push(0);
        bytes.extend(m.abi_major.to_le_bytes());
        bytes.extend(m.state_version.to_le_bytes());
        bytes.extend(m.artifact_sha256.bytes());
        bytes.push(u8::from(m.stateless));
        bytes.extend(h.abi_minor.to_le_bytes());
        bytes.extend((h.kind as u16).to_le_bytes());
        bytes.extend(h.features.to_le_bytes());
        bytes.extend(h.queue_count.to_le_bytes());
        bytes.extend(h.ring_depth.to_le_bytes());
        bytes.extend(h.arena_bytes.to_le_bytes());
        bytes.extend(h.plugin_version.bytes());
        bytes
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        // Disconnect also wakes the supervisor. A degraded channel already exited.
        drop(self.stop.take());
        if let Some(thread) = self.supervisor.take()
            && thread.join().is_err()
        {
            eprintln!("RDBP supervisor panicked");
        }
        // Worker owns ContainedProcess, whose Drop terminates and reaps its tree.
    }
}

impl VmStateCodec for Plugin {
    fn device_kind(&self) -> &'static str {
        "plugin"
    }
    fn instance_id(&self) -> String {
        format!("plugin:{}", self.meta.plugin_id)
    }
    fn state_version(&self) -> u32 {
        self.meta.state_version
    }

    fn quiesce(&self) -> Result<()> {
        let mut ch = self.lock()?;
        if !self.meta.stateless || ch.pending != 0 {
            return Err(VmmError::VmState(
                "RDBP snapshot needs a stateless, drained worker".into(),
            ));
        }
        ch.paused = true;
        Ok(())
    }
    fn resume(&self) -> Result<()> {
        self.lock()?.paused = false;
        Ok(())
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<()> {
        writer
            .write_all(&self.identity())
            .map_err(|e| VmmError::VmState(e.to_string()))
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<()> {
        let expected = self.identity();
        let mut data = Vec::new();
        reader
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|e| VmmError::VmState(e.to_string()))?;
        if version != self.state_version() || data != expected {
            return Err(VmmError::VmState("RDBP plugin identity mismatch".into()));
        }
        Ok(())
    }
}
