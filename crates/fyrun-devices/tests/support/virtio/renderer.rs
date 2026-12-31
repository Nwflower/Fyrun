use super::gpu::*;
use super::*;
use GpuBackendError::Guest as Reject;
use gpu_proto::*;
use std::collections::BTreeSet;
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Control {
    pub blocked: AtomicBool,
    pub entered: AtomicBool,
    pub crash: AtomicBool,
    pub fatal: AtomicBool,
    pub dropped: AtomicBool,
    pub tokens: Mutex<Vec<FenceToken>>,
    pub retired: Mutex<Vec<FenceToken>>,
    pub resets: AtomicUsize,
}
pub struct Renderer {
    owner: ThreadId,
    caps: GpuBackendCaps,
    ctl: Arc<Control>,
    contexts: BTreeSet<u32>,
    resource: Option<u32>,
    attached: Option<u32>,
    backing: Vec<(u64, u32)>,
    pixels: [u8; 32],
    crop: GpuRect,
    frames: FramePublisher,
    soft: Soft2dBackend,
}
pub fn build(ctl: Arc<Control>, caps: GpuBackendCaps) -> Res<VirtioPci> {
    let main = thread::current().id();
    VirtioPci::gpu_with_backend(
        ram(),
        Arc::new(Irq::default()),
        19,
        config(1),
        move |frames| {
            assert_ne!(main, thread::current().id());
            Ok(Box::new(Renderer::new(ctl, caps, frames)?))
        },
    )
}
pub fn fake() -> (Guest, Arc<Control>) {
    let ctl = Arc::new(Control::default());
    let other = ctl.clone();
    let g = Guest::new(|m, i| {
        VirtioPci::gpu_with_backend(m, i, 19, config(1), move |frames| {
            Ok(Box::new(Renderer::new(
                other,
                GpuBackendCaps {
                    features: VIRGL,
                    num_capsets: 2,
                },
                frames,
            )?))
        })
        .unwrap()
    });
    (g, ctl)
}
impl Renderer {
    fn new(ctl: Arc<Control>, caps: GpuBackendCaps, frames: FramePublisher) -> Res<Self> {
        Ok(Self {
            owner: thread::current().id(),
            caps,
            ctl,
            contexts: BTreeSet::new(),
            resource: None,
            attached: None,
            backing: vec![],
            pixels: [0; 32],
            crop: GpuRect::default(),
            soft: Soft2dBackend::new(config(1), frames.clone())?,
            frames,
        })
    }
    fn check(&self) {
        assert_eq!(self.owner, thread::current().id());
    }
    fn transfer(&mut self, t: Transfer3d, m: &dyn GuestMemory) -> GpuResult<()> {
        assert_eq!(Some(t.id), self.resource);
        assert_eq!(t.stride, 16);
        assert_eq!((t.offset, t.level, t.layer_stride), (0, 0, 0));
        let mut guest = [0; 32];
        let mut offset = 0;
        for &(addr, n) in &self.backing {
            let end = offset + n as usize;
            if t.from_host {
                m.write_gpa(Gpa(addr), &self.pixels[offset..end])?;
            } else {
                m.read_gpa(Gpa(addr), &mut guest[offset..end])?;
            }
            offset = end;
        }
        if !t.from_host {
            let [x, y, _] = t.origin;
            let [w, h, _] = t.size;
            for row in 0..h as usize {
                let a = (y as usize + row) * 16 + x as usize * 4;
                let len = w as usize * 4;
                self.pixels[a..a + len].copy_from_slice(&guest[row * 16..row * 16 + len]);
            }
        }
        Ok(())
    }
}
impl Drop for Renderer {
    fn drop(&mut self) {
        self.check();
        self.ctl.dropped.store(true, SeqCst);
    }
}
impl VirtioGpuBackend for Renderer {
    fn name(&self) -> &'static str {
        "test-virgl"
    }
    fn caps(&self) -> GpuBackendCaps {
        self.caps
    }
    fn capset_info(&self, index: u32) -> GpuResult<GpuCapsetInfo> {
        Ok(GpuCapsetInfo {
            id: index + 1,
            max_version: 2,
            max_size: 4,
        })
    }
    fn capset(&self, id: u32, version: u32) -> GpuResult<Vec<u8>> {
        Ok(words(&[id * 100 + version]))
    }
    fn execute(
        &mut self,
        ctx: u32,
        cmd: GpuCommand<'_>,
        m: &dyn GuestMemory,
    ) -> GpuResult<GpuResponse> {
        use GpuCommand::*;
        use VirglCommand::*;
        self.check();
        self.ctl.entered.store(true, SeqCst);
        let start = Instant::now();
        while self.ctl.blocked.load(SeqCst) {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::yield_now();
        }
        assert!(!self.ctl.crash.load(SeqCst), "injected worker panic");
        if self.ctl.fatal.load(SeqCst) {
            return Err(VmmError::Device("renderer lost".into()).into());
        }
        match cmd {
            Virgl(ContextCreate(name)) => {
                assert_eq!(name, b"test");
                if !self.contexts.insert(ctx) {
                    return Err(Reject(INVALID_CONTEXT));
                }
            }
            Virgl(Create(r)) => {
                assert_eq!(
                    (
                        r.target,
                        r.format,
                        r.bind,
                        r.width,
                        r.height,
                        r.depth,
                        r.array_size
                    ),
                    (2, 67, 2, 4, 2, 1, 1)
                );
                assert!(r.flags <= 1);
                if self.resource.is_some() {
                    return Err(Reject(INVALID_RESOURCE));
                }
                self.resource = Some(r.id);
            }
            Virgl(_) if !self.contexts.contains(&ctx) => return Err(Reject(INVALID_CONTEXT)),
            Virgl(ContextDestroy) => {
                self.contexts.remove(&ctx);
            }
            Virgl(ContextAttach(id)) => {
                assert_eq!(self.resource, Some(id));
                self.attached = Some(ctx);
            }
            Virgl(ContextDetach(id)) => {
                assert_eq!(self.resource, Some(id));
                self.attached = None;
            }
            Virgl(Submit(bytes)) => {
                assert_eq!(self.attached, Some(ctx));
                for px in self.pixels.as_chunks_mut::<4>().0 {
                    px.copy_from_slice(bytes);
                }
            }
            Virgl(Transfer(t)) => self.transfer(t, m)?,
            Attach { id, entries } if Some(id) == self.resource => self.backing = entries,
            SetScanout { id, rect, .. } if Some(id) == self.resource => self.crop = rect,
            Flush { id, .. } if Some(id) == self.resource => {
                let r = self.crop;
                let mut rgba = vec![];
                for y in r.y..r.y + r.height {
                    let start = (y * 16 + r.x * 4) as usize;
                    rgba.extend(&self.pixels[start..start + r.width as usize * 4]);
                }
                self.frames.publish(0, r.width, r.height, rgba)?;
            }
            Unref(id) if self.resource == Some(id) => {
                self.resource = None;
                self.backing.clear();
            }
            other => return self.soft.execute(ctx, other, m),
        }
        Ok(GpuResponse::ok())
    }
    fn create_fence(&mut self, token: FenceToken) -> Res<bool> {
        self.check();
        self.ctl.tokens.lock().unwrap().push(token);
        Ok(false)
    }
    fn poll(&mut self, retired: &mut Vec<FenceToken>) -> Res<()> {
        self.check();
        retired.append(&mut self.ctl.retired.lock().unwrap());
        Ok(())
    }
    fn check_save_ready(&self) -> Res<()> {
        self.check();
        if !self.contexts.is_empty() || self.resource.is_some() {
            return Err(VmmError::VmState("live VirGL state".into()));
        }
        Ok(())
    }
    fn snapshot_2d(&self) -> Res<Vec<u8>> {
        self.soft.snapshot_2d()
    }
    fn restore_2d(&mut self, b: &[u8], m: &dyn GuestMemory) -> Res<()> {
        self.soft.restore_2d(b, m)
    }
    fn reset(&mut self) -> Res<()> {
        self.check();
        self.contexts.clear();
        self.resource = None;
        self.attached = None;
        self.backing.clear();
        self.ctl.resets.fetch_add(1, SeqCst);
        self.soft.reset()
    }
}
