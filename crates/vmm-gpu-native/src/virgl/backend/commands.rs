use super::*;
use GpuBackendError::Guest;

const BAD: GpuBackendError = Guest(INVALID_PARAMETER);
fn check(rc: c_int) -> GpuResult<()> {
    if rc == 0 { Ok(()) } else { Err(BAD) }
}
impl VirglBackend {
    pub(super) fn dispatch(
        &mut self,
        ctx: u32,
        cmd: GpuCommand<'_>,
        mem: &dyn GuestMemory,
    ) -> GpuResult<GpuResponse> {
        use GpuCommand::*;
        match cmd {
            Virgl(op) => self.virgl(ctx, op)?,
            Create2d { id, .. } if self.resources.contains_key(&id) => {
                return Err(Guest(INVALID_RESOURCE));
            }
            Create2d {
                id,
                format,
                width,
                height,
            } => {
                // Like GL scanout, the VirGL display is opaque. Use the matching
                // X format so the portable 2D codec also restores opaque pixels.
                let format = match format {
                    1 => 2,
                    3 => 4,
                    67 => 134,
                    121 => 68,
                    other => other,
                };
                return self.soft.execute(
                    ctx,
                    Create2d {
                        id,
                        format,
                        width,
                        height,
                    },
                    mem,
                );
            }
            Attach { id, entries } if self.resources.contains_key(&id) => {
                self.attach(id, entries, mem)?
            }
            Detach(id) if self.resources.contains_key(&id) => {
                if !self.detach(id) {
                    return Err(BAD);
                }
            }
            Unref(id) if self.resources.contains_key(&id) => {
                for i in 0..self.scanouts.len() {
                    if self.scanouts[i].is_some_and(|s| s.resource == id) {
                        self.clear_scanout(i as u32)?;
                    }
                    if self.display.snapshot(i as u32)?.cursor.resource == id {
                        self.display.set_cursor(i as u32, GpuCursor::default())?;
                    }
                }
                self.destroy_resource(id);
            }
            SetScanout { index, id, rect } => {
                if index as usize >= self.scanouts.len() {
                    return Err(Guest(INVALID_SCANOUT));
                }
                if let Some(r) = self.resources.get(&id) {
                    validate(r.spec, rect)?;
                    self.soft.execute(
                        ctx,
                        SetScanout {
                            index,
                            id: 0,
                            rect: GpuRect::default(),
                        },
                        mem,
                    )?;
                    self.clear_scanout(index)?;
                    self.scanouts[index as usize] = Some(Scanout {
                        index,
                        resource: id,
                        x: rect.x,
                        y: rect.y,
                        width: rect.width,
                        height: rect.height,
                    });
                } else {
                    self.soft.execute(ctx, cmd, mem)?;
                    self.clear_scanout(index)?;
                }
            }
            Flush { id, rect } if self.resources.contains_key(&id) => {
                if rect != GpuRect::default() {
                    validate(self.resource(id)?, rect)?;
                }
                for i in 0..self.scanouts.len() {
                    if let Some(scanout) = self.scanouts[i]
                        && scanout.resource == id
                    {
                        self.start_readback(scanout)?;
                    }
                }
            }
            Transfer2d { id, rect, offset } if self.resources.contains_key(&id) => {
                validate(self.resource(id)?, rect)?;
                self.transfer(
                    0,
                    Transfer3d {
                        origin: [rect.x, rect.y, 0],
                        size: [rect.width, rect.height, 1],
                        offset,
                        id,
                        level: 0,
                        stride: 0,
                        layer_stride: 0,
                        from_host: false,
                    },
                )?;
            }
            Cursor {
                index,
                mut cursor,
                move_only,
            } => {
                if index as usize >= self.scanouts.len() {
                    return Err(Guest(INVALID_SCANOUT));
                }
                if move_only {
                    cursor = GpuCursor {
                        x: cursor.x,
                        y: cursor.y,
                        ..self.display.snapshot(index)?.cursor
                    };
                }
                let Some(r) = self.resources.get(&cursor.resource) else {
                    return self.soft.execute(ctx, cmd, mem);
                };
                if r.spec.width != 64
                    || r.spec.height != 64
                    || cursor.hot_x >= 64
                    || cursor.hot_y >= 64
                {
                    return Err(BAD);
                }
                self.display.set_cursor(index, cursor)?;
            }
            _ => return self.soft.execute(ctx, cmd, mem),
        }
        Ok(GpuResponse::ok())
    }
    fn resource(&self, id: u32) -> GpuResult<Resource3d> {
        self.resources
            .get(&id)
            .map(|r| r.spec)
            .ok_or(Guest(INVALID_RESOURCE))
    }
    fn virgl(&mut self, ctx: u32, op: VirglCommand<'_>) -> GpuResult<()> {
        use VirglCommand::*;
        if !matches!(op, Create(_) | ContextCreate(_) | Transfer(_))
            && !self.contexts.contains(&ctx)
        {
            return Err(Guest(INVALID_CONTEXT));
        }
        match op {
            ContextCreate(name) => {
                if ctx == 0 || self.contexts.contains(&ctx) {
                    return Err(Guest(INVALID_CONTEXT));
                }
                let mut text = [0; 65];
                if name.len() > 64 {
                    return Err(BAD);
                }
                text[..name.len()].copy_from_slice(name);
                // SAFETY: text is NUL-terminated with at least name.len() readable bytes.
                check(unsafe {
                    (self.api.context_create)(ctx, name.len() as u32, text.as_ptr().cast())
                })?;
                self.contexts.insert(ctx);
            }
            ContextDestroy => {
                self.contexts.remove(&ctx);
                // SAFETY: The live context was removed exactly once.
                unsafe { (self.api.context_destroy)(ctx) };
            }
            ContextAttach(id) | ContextDetach(id) => {
                self.resource(id)?;
                let f = if matches!(op, ContextAttach(_)) {
                    self.api.ctx_attach_resource
                } else {
                    self.api.ctx_detach_resource
                };
                // SAFETY: Both IDs denote live renderer objects.
                unsafe { f(ctx as c_int, id as c_int) };
            }
            Create(r) => {
                if r.id == 0 || self.resources.contains_key(&r.id) || self.soft.has_resource(r.id) {
                    return Err(Guest(INVALID_RESOURCE));
                }
                let mut args = ResourceCreateArgs {
                    handle: r.id,
                    target: r.target,
                    format: r.format,
                    bind: r.bind,
                    width: r.width,
                    height: r.height,
                    depth: r.depth,
                    array_size: r.array_size,
                    last_level: r.last_level,
                    nr_samples: r.samples,
                    flags: r.flags,
                };
                // SAFETY: Initialized ABI record, zero iovecs until a separate attach.
                check(unsafe { (self.api.resource_create)(&mut args, null_mut(), 0) })?;
                self.resources.insert(
                    r.id,
                    Resource {
                        spec: r,
                        backing: None,
                    },
                );
            }
            Transfer(t) => self.transfer(ctx, t)?,
            Submit(bytes) => {
                if !bytes.len().is_multiple_of(4) {
                    return Err(BAD);
                }
                let mut aligned = vec![0u64; bytes.len().div_ceil(8)];
                // SAFETY: The disjoint, 8-byte aligned allocation covers all
                // input bytes. submit_cmd consumes the dwords synchronously.
                check(unsafe {
                    std::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        aligned.as_mut_ptr().cast(),
                        bytes.len(),
                    );
                    (self.api.submit_cmd)(
                        aligned.as_mut_ptr().cast(),
                        ctx as c_int,
                        (bytes.len() / 4) as c_int,
                    )
                })?;
            }
        }
        Ok(())
    }
    fn transfer(&self, ctx: u32, t: Transfer3d) -> GpuResult<()> {
        if ctx != 0 && !self.contexts.contains(&ctx) {
            return Err(Guest(INVALID_CONTEXT));
        }
        let r = self.resources.get(&t.id).ok_or(Guest(INVALID_RESOURCE))?;
        if r.backing.is_none() || t.level > r.spec.last_level {
            return Err(BAD);
        }
        let [x, y, z] = t.origin;
        let [w, h, d] = t.size;
        let mut region = VirglBox { x, y, z, w, h, d };
        // SAFETY: A null iov selects the pinned backing retained by r. The
        // renderer validates format-specific strides and box against that list.
        check(unsafe {
            if t.from_host {
                (self.api.transfer_read_iov)(
                    t.id,
                    ctx,
                    t.level,
                    t.stride,
                    t.layer_stride,
                    &mut region,
                    t.offset,
                    null_mut(),
                    0,
                )
            } else {
                (self.api.transfer_write_iov)(
                    t.id,
                    ctx,
                    t.level as c_int,
                    t.stride,
                    t.layer_stride,
                    &mut region,
                    t.offset,
                    null_mut(),
                    0,
                )
            }
        })
    }
    fn attach(
        &mut self,
        id: u32,
        entries: Vec<(u64, u32)>,
        mem: &dyn GuestMemory,
    ) -> GpuResult<()> {
        let r = self.resources.get_mut(&id).ok_or(Guest(INVALID_RESOURCE))?;
        if r.backing.is_some() || entries.is_empty() {
            return Err(BAD);
        }
        let mut pins = Vec::with_capacity(entries.len());
        let mut iov = Vec::with_capacity(entries.len());
        for (addr, n) in entries {
            let pin = mem.pin_range(Gpa(addr), n as usize).map_err(|_| BAD)?;
            if !pin.prot().read || !pin.prot().write || pin.len() != n as usize {
                return Err(BAD);
            }
            iov.push(Iovec {
                base: pin.host_ptr().cast(),
                len: pin.len(),
            });
            pins.push(pin);
        }
        let mut iov = iov.into_boxed_slice();
        // SAFETY: Each RW range owns its lease. Both the boxed list and
        // leases remain stable until detach_iov returns.
        check(unsafe {
            (self.api.resource_attach_iov)(id as c_int, iov.as_mut_ptr(), iov.len() as c_int)
        })?;
        r.backing = Some(Backing {
            _pins: pins,
            _iov: iov,
        });
        Ok(())
    }
    fn detach(&mut self, id: u32) -> bool {
        if let Some(r) = self.resources.get_mut(&id)
            && r.backing.is_some()
        {
            let (mut ptr, mut count) = (null_mut(), 0);
            // SAFETY: Retain the original list and all leases through this call.
            unsafe { (self.api.resource_detach_iov)(id as c_int, &mut ptr, &mut count) };
            r.backing = None;
            true
        } else {
            false
        }
    }
    pub(super) fn destroy_resource(&mut self, id: u32) {
        self.detach(id);
        // SAFETY: Only live IDs reach this path, with no guest backing attached.
        unsafe { (self.api.resource_unref)(id) };
        self.resources.remove(&id);
    }
}
fn validate(r: Resource3d, rect: GpuRect) -> GpuResult<()> {
    if !(1..=4096).contains(&rect.width)
        || !(1..=4096).contains(&rect.height)
        || rect.x.checked_add(rect.width).is_none_or(|v| v > r.width)
        || rect.y.checked_add(rect.height).is_none_or(|v| v > r.height)
    {
        return Err(BAD);
    }
    Ok(())
}
