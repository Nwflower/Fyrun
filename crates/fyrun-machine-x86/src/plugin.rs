//! A stateless RDBP device bridge. Only the management thread calls poll_health.
use crate::{
    Machine, Result, device, invalid, lock,
    pci::vsock::{self, VsockPort},
    vmstate::state,
};
use fyrun_host::{
    IpcAddress,
    rdbp::{ChannelState, Packet, Worker},
};
use fyrun_types::{
    PluginStateSectionMeta, RDBP_ABI_MINOR, RdbpDescriptor as Descriptor, RdbpDeviceKind,
    RdbpHandshake, VmStateCodec, VsockAddr, rdbp_features as features,
};
use std::{
    collections::BTreeMap,
    io::{ErrorKind, Read, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

#[derive(Clone, Debug)]
pub struct PluginSpec {
    pub executable: PathBuf,
    pub artifact_sha256: String,
    pub args: Vec<String>,
    pub address: IpcAddress,
    pub hello: RdbpHandshake,
}
impl PluginSpec {
    pub fn validate_vsock(&self) -> Result<()> {
        self.validate()?;
        validate_route(&self.hello)
    }
    pub fn validate(&self) -> Result<()> {
        let h = &self.hello;
        h.validate()?;
        if h.abi_minor != RDBP_ABI_MINOR
            || h.worker_pid != 0
            || h.plugin_version.is_empty()
            || h.plugin_version.len() > 96
            || !h
                .plugin_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || h.features & features::STATELESS_RESET == 0
            || h.features
                & !(features::PRIVATE_SHM_COPY
                    | features::STATELESS_RESET
                    | features::BATCH_DOORBELL)
                != 0
        {
            return Err(invalid(
                "expected stateless RDBP v1.0 handshake with worker_pid 0",
            ));
        }
        if self.artifact_sha256.len() != 64
            || !self
                .artifact_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(invalid("expected 64 lowercase SHA-256 hex digits"));
        }
        if !self.executable.is_absolute()
            || !self.executable.is_file()
            || self.args.iter().any(|a| a.contains('\0'))
        {
            return Err(invalid(
                "expected absolute worker executable and valid arguments",
            ));
        }
        Ok(())
    }
}

fn validate_route(h: &RdbpHandshake) -> Result<()> {
    if h.kind != RdbpDeviceKind::Vsock
        || h.arena_bytes as usize / usize::from(h.ring_depth) < vsock::MAX_FRAME
    {
        return Err(invalid(
            "expected vsock plugin with >=65580 bytes per ring slot",
        ));
    }
    Ok(())
}

struct Route {
    port: Arc<VsockPort>,
    pending: BTreeMap<u64, (u64, VsockAddr, VsockAddr)>,
}
struct Channel {
    worker: Worker,
    route: Option<Route>,
    outstanding: usize,
    paused: bool,
}
impl Channel {
    fn ensure_drained(&self) -> Result<()> {
        if self.outstanding != 0 || self.route.as_ref().is_some_and(|r| !r.pending.is_empty()) {
            return Err(state("plugin requests outstanding"));
        }
        // Match service's channel -> queues lock order. A retired guest TX and a
        // completed worker reply can each be queued without a live request ID.
        if let Some(route) = &self.route
            && !lock(&route.port.queues)?.is_empty()
        {
            return Err(state("plugin vsock packets queued"));
        }
        Ok(())
    }

    fn service(&mut self) -> Result<()> {
        if self.paused || self.worker.state() == ChannelState::Degraded {
            return Ok(());
        }
        if self.worker.poll_health().map_err(device)? == ChannelState::Degraded {
            return Err(device("RDBP worker exited"));
        }
        let Some(route) = &mut self.route else {
            return Ok(());
        };
        for _ in 0..32 {
            if lock(&route.port.queues)?.full() {
                break;
            }
            let Some((d, data)) = self.worker.try_complete().map_err(device)? else {
                break;
            };
            let (epoch, src, dst) = route
                .pending
                .remove(&d.request_id)
                .ok_or_else(|| device("unmatched vsock completion"))?;
            let mut q = lock(&route.port.queues)?;
            if epoch != q.epoch {
                continue;
            }
            if d.status != 0 {
                q.refuse(src, dst);
            } else if !data.is_empty() {
                let reply = vsock::decode(&data, route.port.cid);
                match reply {
                    Ok(p) if p.src == dst && p.dst == src => q.reply(p),
                    _ => {
                        q.refuse(src, dst);
                        return Err(device("invalid RDBP vsock response"));
                    }
                }
            }
        }
        for _ in 0..32 {
            let mut q = lock(&route.port.queues)?;
            let Some(p) = q.tx.front() else { break };
            let d = Descriptor {
                opcode: p.op as u16,
                ..Default::default()
            };
            match self.worker.submit(d, &vsock::encode(p)) {
                Ok(d) => {
                    route.pending.insert(d.request_id, (q.epoch, p.src, p.dst));
                    q.tx.pop_front();
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => return Err(device(e)),
            }
        }
        Ok(())
    }

    fn shutdown(&mut self) -> Result<()> {
        let stopped = self.worker.shutdown().map_err(device);
        if let Some(route) = &mut self.route {
            let mut q = lock(&route.port.queues)?;
            q.disconnect();
            for (_, (epoch, src, dst)) in std::mem::take(&mut route.pending) {
                if epoch == q.epoch {
                    q.refuse(src, dst);
                }
            }
        }
        self.outstanding = 0;
        stopped
    }
}

/// Generic submit/complete is exclusive with binding the worker to VirtIO-vsock.
pub struct PluginBridge {
    meta: PluginStateSectionMeta,
    hello: RdbpHandshake,
    channel: Mutex<Channel>,
}
impl PluginBridge {
    pub fn metadata(&self) -> &PluginStateSectionMeta {
        &self.meta
    }
    pub fn pid(&self) -> Result<u32> {
        Ok(lock(&self.channel)?.worker.pid())
    }
    pub fn submit(&self, d: Descriptor, bytes: &[u8]) -> Result<Descriptor> {
        let mut c = lock(&self.channel)?;
        if c.route.is_some() || c.paused {
            return Err(device("plugin channel reserved"));
        }
        let d = c.worker.submit(d, bytes).map_err(device)?;
        c.outstanding += 1;
        Ok(d)
    }
    pub fn try_complete(&self) -> Result<Option<Packet>> {
        let mut c = lock(&self.channel)?;
        if c.route.is_some() || c.paused {
            return Err(device("plugin channel reserved"));
        }
        let packet = c.worker.try_complete().map_err(device)?;
        if packet.is_some() {
            c.outstanding -= 1;
        }
        Ok(packet)
    }
    /// In-flight IDs that must complete as device hardware errors after a crash.
    pub fn take_failed(&self) -> Result<Vec<u64>> {
        Ok(lock(&self.channel)?.worker.take_failed())
    }
    pub fn poll(&self) -> Result<ChannelState> {
        let mut c = lock(&self.channel)?;
        if let Err(e) = c.service() {
            eprintln!("plugin {} degraded: {e}", self.meta.plugin_id);
            c.shutdown()?;
        }
        Ok(c.worker.state())
    }
    pub(crate) fn close(&self) -> Result<()> {
        lock(&self.channel)?.shutdown()
    }
    pub(crate) fn codec(self: &Arc<Self>, staging: bool) -> Result<Arc<dyn VmStateCodec>> {
        Ok(Arc::new(PluginState {
            routed: lock(&self.channel)?.route.is_some(),
            meta: self.meta.clone(),
            kind: self.hello.kind,
            live: (!staging).then(|| self.clone()),
        }))
    }
}

impl Machine {
    pub fn attach_plugin(&mut self, spec: PluginSpec) -> Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.idle()?;
        if self.plugin().is_some() {
            return Err(invalid("plugin already attached"));
        }
        spec.validate()?;
        let worker = Worker::launch(
            &spec.executable,
            &spec.artifact_sha256,
            &spec.args,
            &spec.address,
            spec.hello.clone(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            Duration::from_secs(5),
        )
        .map_err(device)?;
        self.endpoints.plugin = Some(Arc::new(PluginBridge {
            meta: PluginStateSectionMeta {
                plugin_id: spec.hello.plugin_id.clone(),
                abi_major: spec.hello.abi_major,
                state_version: 1,
                artifact_sha256: spec.artifact_sha256,
                stateless: true,
            },
            hello: spec.hello,
            channel: Mutex::new(Channel {
                worker,
                route: None,
                outstanding: 0,
                paused: false,
            }),
        }));
        Ok(())
    }
    pub fn plugin(&self) -> Option<&PluginBridge> {
        self.endpoints.plugin.as_deref()
    }
    pub fn attach_plugin_vsock(&mut self, cid: u64) -> Result<()> {
        self.idle()?;
        let bridge = self
            .endpoints
            .plugin
            .clone()
            .ok_or_else(|| invalid("plugin missing"))?;
        validate_route(&bridge.hello)?;
        let mut c = lock(&bridge.channel)?;
        if c.outstanding != 0 || c.route.is_some() || c.worker.state() != ChannelState::Ready {
            return Err(invalid("plugin unavailable for vsock"));
        }
        let port = VsockPort::new(cid, None)?;
        lock(&port.queues)?.online = true;
        self.attach_virtio_vsock(port.clone())?;
        c.route = Some(Route {
            port,
            pending: BTreeMap::new(),
        });
        Ok(())
    }
}

struct PluginState {
    routed: bool,
    meta: PluginStateSectionMeta,
    kind: RdbpDeviceKind,
    live: Option<Arc<PluginBridge>>,
}
impl PluginState {
    fn wire(&self) -> Vec<u8> {
        let m = &self.meta;
        let mut b = Vec::from(m.abi_major.to_le_bytes());
        b.extend(m.state_version.to_le_bytes());
        b.push(u8::from(m.stateless));
        b.extend((self.kind as u16).to_le_bytes());
        b.push(u8::from(self.routed));
        b.extend(m.artifact_sha256.as_bytes());
        b.extend(m.plugin_id.as_bytes());
        b
    }
}
impl VmStateCodec for PluginState {
    fn device_kind(&self) -> &'static str {
        "plugin"
    }
    fn instance_id(&self) -> String {
        self.meta.plugin_id.clone()
    }
    fn state_version(&self) -> u32 {
        self.meta.state_version
    }
    fn quiesce(&self) -> Result<()> {
        if let Some(live) = &self.live {
            let mut c = lock(&live.channel)?;
            c.ensure_drained()?;
            c.paused = true;
        }
        Ok(())
    }
    fn resume(&self) -> Result<()> {
        if let Some(live) = &self.live {
            lock(&live.channel)?.paused = false;
        }
        Ok(())
    }
    fn save_to(&self, w: &mut dyn Write) -> Result<()> {
        // The PCI frontend quiesces after the plugin. Recheck once both are
        // paused in case a retained bus handle rang a doorbell in between.
        if let Some(live) = &self.live {
            lock(&live.channel)?.ensure_drained()?;
        }
        w.write_all(&self.wire()).map_err(state)
    }
    fn load_from(&self, version: u32, r: &mut dyn Read) -> Result<()> {
        let expected = self.wire();
        let mut buf = vec![0; expected.len()];
        r.read_exact(&mut buf).map_err(state)?;
        if version != self.state_version() || buf != expected {
            return Err(state("incompatible plugin identity"));
        }
        Ok(())
    }
}
