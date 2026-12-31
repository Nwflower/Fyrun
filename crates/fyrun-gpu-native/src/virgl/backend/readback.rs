use super::*;
const RESOURCE_FLAG_Y_0_TOP: u32 = 1;
const PIPE_BUFFER: u32 = 0;
const GL_CONTEXT_LOST: u32 = 0x0507;
impl VirglBackend {
    pub(super) fn discard_readbacks(&mut self) {
        while let Some(r) = self.readbacks.pop_front() {
            // SAFETY: Each queued GL sync belongs to this share group and is deleted once.
            unsafe { (self.state.gl.delete_sync)(r.sync) };
            self.free_pbos.push(r.pbo);
        }
    }
    pub(super) fn clear_scanout(&mut self, index: u32) -> GpuResult<()> {
        if self.scanouts[index as usize].take().is_some() {
            self.readbacks.retain(|r| {
                if r.index != index {
                    return true;
                }
                // SAFETY: This entry is removed and owns a live sync in the share group.
                unsafe { (self.state.gl.delete_sync)(r.sync) };
                self.free_pbos.push(r.pbo);
                false
            });
            self.display.disable(index)?;
        }
        Ok(())
    }
    /// Queues an asynchronous copy of the scanout rectangle. It is ordered in the GL stream after
    /// all rendering submitted so far, so the guest may reuse the buffer once its fence retires.
    pub(super) fn start_readback(&mut self, scanout: Scanout) -> GpuResult<()> {
        let reject = |reason: &str| {
            log_warning(format_args!(
                "cannot present resource {}: {reason}",
                scanout.resource
            ));
            GpuBackendError::Guest(UNSPEC)
        };
        // Buffer and texture names occupy distinct GL namespaces and can alias.
        if self
            .resources
            .get(&scanout.resource)
            .is_none_or(|r| r.spec.target == PIPE_BUFFER)
        {
            return Err(reject("no scanout texture"));
        }
        let mut info = ResourceInfo::default();
        // SAFETY: `info` matches the C structure.
        let rc = unsafe { (self.api.resource_get_info)(scanout.resource as c_int, &mut info) };
        if rc != 0 || info.tex_id == 0 {
            return Err(reject(&format!("resource has no texture ({rc})")));
        }
        if scanout.x >= info.width || scanout.y >= info.height {
            return Err(reject("scanout rectangle is outside the resource"));
        }
        let width = scanout.width.min(info.width - scanout.x);
        let height = scanout.height.min(info.height - scanout.y);
        let bottom_up = (info.flags & RESOURCE_FLAG_Y_0_TOP) != 0;
        let gl_y = if bottom_up {
            info.height - scanout.y - height
        } else {
            scanout.y
        };
        let size = (width as usize) * (height as usize) * 4;
        if size > 4096 * 4096 * 4 {
            return Err(reject("scanout is too large"));
        }

        if self.free_pbos.is_empty() {
            self.finish_readbacks(true).map_err(device)?;
        }
        let Some(pbo) = self.free_pbos.pop() else {
            return Err(device("host GPU does not finish readbacks").into());
        };

        let gl = &self.state.gl;
        // SAFETY: GL calls on this thread with a current context; the base context shares the
        // texture, and all pointers are buffer offsets or valid storage.
        let sync = unsafe {
            // Make rendering from virglrenderer's context visible to the base context.
            let rendered = (gl.fence_sync)(GL_SYNC_GPU_COMMANDS_COMPLETE, 0);
            (gl.flush)();
            if rendered.is_null() || !self.state.host.make_current(self.state.host.base) {
                if !rendered.is_null() {
                    (gl.delete_sync)(rendered);
                }
                self.free_pbos.push(pbo);
                return Err(device("cannot synchronize shared texture").into());
            }
            (gl.wait_sync)(rendered, 0, GL_TIMEOUT_IGNORED);
            (gl.delete_sync)(rendered);

            (gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, self.fbo);
            (gl.framebuffer_texture_2d)(
                GL_READ_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                info.tex_id,
                0,
            );
            let complete =
                (gl.check_framebuffer_status)(GL_READ_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
            let mut sync = null_mut();
            if complete {
                (gl.bind_buffer)(GL_PIXEL_PACK_BUFFER, pbo);
                // Orphans the previous storage, so no wait for older readers is needed.
                (gl.buffer_data)(GL_PIXEL_PACK_BUFFER, size as isize, null(), GL_STREAM_READ);
                (gl.read_pixels)(
                    scanout.x as c_int,
                    gl_y as c_int,
                    width as c_int,
                    height as c_int,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    null_mut(),
                );
                (gl.bind_buffer)(GL_PIXEL_PACK_BUFFER, 0);
                sync = (gl.fence_sync)(GL_SYNC_GPU_COMMANDS_COMPLETE, 0);
            }
            // Do not keep the guest's texture alive through the attachment.
            (gl.framebuffer_texture_2d)(
                GL_READ_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                0,
                0,
            );
            (gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, 0);
            (gl.flush)();
            let error = (gl.get_error)();
            if error != 0 {
                if !sync.is_null() {
                    (gl.delete_sync)(sync);
                }
                self.free_pbos.push(pbo);
                self.leave_base_context();
                if error == GL_CONTEXT_LOST {
                    return Err(device("GL context lost during scanout").into());
                }
                return Err(reject(&format!("GL scanout readback error {error:#x}")));
            }
            sync
        };
        self.leave_base_context();
        if sync.is_null() {
            self.free_pbos.push(pbo);
            return Err(reject("texture is not readable as a framebuffer"));
        }
        self.readbacks.push_back(Readback {
            index: scanout.index,
            pbo,
            sync,
            width,
            height,
            bottom_up,
        });
        Ok(())
    }

    pub(super) fn finish_readbacks(&mut self, wait: bool) -> Result<(), String> {
        let mut timeout = if wait { 2_000_000_000 } else { 0 };
        let gl = &self.state.gl;
        while let Some(r) = self.readbacks.front() {
            // SAFETY: Every queued sync was inserted by this GL share group.
            let status = unsafe { (gl.client_wait_sync)(r.sync, 0, timeout) };
            if status == GL_TIMEOUT_EXPIRED {
                break;
            }
            if status == 0x911D {
                return Err("glClientWaitSync failed".into());
            }
            timeout = 0;
            let Some(r) = self.readbacks.pop_front() else {
                break;
            };
            // SAFETY: Removed from the queue and deleted exactly once.
            unsafe { (gl.delete_sync)(r.sync) };
            self.free_pbos.push(r.pbo);
            if !self.state.host.make_current(self.state.host.base) {
                return Err("lost base GL context".into());
            }
            let size = (r.width * r.height * 4) as usize;
            let mut rgba = vec![0; size];
            // SAFETY: Only map the completed PBO within its allocated range,
            // copying all rows before unmapping and releasing the context.
            let valid = unsafe {
                (gl.bind_buffer)(GL_PIXEL_PACK_BUFFER, r.pbo);
                let p =
                    (gl.map_buffer_range)(GL_PIXEL_PACK_BUFFER, 0, size as isize, GL_MAP_READ_BIT);
                let ok = if !p.is_null() {
                    let pixels = std::slice::from_raw_parts(p.cast::<u8>(), size);
                    copy_opaque_rows(pixels, &mut rgba, r.width as usize * 4, r.bottom_up);
                    (gl.unmap_buffer)(GL_PIXEL_PACK_BUFFER) != 0
                } else {
                    false
                };
                (gl.bind_buffer)(GL_PIXEL_PACK_BUFFER, 0);
                ok
            };
            self.leave_base_context();
            if !valid {
                return Err("failed to map or unmap scanout buffer".into());
            }
            self.display
                .publish(r.index, r.width, r.height, rgba)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}
/// Copies RGBA rows top-down. A scanout has no meaningful alpha, so it is forced opaque.
fn copy_opaque_rows(src: &[u8], dst: &mut [u8], stride: usize, bottom_up: bool) {
    let rows = src.len() / stride;
    for (i, out) in dst.chunks_exact_mut(stride).enumerate() {
        let row = if bottom_up { rows - 1 - i } else { i };
        let line = &src[row * stride..(row + 1) * stride];
        for (s, d) in line
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out.as_chunks_mut::<4>().0.iter_mut())
        {
            *d = [s[0], s[1], s[2], 0xFF];
        }
    }
}
