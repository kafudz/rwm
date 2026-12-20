//! Frame production: rendering, Present submission and tree sync.

use super::*;

/// Everything `submit_frame` needs about the frame being presented.
struct FrameSubmit<'a> {
    buffer_idx: usize,
    wait_fence: Fence,
    rects: &'a [Rectangle],
    region: Area,
    flip_probe: bool,
    missing_surface: bool,
}

impl Compositor {
    /// Render and present a frame if one is pending and a buffer is free.
    pub fn present_if_dirty(&mut self, conn: &RustConnection) {
        if !self.active {
            return;
        }
        // A frame that never completes must not block every later frame. Only
        // the pipeline slot is released here; a pixmap still marked busy is
        // never recycled, so this cannot hand the server a buffer it reads.
        if let Some(since) = self.pending_since {
            if since.elapsed() > PENDING_FRAME_TIMEOUT {
                tracing::warn!("Present did not complete a frame in 2 s; releasing the slot");
                self.pending_serial = None;
                self.pending_since = None;
                self.dirty = true;
                if self.health.note_stall() {
                    self.fail(conn, "Present stopped completing frames");
                    return;
                }
            }
        }
        self.run_settle(conn);
        if !self.dirty {
            return;
        }
        if let Err(err) = self.render(conn) {
            self.fail(conn, &format!("{err:#}"));
        }
    }

    /// True when the compositor shut itself down after a failure and the WM
    /// should rebuild it (with back-off). Another compositor taking over the
    /// selection is not a failure and never sets this.
    pub fn needs_restart(&self) -> bool {
        self.failed
    }

    /// Tear the compositor down after a fault and flag it for a rebuild.
    pub(crate) fn fail(&mut self, conn: &RustConnection, reason: &str) {
        tracing::warn!("compositor stopped, a rebuild is scheduled: {reason}");
        self.failed = true;
        self.shutdown(conn);
        present::set_compositor_active(false);
    }

    pub(crate) fn render(&mut self, conn: &RustConnection) -> Result<()> {
        if !self.msc_ready || self.pending_serial.is_some() {
            return Ok(());
        }

        if !self.apply_pending_resize(conn)? {
            return Ok(());
        }

        // In copy mode, periodically probe whether page flips work again
        // (e.g. after a transient post-resume downgrade latched copy mode).
        // The probe renders a full frame and submits it as a flip; a FLIP
        // completion leaves copy mode (see the CompleteNotify handler).
        let flip_probe = flip_probe_due(
            self.copy_mode,
            self.policy == PresentPolicy::Auto,
            self.force_copy,
            self.copy_frames,
        );

        let Some(buffer_idx) = self.free_buffer_index(flip_probe) else {
            return Ok(());
        };

        let Some((region, rects)) = self.frame_damage(flip_probe) else {
            return Ok(());
        };

        let children = if self.sync_needed {
            self.sync_needed = false;
            self.sync_tree(conn)?
        } else {
            self.children.clone()
        };

        // Client-render barrier for this frame (see `await_clients`).
        let wait_fence = self.buffers[buffer_idx].fence;
        self.await_clients(conn, wait_fence)?;

        let buffer_picture = self.buffers[buffer_idx].picture;
        // Clip to the exact rectangles: a small update costs a small amount of
        // drawing AND a small copy, which is what lets the copy finish inside
        // the vertical blank instead of tearing.
        conn.render_set_picture_clip_rectangles(buffer_picture, 0, 0, &rects)?;

        self.paint_background(conn, buffer_picture, &rects)?;

        let (missing_surface, geometry_repaired) =
            self.paint_windows(conn, &children, region, buffer_picture)?;

        // A freshly named pixmap can expose the server's new size before the
        // corresponding ConfigureNotify has been consumed. Never present a
        // frame clipped with the old geometry: rebuild the damage region and
        // compose again using the reconciled dimensions.
        if geometry_repaired {
            self.damage_everything();
            self.dirty = true;
            return Ok(());
        }

        // A window whose surface could not be named would leave the freshly
        // painted background visible inside its rectangle. Presenting that is
        // exactly the "wallpaper through the window" artifact, so abandon the
        // frame and retry instead. Bounded: a window that really is gone must
        // not block presentation forever.
        if missing_surface && self.hole_retries < MAX_HOLE_RETRIES {
            self.hole_retries = self.hole_retries.saturating_add(1);
            self.sync_needed = true;
            self.dirty = true;
            self.add_damage(region);
            return Ok(());
        }

        if missing_surface {
            // Retries are exhausted: this frame goes out with a hole.
            if self.health.note_hole_frame() {
                self.fail(conn, "window surfaces keep failing to name");
                return Ok(());
            }
        } else {
            self.health.note_clean_frame();
        }

        self.order_output(conn, buffer_idx, wait_fence)?;

        self.submit_frame(
            conn,
            FrameSubmit {
                buffer_idx,
                wait_fence,
                rects: &rects,
                region,
                flip_probe,
                missing_surface,
            },
        )?;
        Ok(())
    }

    /// Apply a queued screen resize. Returns `false` when a buffer is
    /// still in use and the caller must defer the frame.
    fn apply_pending_resize(&mut self, conn: &RustConnection) -> Result<bool> {
        if let Some((width, height)) = self.pending_size {
            if width != self.width || height != self.height {
                // Never free or resize a pixmap the server may still be
                // scanning or copying from.
                if self.buffers.iter().any(|buffer| buffer.in_use) {
                    self.dirty = true;
                    return Ok(false);
                }
                self.width = width;
                self.height = height;
                self.create_buffers(conn)?;
                self.damage_everything();
            }
            self.pending_size = None;
        }
        Ok(true)
    }

    /// Pick a free output buffer. Copy mode keeps one persistent image and
    /// updates it incrementally, so it must wait for that single buffer;
    /// flip mode alternates two.
    fn free_buffer_index(&mut self, flip_probe: bool) -> Option<usize> {
        if self.copy_mode && !flip_probe {
            match self.copy_buffer {
                Some(index) => (!self.buffers[index].in_use).then_some(index),
                None => {
                    let free = self.buffers.iter().position(|buffer| !buffer.in_use);
                    self.copy_buffer = free;
                    free
                }
            }
        } else {
            self.buffers.iter().position(|buffer| !buffer.in_use)
        }
    }

    /// The area to repaint this frame: the accumulated damage in copy mode,
    /// the full screen for a flip (or a copy-mode probe). `None` means the
    /// damage was entirely off-screen and no frame is needed.
    fn frame_damage(&mut self, flip_probe: bool) -> Option<(Area, Vec<Rectangle>)> {
        let full = Area::new(0, 0, u32::from(self.width), u32::from(self.height));
        if self.copy_mode && !flip_probe {
            match self.take_damage() {
                FrameDamage::OffScreen => {
                    self.dirty = false;
                    None
                }
                FrameDamage::Region(area, rects) => Some((area, rects)),
                FrameDamage::Full => Some((full, vec![full.rectangle()])),
            }
        } else {
            self.damage_area = None;
            self.damage_rects.clear();
            self.damage_overflow = false;
            Some((full, vec![full.rectangle()]))
        }
    }

    /// Wait until client rendering dispatched before this frame has landed.
    /// A screen-scoped Sync fence is the client-to-compositor barrier:
    /// TriggerFence becomes signaled only after previously dispatched
    /// rendering requests affecting this X screen have completed, including
    /// requests from other clients. AwaitFence prevents the server from
    /// processing the Render requests that follow until that work is
    /// complete. The fence starts triggered (and is left triggered by the
    /// previous output phase), so ResetFence is valid here; AwaitFence is
    /// essential because TriggerFence alone only queues a future state
    /// transition and does not make following requests wait for it.
    fn await_clients(&self, conn: &RustConnection, wait_fence: Fence) -> Result<()> {
        if wait_fence != x11rb::NONE {
            conn.sync_reset_fence(wait_fence)?;
            conn.sync_trigger_fence(wait_fence)?;
            conn.sync_await_fence(&[wait_fence])?;
        }
        Ok(())
    }

    /// Paint the desktop background (or opaque black) into the clip region.
    fn paint_background(
        &self,
        conn: &RustConnection,
        buffer_picture: Picture,
        rects: &[Rectangle],
    ) -> Result<()> {
        match &self.root_background {
            Some(background) => {
                // Source and destination offsets match per rectangle so the
                // wallpaper stays aligned across partial updates.
                for rect in rects {
                    conn.render_composite(
                        PictOp::SRC,
                        background.picture,
                        x11rb::NONE,
                        buffer_picture,
                        rect.x,
                        rect.y,
                        0,
                        0,
                        rect.x,
                        rect.y,
                        rect.width,
                        rect.height,
                    )?;
                }
            }
            None => {
                conn.render_fill_rectangles(
                    PictOp::SRC,
                    buffer_picture,
                    Color {
                        red: 0,
                        green: 0,
                        blue: 0,
                        alpha: u16::MAX,
                    },
                    rects,
                )?;
            }
        }
        Ok(())
    }

    /// Composite every visible window intersecting the frame region, in
    /// full. The destination picture clip (set by the caller to the frame
    /// rects) is what limits the actual pixels written, so repainting a
    /// window's whole surface is safe — and necessary: a window whose
    /// pixmap still holds stale texels (retained across a resize under
    /// Forget gravity, before the client repaints) must not leave those
    /// texels in place just because damage covered only part of it.
    /// Returns `(missing_surface, geometry_repaired)`: a window whose
    /// surface could not be named, and a window whose pixmap size disagreed
    /// with the cached geometry (the frame must be abandoned and retried
    /// with the reconciled dimensions).
    fn paint_windows(
        &mut self,
        conn: &RustConnection,
        children: &[Window],
        region: Area,
        buffer_picture: Picture,
    ) -> Result<(bool, bool)> {
        let mut missing_surface = false;
        let mut geometry_repaired = false;
        for &window in children {
            if window == self.overlay || window == self.selection_window {
                continue;
            }
            let Some(entry) = self.windows.get_mut(&window) else {
                continue;
            };
            if !region.intersects(entry.outer_area()) {
                continue;
            }
            if entry.picture.is_none() {
                let old_geometry = (entry.x, entry.y, entry.w, entry.h, entry.bw);
                if create_surface(conn, window, entry).is_err() {
                    missing_surface = true;
                    continue;
                }
                // Composite allocates a new backing pixmap on resize. The
                // server's pixmap can get ahead of a queued ConfigureNotify,
                // so reconcile our cached geometry with the exact dimensions
                // returned for the named pixmap and retry with fresh damage.
                if old_geometry != (entry.x, entry.y, entry.w, entry.h, entry.bw) {
                    geometry_repaired = true;
                    // Do not draw with a clip region calculated from the stale
                    // dimensions. The next pass will rebuild a full-screen
                    // damage region and use the reconciled window extent.
                    continue;
                }
            }
            let Some(picture) = entry.picture else {
                continue;
            };
            let (width, height) = (entry.surface_width, entry.surface_height);
            if width == 0 || height == 0 {
                missing_surface = true;
                continue;
            }
            let op = if entry.depth == 32 {
                PictOp::OVER
            } else {
                PictOp::SRC
            };
            conn.render_composite(
                op,
                picture,
                x11rb::NONE,
                buffer_picture,
                0,
                0,
                0,
                0,
                entry.x,
                entry.y,
                width,
                height,
            )?;
        }
        Ok((missing_surface, geometry_repaired))
    }

    /// Order this frame's Render operations before Present consumes the
    /// output pixmap: reuse the fence (now triggered), or fall back to a
    /// 1x1 readback on servers without Sync fences. A failed barrier is a
    /// compositor error, not a safe fallback, so it never proceeds silently.
    fn order_output(
        &self,
        conn: &RustConnection,
        buffer_idx: usize,
        wait_fence: Fence,
    ) -> Result<()> {
        if wait_fence != x11rb::NONE {
            conn.sync_reset_fence(wait_fence)?;
            conn.sync_trigger_fence(wait_fence)?;
        } else {
            let _reply = conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    self.buffers[buffer_idx].pixmap,
                    i16::try_from(self.width.saturating_sub(1)).unwrap_or(0),
                    i16::try_from(self.height.saturating_sub(1)).unwrap_or(0),
                    1,
                    1,
                    !0,
                )?
                .reply()?;
        }
        Ok(())
    }

    /// Submit the finished buffer with Present (page flip, or a partial
    /// copy update in copy mode) and record the pending-frame bookkeeping.
    fn submit_frame(&mut self, conn: &RustConnection, submit: FrameSubmit) -> Result<()> {
        let FrameSubmit {
            buffer_idx,
            wait_fence,
            rects,
            region,
            flip_probe,
            missing_surface,
        } = submit;
        self.serial = self.serial.wrapping_add(1).max(1);

        // `target_msc = 0` and `divisor = 0` ask Present for the next vertical
        // blank, calculated by the server from its own current clock. Passing
        // an absolute MSC derived from the last completion is subtly wrong: by
        // the time the request is processed a vblank may already have elapsed.
        let options = if self.force_copy || (self.copy_mode && !flip_probe) {
            PRESENT_OPTION_COPY
        } else {
            0
        };
        let covers_full = region.covers(self.width, self.height);
        let update = if self.copy_mode && !flip_probe {
            self.make_update_region(conn, rects, covers_full)
        } else {
            x11rb::NONE
        };

        // Issue PresentPixmap directly so `wait_fence` is actually transmitted.
        // The `present::present_pixmap_region` helper hard-codes it to NONE,
        // which silently discards the GPU ordering established above.
        conn.present_pixmap(
            self.overlay,
            self.buffers[buffer_idx].pixmap,
            self.serial,
            x11rb::NONE,
            update,
            0,
            0,
            x11rb::NONE,
            wait_fence,
            x11rb::NONE,
            options,
            0,
            0,
            0,
            &[],
        )?
        .check()?;

        if update != x11rb::NONE {
            let _ = conn.xfixes_destroy_region(update);
        }

        self.pending_serial = Some(self.serial);
        self.pending_since = Some(Instant::now());
        if flip_probe {
            self.probe_serial = Some(self.serial);
        } else if self.copy_mode {
            self.copy_frames = self.copy_frames.saturating_add(1);
        }
        self.hole_retries = 0;
        self.buffers[buffer_idx].serial = self.serial;
        self.buffers[buffer_idx].in_use = true;
        self.dirty = missing_surface;
        if missing_surface && self.copy_mode {
            self.add_damage(region);
        }
        Ok(())
    }

    /// Walk the whole window tree and synchronise damage watches and
    /// top-level surfaces with it.
    pub(crate) fn sync_tree(&mut self, conn: &RustConnection) -> Result<Vec<Window>> {
        let root_children = conn.query_tree(self.root)?.reply()?.children;
        let mut visited: HashSet<Window> = HashSet::new();
        visited.insert(self.root);
        let mut stack = Vec::new();

        for &window in &root_children {
            if window == self.overlay || window == self.selection_window {
                continue;
            }
            visited.insert(window);
            self.ensure_watched(conn, window);
            if !self.windows.contains_key(&window) {
                if let Some(entry) = make_entry(
                    conn,
                    window,
                    &self.visual_formats,
                    &self.format_depths,
                    self.fallback_format,
                ) {
                    self.windows.insert(window, entry);
                }
            }
            stack.push((window, window));
        }

        while let Some((parent, top)) = stack.pop() {
            let Ok(cookie) = conn.query_tree(parent) else {
                continue;
            };
            let Ok(reply) = cookie.reply() else {
                continue;
            };
            for window in reply.children {
                if window == self.overlay || window == self.selection_window {
                    continue;
                }
                if visited.insert(window) {
                    self.ensure_watched(conn, window);
                    self.top_level.insert(window, top);
                    stack.push((window, top));
                }
            }
        }

        let gone: Vec<Window> = self
            .watched
            .keys()
            .filter(|window| !visited.contains(*window))
            .copied()
            .collect();
        for window in gone {
            self.remove_watched(conn, window);
        }

        let live: HashSet<Window> = root_children.iter().copied().collect();
        let stale: Vec<Window> = self
            .windows
            .keys()
            .filter(|window| !live.contains(*window))
            .copied()
            .collect();
        for window in stale {
            self.remove_window(conn, window);
        }

        self.children = root_children.clone();
        Ok(root_children)
    }

    /// Start reporting damage for `window` and subscribe to structure changes
    /// of its children so newly created descendants are discovered.
    pub(crate) fn ensure_watched(&mut self, conn: &RustConnection, window: Window) {
        if self.watched.contains_key(&window) {
            return;
        }
        let Ok(cookie) = conn.get_window_attributes(window) else {
            return;
        };
        let Ok(attrs) = cookie.reply() else {
            return;
        };
        if attrs.class == WindowClass::INPUT_ONLY {
            return;
        }
        // Event masks are per client, so this only extends our own
        // subscription and leaves the window manager's existing masks intact.
        let mask = attrs.your_event_mask | EventMask::SUBSTRUCTURE_NOTIFY;
        if mask != attrs.your_event_mask {
            let _ = conn.change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().event_mask(mask),
            );
        }
        let Ok(damage) = conn.generate_id() else {
            return;
        };
        if conn
            .damage_create(damage, window, ReportLevel::NON_EMPTY)
            .is_err()
        {
            return;
        }
        self.damage_index.insert(damage, window);
        self.watched.insert(window, damage);
    }

    pub(crate) fn remove_watched(&mut self, conn: &RustConnection, window: Window) {
        let Some(damage) = self.watched.remove(&window) else {
            return;
        };
        self.damage_index.remove(&damage);
        self.top_level.remove(&window);
        let _ = conn.damage_destroy(damage);
    }

    pub(crate) fn remove_window(&mut self, conn: &RustConnection, window: Window) {
        self.settling.remove(&window);
        let Some(entry) = self.windows.remove(&window) else {
            return;
        };
        if let Some(picture) = entry.picture {
            let _ = conn.render_free_picture(picture);
        }
        if let Some(pixmap) = entry.pixmap {
            let _ = conn.free_pixmap(pixmap);
        }
    }
}
