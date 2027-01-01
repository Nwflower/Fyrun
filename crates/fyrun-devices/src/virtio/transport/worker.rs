use super::*;

impl VirtioPci {
    /// Doorbell-only devices need a wake only if a bounded pass leaves work.
    pub fn synchronous(&self) -> bool {
        matches!(self.backend, Backend::Block(..) | Backend::Rng(_))
    }
    pub fn set_continuation(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Result<()> {
        self.lock()?.continuation = Some(wake);
        Ok(())
    }
    /// Retry nonblocking I/O or process a host link change. Also called by the
    /// machine's event loop after a bounded queue service pass.
    pub fn poll(&self) -> Result<()> {
        self.schedule(None)
    }
    pub fn notify(&self, index: u16) -> Result<()> {
        self.schedule(Some(index))
    }
    fn schedule(&self, index: Option<u16>) -> Result<()> {
        let mut s = self.lock()?;
        if s.paused || s.resetting || !s.regs.running() {
            return Ok(());
        }
        let count = if matches!(self.backend, Backend::Block(..)) && s.regs.features & blk::MQ == 0
        {
            1
        } else {
            s.regs.queues.len()
        };
        let bits = match index {
            Some(i) if (i as usize) < count => 1 << i,
            None => u32::MAX >> (32 - count),
            _ => return Err(fault("unknown virtqueue")),
        };
        s.pending |= bits;
        if let Backend::Fs(info) = &self.backend {
            return self.service_fs(info, s);
        }
        if let Some(worker) = &self.gpu_worker {
            s.busy = true;
            return worker.wake();
        }
        if s.busy {
            return Ok(());
        }
        s.busy = true;
        let epoch = s.epoch;
        // A partial capture can span MiB. Move it into the sole worker.
        let mut media = Media {
            net: s.media.net.clone(),
            vsock_reset: s.media.vsock_reset,
            pcm: std::mem::take(&mut s.media.pcm),
            ..Media::default()
        };
        let features = s.regs.features;
        drop(s);
        let dma = Dma {
            dev: self,
            epoch,
            features,
        };
        let mut result = Ok(());
        let mut next = 0;
        let mut budget = usize::from(MAX_QUEUE) * count;
        loop {
            let mut s = self.lock()?;
            if s.resetting {
                drop(s);
                return self.finish_reset(media);
            }
            if let Err(e) = result {
                s.media.net = media.net;
                s.media.pcm = media.pcm;
                s.busy = false;
                s.pending = 0;
                s.regs.status |= NEEDS_RESET;
                s.regs.changed();
                drop(s);
                self.deliver()?;
                return Err(e);
            }
            if s.pending == 0 || budget == 0 || !s.regs.running() {
                s.media.net = media.net;
                s.media.pcm = media.pcm;
                s.busy = false;
                let wake = if s.pending != 0 && s.regs.running() {
                    s.continuation.clone()
                } else {
                    None
                };
                drop(s);
                if let Some(wake) = wake {
                    wake();
                }
                return self.deliver();
            }
            // Rotate across MQ rings so a continuously replenished low
            // queue cannot starve another vCPU.
            let i = (s.pending.rotate_right(next).trailing_zeros() + next) % 32;
            if matches!(self.backend, Backend::Block(..)) {
                next = (i + 1) % 32;
            }
            let i = i as usize;
            s.pending &= !(1 << i);
            let mut q = s.regs.queues[i];
            drop(s);
            budget -= 1;
            result = self.step(&dma, &mut media, i, &mut q);
        }
    }
    pub(in crate::virtio) fn step(
        &self,
        d: &Dma,
        media: &mut Media,
        i: usize,
        q: &mut Queue,
    ) -> Result<()> {
        let mut batch = Vec::new();
        if let Backend::Net(b, ..) = &self.backend
            && i == 0
        {
            media.net.link = b.link_up()?
        }
        if q.enabled {
            d.check()?;
            if let Some(chain) = q.peek(d, 0)? {
                d.check()?;
                batch = match &self.backend {
                    Backend::Fs(f) => self.fs_request(f, i, chain)?,
                    Backend::Console(b, _) => self.console_batch(b.as_ref(), d, i, chain)?,
                    Backend::Gpu(_) => return Err(fault("GPU requires its worker")),
                    Backend::Rng(b) => b.process(chain)?,
                    Backend::Vsock(b, cid) => {
                        vsock::process(b.as_ref(), *cid, i, chain, &mut media.vsock_reset)?
                    }
                    Backend::Input(k) => self.input_batch(*k, d, i, q, chain)?,
                    Backend::Net(b, ..) => media.net.process(b.as_ref(), d, i, q, chain)?,
                    Backend::Block(b, caps, id, _) => {
                        blk::process(b.as_ref(), *caps, id, d.features, chain)?
                    }
                    Backend::Sound(b, dir) => media.pcm.process(b.as_ref(), *dir, i, chain, d)?,
                };
            }
        }
        let progress = !batch.is_empty();
        let received = batch.first().map_or(0, |(_, bytes)| bytes.len());
        let signal = progress && q.publish(d, batch)?;
        let mut s = self.lock()?;
        if s.epoch != d.epoch {
            return Ok(());
        }
        if media.net.link != s.media.net.link || media.net.mac != s.media.net.mac {
            s.regs.changed()
        }
        s.media.net.clone_from(&media.net);
        s.media.vsock_reset = media.vsock_reset;
        if progress {
            if matches!(self.backend, Backend::Console(..)) {
                s.media.console.consume(i, received);
                if i == 3 {
                    s.pending |= (u32::MAX >> (32 - s.regs.queues.len())) & !(1 << 3);
                } else if i == 2 {
                    s.pending |= 1 << 3;
                }
            }
            let live = &mut s.regs.queues[i];
            live.cursor = q.cursor;
            live.published = q.published;
            let vector = live.vector;
            if signal {
                s.regs.irq.raise(vector, false)
            }
            s.pending |= 1 << i;
            if matches!(self.backend, Backend::Sound(..)) && i == 0 {
                // START can make buffers submitted before the control command runnable.
                s.pending |= 0b1100;
            }
        }
        drop(s);
        self.deliver()
    }
    /// A reset reentered from DMA or a backend invalidates the epoch immediately.
    /// Acknowledge (status=0) only after the final in-flight call has returned.
    pub fn reset(&self) -> Result<()> {
        let mut s = self.lock()?;
        if s.paused {
            return Err(fault("device quiesced"));
        }
        if s.resetting {
            return Ok(());
        }
        s.epoch = s.epoch.wrapping_add(1);
        s.resetting = true;
        s.pending = 0;
        s.forgets.clear();
        if let Some(worker) = &self.gpu_worker {
            // Even the first reset during enumeration is asynchronous. Never
            // acknowledge it while queue programming would still be rejected.
            if s.regs.status == 0 {
                s.regs.status = NEEDS_RESET;
            }
            s.busy = true;
            return worker.wake();
        }
        if s.busy {
            return Ok(());
        }
        s.busy = true;
        let media = if matches!(self.backend, Backend::Console(..) | Backend::Net(..)) {
            // Keep the published configuration readable until finish_reset commits.
            // Network cleanup needs only the old link state, not queued frames.
            let mut media = Media::default();
            media.net.link = s.media.net.link;
            media
        } else {
            std::mem::take(&mut s.media)
        };
        drop(s);
        self.finish_reset(media)
    }
    /// Most recent backend reset failure, independent of guest reset acknowledgement.
    pub fn take_reset_error(&self) -> Result<Option<VmmError>> {
        Ok(self.lock()?.reset_error.take())
    }
    pub(in crate::virtio) fn finish_reset(&self, media: Media) -> Result<()> {
        let mut fresh_media = Media::default();
        let cleanup = match &self.backend {
            Backend::Fs(f) => f.reset(),
            Backend::Vsock(b, _) => {
                fresh_media.vsock_reset = true;
                b.reset()
            }
            Backend::Sound(b, _) if media.pcm.open() => b.close_stream(),
            Backend::Net(b, mac, _) => {
                fresh_media.net.mac = *mac;
                fresh_media.net.link = media.net.link;
                b.set_mac(*mac)
            }
            _ => Ok(()),
        };
        let mut s = self.lock()?;
        s.busy = false;
        s.resetting = false;
        if let Err(e) = cleanup {
            s.reset_error = Some(e);
        }
        let r = &mut s.regs;
        let mut fresh = Regs::new(r.queues.len());
        self.backend.limits(&mut fresh);
        fresh.command = r.command;
        fresh.bar = r.bar;
        fresh.bar4 = r.bar4;
        fresh.line = r.line;
        fresh.window = r.window;
        fresh.irq.control = r.irq.control;
        std::mem::swap(&mut fresh.irq.table, &mut r.irq.table);
        *r = fresh;
        if matches!(self.backend, Backend::Console(..)) {
            fresh_media.console = std::mem::take(&mut s.media.console);
            fresh_media.console.reset();
        }
        s.media = fresh_media;
        drop(s);
        self.deliver()
    }
}
