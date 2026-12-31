//! Validate detached sections first. Commit only immutable, privately staged bytes.
use crate::{Result, lock, vmstate::state};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Seek, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use vmm_contracts::{VmStateCodec, VmStateSection, VmmError};
use vmm_core::vmstate::VmStateManager;

type Codec = Arc<dyn VmStateCodec>;

// Keep RAM and sparse GPU payloads off the Rust heap. Exclusive creation and
// immediate unlink/delete-on-close prevent replacement between validation and
// replay. No pathname is reopened, even to roll back.
fn scratch() -> io::Result<File> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
    fs::create_dir_all(&root)?;
    let path = root.join(format!(
        "q35-restore-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        options
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path)?;
    #[cfg(not(windows))]
    fs::remove_file(path)?;
    Ok(file)
}

fn guarded<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|_| state("snapshot callback panicked"))?
}

// Small PCI and platform records need no file per section. Bound both
// staging and undo to 8 KiB each per codec, spilling larger records once.
enum Image {
    Small(Vec<u8>),
    Disk(File),
}
impl Write for Image {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::Small(bytes) if data.len() <= 8192 - bytes.len() => bytes.write(data),
            Self::Small(bytes) => {
                let mut file = scratch()?;
                file.write_all(bytes)?;
                *self = Self::Disk(file);
                self.write(data)
            }
            Self::Disk(file) => file.write(data),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Small(_) => Ok(()),
            Self::Disk(file) => file.flush(),
        }
    }
}
fn replay(codec: &Codec, image: &mut Image) -> Result<()> {
    let load = |r: &mut dyn Read| guarded(|| codec.load_from(codec.state_version(), r));
    let complete = match image {
        Image::Small(bytes) => {
            let mut reader = bytes.as_slice();
            load(&mut reader)?;
            reader.is_empty()
        }
        Image::Disk(file) => {
            file.rewind().map_err(state)?;
            let len = file.metadata().map_err(state)?.len();
            // Count bytes consumed by the decoder, excluding read-ahead.
            let mut reader = BufReader::new(file);
            load(&mut reader)?;
            reader.stream_position().map_err(state)? == len
        }
    };
    if !complete {
        return Err(state(format!("trailing {} payload", codec.device_kind())));
    }
    Ok(())
}

enum Probe {
    Detached(Codec),
    Gpu(u32, Arc<crate::BarPreflight>),
}
struct Stage {
    live: Codec,
    probe: Probe,
    rollback: Option<Codec>,
    image: Mutex<Option<Image>>,
}
impl Stage {
    fn replay_to(&self, target: &Codec) -> Result<()> {
        let mut image = lock(&self.image)?;
        replay(
            target,
            image
                .as_mut()
                .ok_or_else(|| state("missing staged section"))?,
        )
    }
}
impl VmStateCodec for Stage {
    fn device_kind(&self) -> &'static str {
        self.live.device_kind()
    }
    fn instance_id(&self) -> String {
        self.live.instance_id()
    }
    fn state_version(&self) -> u32 {
        self.live.state_version()
    }
    fn quiesce(&self) -> Result<()> {
        if let Probe::Detached(probe) = &self.probe {
            probe.quiesce()?;
        }
        Ok(())
    }
    fn resume(&self) -> Result<()> {
        // Detached decoders are discarded without publishing IRQ callbacks.
        Ok(())
    }
    fn save_to(&self, _: &mut dyn Write) -> Result<()> {
        Err(state("restore staging is read-only"))
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<()> {
        if version != self.state_version() {
            let reason = if self.device_kind() == "q35" && version == 1 {
                " (v1 lacks complete CPU/MSR state)"
            } else {
                ""
            };
            return Err(state(format!(
                "unsupported {} section v{version}{reason}",
                self.device_kind()
            )));
        }
        let image = match &self.probe {
            Probe::Detached(probe) => {
                let mut image = Image::Small(Vec::new());
                io::copy(reader, &mut image).map_err(state)?;
                replay(probe, &mut image)?;
                image
            }
            Probe::Gpu(topology, bars) => {
                let mut image = scratch().map_err(state)?;
                io::copy(reader, &mut image).map_err(state)?;
                image.rewind().map_err(state)?;
                crate::gpu::state::validate(&mut image, *topology, bars)?;
                Image::Disk(image)
            }
        };
        *lock(&self.image)? = Some(image);
        Ok(())
    }
}
pub(crate) struct Transaction {
    pub bars: Arc<crate::BarPreflight>,
    manager: VmStateManager,
    entries: Vec<Arc<Stage>>,
}
impl Transaction {
    pub fn new(manager: VmStateManager, topology: &crate::Topology) -> Self {
        Self {
            bars: Arc::new(crate::BarPreflight::new(topology)),
            manager,
            entries: vec![],
        }
    }
    pub fn add(&mut self, live: Codec, probe: Codec) -> Result<()> {
        self.add_with_rollback(live, probe, None)
    }
    pub fn add_with_rollback(
        &mut self,
        live: Codec,
        probe: Codec,
        rollback: Option<Codec>,
    ) -> Result<()> {
        let compatible = |c: &Codec| {
            !Arc::ptr_eq(&live, c)
                && live.device_kind() == c.device_kind()
                && live.instance_id() == c.instance_id()
                && live.state_version() == c.state_version()
        };
        if !compatible(&probe) {
            return Err(state("incompatible staging codec"));
        }
        if let Some(check) = &rollback
            && (!compatible(check) || Arc::ptr_eq(check, &probe))
        {
            return Err(state("incompatible rollback decoder"));
        }
        self.push(live, Probe::Detached(probe), rollback)
    }
    pub fn gpu(&mut self, live: Codec, topology: u32) -> Result<()> {
        self.push(live, Probe::Gpu(topology, self.bars.clone()), None)
    }
    fn push(&mut self, live: Codec, probe: Probe, rollback: Option<Codec>) -> Result<()> {
        let stage = Arc::new(Stage {
            live,
            probe,
            rollback,
            image: Mutex::default(),
        });
        self.manager.register(stage.clone())?;
        self.entries.push(stage);
        Ok(())
    }
    pub fn prepare<R: Read + Seek>(&self, r: &mut R) -> Result<Vec<VmStateSection>> {
        guarded(|| self.manager.restore(r))
    }

    pub fn commit(
        self,
        pci: &crate::pci::Pci,
        poisoned: &mut bool,
        wireless: Option<&crate::wireless::Work>,
    ) -> Result<()> {
        for entry in &self.entries {
            guarded(|| entry.live.check_save_ready())?;
        }
        // From here an unexpected unwind must leave the machine fenced.
        *poisoned = true;
        let mut paused = Vec::new();
        for entry in &self.entries {
            if let Err(e) = guarded(|| entry.live.quiesce()) {
                return abort(e, &mut paused, poisoned);
            }
            paused.push(entry.live.clone());
        }
        let mut undo = Vec::new();
        for codec in &paused {
            let saved = guarded(|| {
                let mut image = Image::Small(Vec::new());
                let mut w = BufWriter::new(&mut image);
                codec.save_to(&mut w)?;
                w.flush().map_err(state)?;
                drop(w);
                Ok(image)
            });
            match saved {
                Ok(file) => undo.push(file),
                Err(e) => return abort(e, &mut paused, poisoned),
            }
        }
        for (entry, current) in self.entries.iter().zip(&mut undo) {
            if let Some(check) = &entry.rollback
                && let Err(e) = guarded(|| {
                    check.quiesce()?;
                    replay(check, current)?;
                    entry.replay_to(check)?;
                    replay(check, current)
                })
            {
                return abort(e, &mut paused, poisoned);
            }
        }
        // The consumer can see a radio announcement immediately. Keep both
        // radios' candidate transmissions private until every codec resumes.
        let mut rf = match wireless.map(|w| w.stage()).transpose() {
            Ok(rf) => rf,
            Err(e) => return abort(e, &mut paused, poisoned),
        };
        let result = (|| {
            guarded(|| pci.unmap_bars())?;
            for entry in &self.entries {
                entry.replay_to(&entry.live)?;
            }
            guarded(|| pci.sync_bars())?;
            // Resume in reverse order. On failure the failed codec must still
            // be quiesced. Re-quiesce any already resumed peers before undo.
            while let Some(codec) = paused.last() {
                guarded(|| codec.resume())?;
                paused.pop();
            }
            if let Some(staged) = rf.take() {
                staged.publish()?;
            }
            Ok(())
        })();
        let Err(error): Result<()> = result else {
            *poisoned = false;
            return Ok(());
        };
        let mut failures = vec![];
        for entry in &self.entries[paused.len()..] {
            if let Err(e) = guarded(|| entry.live.quiesce()) {
                failures.push(e);
            }
        }
        if let Err(e) = guarded(|| pci.unmap_bars()) {
            failures.push(e);
        }
        // Restore even the failing callback and any RAM or IRQ effects from
        // device callbacks. Q35 is deliberately last in both passes.
        for (entry, file) in self.entries.iter().zip(&mut undo) {
            if let Err(e) = replay(&entry.live, file) {
                failures.push(e);
            }
        }
        if let Err(e) = guarded(|| pci.sync_bars()) {
            failures.push(e);
        }
        if !failures.is_empty() {
            return Err(state(format!(
                "{error}, rollback failed (machine fenced): {failures:?}"
            )));
        }
        let mut all = self.entries.iter().map(|s| s.live.clone()).collect();
        abort(error, &mut all, poisoned)
    }
}
fn abort(error: VmmError, paused: &mut Vec<Codec>, poisoned: &mut bool) -> Result<()> {
    let mut failures = vec![];
    while let Some(codec) = paused.pop() {
        if let Err(e) = guarded(|| codec.resume()) {
            failures.push(e);
        }
    }
    if failures.is_empty() {
        *poisoned = false;
        Err(error)
    } else {
        Err(state(format!(
            "{error}, rollback resume failed (machine fenced): {failures:?}"
        )))
    }
}
