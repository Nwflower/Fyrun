//! Streaming GPU restore. The native loader needs the new BAR2 bytes before
//! decoding its opaque tail. Journal changed chunks before overwriting them.
use super::{
    HostSpan, Live, ReimsGpu,
    doorbell::Bells,
    lock,
    msix::Msix,
    pci::Pci,
    pool::Work,
    vmstate::{CHUNK, load_region, state},
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Seek, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    thread::{self, ThreadId},
};
use vmm_contracts::{
    VmmError,
    guest_mem_ops::{guest_read_bytes, guest_write_bytes},
};

// Same private, single-handle lifetime as the Q35 transaction journal. No
// reopening by name and no multi-hundred-MiB image on the heap.
fn scratch() -> io::Result<File> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
    fs::create_dir_all(&root)?;
    let path = root.join(format!(
        "gpu-undo-{}-{}",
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

pub(super) struct Journal {
    file: File,
    changed: Vec<(u32, bool)>,
    buf: Vec<u8>,
}

impl Journal {
    pub fn replace(&mut self, region: HostSpan, index: u32, bytes: &[u8]) -> Result<(), VmmError> {
        let offset = index as usize * CHUNK;
        if offset + CHUNK > region.len as usize || bytes.len() != CHUNK {
            return Err(state("invalid GPU journal chunk"));
        }
        // SAFETY: Live pins BAR2 throughout. The checked chunk fits the span.
        let ptr = unsafe { region.ptr.as_ptr().add(offset) };
        // SAFETY: The complete pinned chunk is readable via opaque guest operations.
        unsafe { guest_read_bytes(ptr, &mut self.buf) };
        if self.buf != bytes {
            let nonzero = self.buf.iter().any(|&b| b != 0);
            if nonzero {
                self.file.write_all(&self.buf).map_err(state)?;
            }
            self.changed.push((index, nonzero));
            // SAFETY: Same checked, pinned chunk. No guest reference is formed.
            unsafe { guest_write_bytes(ptr, bytes) };
        }
        Ok(())
    }

    fn undo(&mut self, region: HostSpan) -> Result<(), VmmError> {
        self.file.rewind().map_err(state)?;
        for &(index, nonzero) in &self.changed {
            if nonzero {
                self.file.read_exact(&mut self.buf).map_err(state)?;
            } else {
                self.buf.fill(0);
            }
            // SAFETY: Only checked chunk indices from replace, same pinned BAR2.
            unsafe {
                guest_write_bytes(region.ptr.as_ptr().add(index as usize * CHUNK), &self.buf);
            }
        }
        Ok(())
    }
}

pub(super) struct Callbacks {
    owner: ThreadId,
    pub bells: Bells,
    pub pool: Vec<Work>,
    pub interrupt: bool,
}

impl Callbacks {
    pub fn local(&self) -> bool {
        self.owner == thread::current().id()
    }
}

impl ReimsGpu {
    fn decode_backend(&self, live: &Live, r: &mut dyn Read) -> Result<Callbacks, VmmError> {
        *lock(&self.host.restore)? = Some(Callbacks {
            owner: thread::current().id(),
            bells: Bells::default(),
            pool: Vec::new(),
            interrupt: false,
        });
        let result = live.backend.snapshot_load(r);
        let staged = lock(&self.host.restore)?.take();
        result?;
        if r.read(&mut [0]).map_err(state)? != 0 {
            return Err(state("trailing GPU snapshot bytes"));
        }
        staged.ok_or_else(|| state("missing GPU load context"))
    }

    pub(super) fn restore_state(
        &self,
        live: &mut Live,
        pci: Pci,
        msix: Msix,
        version: u32,
        r: &mut dyn Read,
    ) -> Result<(), VmmError> {
        self.host.healthy()?;
        lock(&self.host.queue)?.check_idle()?;
        let old = *lock(&live.pci)?;
        let mut journal = Journal {
            file: scratch().map_err(state)?,
            changed: Vec::new(),
            buf: vec![0; CHUNK],
        };
        let mut backend = scratch().map_err(state)?;
        let mut backend_touched = false;
        let mut bars_touched = false;
        let apply = (|| {
            let mut writer = BufWriter::new(&mut backend);
            live.backend.snapshot_save(&mut writer)?;
            writer.flush().map_err(state)?;
            drop(writer);
            load_region(live.region, r, &mut journal)?;
            let fences = self
                .timeline
                .as_ref()
                .map(|page| super::Timeline::stage(version, r).map(|values| (page, values)))
                .transpose()?;
            backend_touched = true;
            let stage = self.decode_backend(live, r)?;
            super::pool::validate_restore(live, &stage.pool)?;
            lock(&self.host.queue)?.check_idle()?;
            bars_touched = true;
            lock(&self.host.bars)?.reconcile(&self.host, live, &pci)?;
            Ok((stage, fences))
        })();
        let (stage, fences) = match apply {
            Ok(stage) => stage,
            Err(e) => {
                let rollback = (|| {
                    journal.undo(live.region)?;
                    if backend_touched {
                        backend.rewind().map_err(state)?;
                        self.decode_backend(live, &mut BufReader::new(backend))?;
                    }
                    if bars_touched {
                        lock(&self.host.bars)?.reconcile(&self.host, live, &old)?;
                    }
                    Ok::<_, VmmError>(())
                })();
                if let Err(undo) = rollback {
                    live.restore_failed = true;
                    let fault = state(format!("{e}, GPU rollback failed: {undo}"));
                    self.host.fail(fault.clone());
                    return Err(fault);
                }
                return Err(e);
            }
        };

        // Only a fully consumed, accepted image may publish callbacks. A host
        // failure after publication cannot safely be retried against old GPAs.
        let publish = (|| {
            if !stage.pool.is_empty() {
                let queue = lock(&self.host.queue)?;
                for work in stage.pool {
                    queue.submit(work)?;
                }
            }
            self.host.flush()?;
            *lock(&live.pci)? = pci;
            *lock(&self.host.msix)? = msix;
            lock(&self.host.bars)?.bells.replace_routes(stage.bells);
            live.restore_irq = stage.interrupt;
            self.host.watch.invalidate();
            if let Some((page, values)) = fences {
                page.publish(&values);
            }
            Ok(())
        })();
        publish.inspect_err(|e: &VmmError| {
            live.restore_failed = true;
            self.host.fail(e.clone());
        })
    }
}
