use super::*;
use GpuBackendError::Guest;
use proto::*;
use std::collections::BTreeMap;
use vmm_contracts::{Gpa, PinnedGuestSlice};

pub(super) const BUDGET: usize = 128 << 20;
pub(super) const RESOURCES: usize = 4096;

pub(super) struct Resource {
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub uuid: Option<[u8; 16]>,
    pub backing: Vec<(u64, PinnedGuestSlice)>,
}
impl Resource {
    pub fn create(format: u32, width: u32, height: u32, budget: usize) -> GpuResult<Self> {
        if !matches!(format, 1..=4 | 67 | 68 | 121 | 134)
            || !(1..=4096).contains(&width)
            || !(1..=4096).contains(&height)
        {
            return Err(BAD);
        }
        let size = (width * height * 4) as usize;
        if size > budget {
            return Err(Guest(OUT_OF_MEMORY));
        }
        Ok(Self {
            format,
            width,
            height,
            pixels: vec![0; size],
            uuid: None,
            backing: vec![],
        })
    }
    pub fn attach(&mut self, entries: Vec<(u64, u32)>, mem: &dyn GuestMemory) -> GpuResult<()> {
        if !self.backing.is_empty() || entries.is_empty() || entries.len() > MAX_ENTRIES {
            return Err(BAD);
        }
        let mut total = 0u64;
        let mut backing = Vec::with_capacity(entries.len());
        for (addr, len) in entries {
            total += u64::from(len);
            if len == 0 || addr.checked_add(len.into()).is_none() || total > BUDGET as u64 {
                return Err(BAD);
            }
            let pin = mem.pin_range(Gpa(addr), len as usize).map_err(|_| BAD)?;
            if !pin.prot().read {
                return Err(BAD);
            }
            backing.push((addr, pin));
        }
        self.backing = backing;
        Ok(())
    }
    pub fn validate(&self, r: GpuRect) -> GpuResult<()> {
        if r.width == 0
            || r.height == 0
            || r.x > self.width
            || r.y > self.height
            || r.width > self.width - r.x
            || r.height > self.height - r.y
        {
            return Err(BAD);
        }
        Ok(())
    }
    fn transfer(&mut self, r: GpuRect, offset: u64) -> GpuResult<()> {
        self.validate(r)?;
        let stride = self.width as usize * 4;
        let row = r.width as usize * 4;
        let total: usize = self.backing.iter().map(|(_, pin)| pin.len()).sum();
        let span = (r.height as usize - 1) * stride + row;
        if span > total || offset > (total - span) as u64 {
            return Err(BAD);
        }
        let mut pins = self.backing.iter();
        let mut pin = &pins.next().ok_or(BAD)?.1;
        let mut src = offset as usize;
        for y in r.y..r.y + r.height {
            let pos = y as usize * stride + r.x as usize * 4;
            let mut dst = &mut self.pixels[pos..pos + row];
            while !dst.is_empty() {
                while src >= pin.len() {
                    src -= pin.len();
                    pin = &pins.next().ok_or(BAD)?.1;
                }
                let n = dst.len().min(pin.len() - src);
                pin.read_atomic(src, &mut dst[..n])?;
                src += n;
                dst = &mut dst[n..];
            }
            src += stride - row;
        }
        Ok(())
    }
    fn rgba(&self, r: GpuRect) -> Vec<u8> {
        let mut frame = Vec::with_capacity(r.bytes());
        for y in r.y..r.y + r.height {
            let start = ((y * self.width + r.x) * 4) as usize;
            for p in self.pixels[start..start + r.width as usize * 4]
                .as_chunks::<4>()
                .0
            {
                frame.extend(match self.format {
                    1 => [p[2], p[1], p[0], p[3]],
                    2 => [p[2], p[1], p[0], 255],
                    3 => [p[1], p[2], p[3], p[0]],
                    4 => [p[1], p[2], p[3], 255],
                    67 => [p[0], p[1], p[2], p[3]],
                    68 => [p[3], p[2], p[1], 255],
                    121 => [p[3], p[2], p[1], p[0]],
                    _ => [p[0], p[1], p[2], 255],
                });
            }
        }
        frame
    }
}
impl GpuRect {
    pub(super) fn bytes(self) -> usize {
        (self.width * self.height * 4) as usize
    }
    fn overlaps(self, b: Self) -> bool {
        self.x < b.x + b.width
            && b.x < self.x + self.width
            && self.y < b.y + b.height
            && b.y < self.y + self.height
    }
}
pub struct Soft2dBackend {
    pub(super) config: GpuDisplayConfig,
    pub(super) frames: FramePublisher,
    pub(super) resources: BTreeMap<u32, Resource>,
    pub(super) scanouts: Vec<(u32, GpuRect)>,
}
impl Soft2dBackend {
    pub fn has_resource(&self, id: u32) -> bool {
        self.resources.contains_key(&id)
    }

    pub fn new(config: GpuDisplayConfig, frames: FramePublisher) -> Result<Self> {
        config.validate()?;
        frames.snapshot(config.scanouts - 1)?;
        Ok(Self {
            config,
            frames,
            resources: BTreeMap::new(),
            scanouts: vec![Default::default(); config.scanouts as usize],
        })
    }
    fn resource(&mut self, id: u32) -> GpuResult<&mut Resource> {
        self.resources.get_mut(&id).ok_or(Guest(INVALID_RESOURCE))
    }
    fn set_scanout(&mut self, index: u32, id: u32, mut rect: GpuRect) -> GpuResult<()> {
        if id == 0 {
            rect = GpuRect::default();
        } else {
            let res = self.resource(id)?;
            if rect == GpuRect::default() {
                rect.width = res.width;
                rect.height = res.height;
            }
            res.validate(rect)?;
            let used: usize = self.scanouts.iter().map(|(_, r)| r.bytes()).sum();
            if used - self.scanouts[index as usize].1.bytes() + rect.bytes() > BUDGET {
                return Err(Guest(OUT_OF_MEMORY));
            }
        }
        if self.scanouts[index as usize] != (id, rect) {
            self.frames.disable(index)?;
        }
        self.scanouts[index as usize] = (id, rect);
        Ok(())
    }
    pub(super) fn validate_cursor(&self, c: GpuCursor) -> GpuResult<()> {
        if c.resource != 0 {
            let r = self
                .resources
                .get(&c.resource)
                .ok_or(Guest(INVALID_RESOURCE))?;
            if r.width != 64 || r.height != 64 || c.hot_x >= 64 || c.hot_y >= 64 {
                return Err(BAD);
            }
        }
        Ok(())
    }
}
impl VirtioGpuBackend for Soft2dBackend {
    fn name(&self) -> &'static str {
        "2d"
    }
    fn caps(&self) -> GpuBackendCaps {
        GpuBackendCaps {
            features: EDID | RESOURCE_UUID,
            num_capsets: 0,
        }
    }
    fn edid(&self, index: u32) -> GpuResult<Vec<u8>> {
        if index >= self.config.scanouts {
            return Err(Guest(INVALID_SCANOUT));
        }
        Ok(edid(self.config, index))
    }
    fn assign_uuid(&mut self, id: u32) -> GpuResult<[u8; 16]> {
        Ok(*self.resource(id)?.uuid.get_or_insert_with(uuid))
    }
    fn execute(
        &mut self,
        _ctx: u32,
        cmd: GpuCommand<'_>,
        mem: &dyn GuestMemory,
    ) -> GpuResult<GpuResponse> {
        use GpuCommand::*;
        match cmd {
            Create2d {
                id,
                format,
                width,
                height,
            } => {
                if id == 0 || self.resources.contains_key(&id) {
                    return Err(Guest(INVALID_RESOURCE));
                }
                if self.resources.len() >= RESOURCES {
                    return Err(Guest(OUT_OF_MEMORY));
                }
                let used: usize = self.resources.values().map(|r| r.pixels.len()).sum();
                self.resources
                    .insert(id, Resource::create(format, width, height, BUDGET - used)?);
            }
            Unref(id) => {
                self.resources.remove(&id).ok_or(Guest(INVALID_RESOURCE))?;
                for (i, scanout) in self.scanouts.iter_mut().enumerate() {
                    let index = i as u32;
                    if scanout.0 == id {
                        *scanout = Default::default();
                        self.frames.disable(index)?;
                    }
                    if self.frames.snapshot(index)?.cursor.resource == id {
                        self.frames.set_cursor(index, GpuCursor::default())?;
                    }
                }
            }
            SetScanout { index, id, rect } => {
                if index >= self.config.scanouts {
                    return Err(Guest(INVALID_SCANOUT));
                }
                self.set_scanout(index, id, rect)?;
            }
            Attach { id, entries } => {
                let used: usize = self.resources.values().map(|r| r.backing.len()).sum();
                if entries.len() > MAX_ENTRIES - used {
                    return Err(Guest(OUT_OF_MEMORY));
                }
                self.resource(id)?.attach(entries, mem)?;
            }
            Detach(id) => {
                let r = self.resource(id)?;
                if r.backing.is_empty() {
                    return Err(BAD);
                }
                r.backing.clear();
            }
            Transfer2d { id, rect, offset } => self.resource(id)?.transfer(rect, offset)?,
            Flush { id, rect } => {
                let res = self.resources.get(&id).ok_or(Guest(INVALID_RESOURCE))?;
                if rect != GpuRect::default() {
                    res.validate(rect)?;
                }
                for (i, &(scanout, r)) in self.scanouts.iter().enumerate() {
                    if scanout == id && (rect == GpuRect::default() || rect.overlaps(r)) {
                        self.frames
                            .publish(i as u32, r.width, r.height, res.rgba(r))?;
                    }
                }
            }
            Cursor {
                index,
                mut cursor,
                move_only,
            } => {
                if index >= self.config.scanouts {
                    return Err(Guest(INVALID_SCANOUT));
                }
                if move_only {
                    cursor = GpuCursor {
                        x: cursor.x,
                        y: cursor.y,
                        ..self.frames.snapshot(index)?.cursor
                    };
                }
                self.validate_cursor(cursor)?;
                self.frames.set_cursor(index, cursor)?;
            }
            Virgl(_) => return Err(Guest(UNSPEC)),
        }
        Ok(GpuResponse::ok())
    }
    fn check_save_ready(&self) -> Result<()> {
        Ok(())
    }
    fn snapshot_2d(&self) -> Result<Vec<u8>> {
        self.encode()
    }
    fn restore_2d(&mut self, bytes: &[u8], mem: &dyn GuestMemory) -> Result<()> {
        self.restore(bytes, mem)
    }
    fn reset(&mut self) -> Result<()> {
        self.frames
            .replace(vec![GpuDisplay::default(); self.scanouts.len()])?;
        self.scanouts.fill(Default::default());
        self.resources.clear();
        Ok(())
    }
}
