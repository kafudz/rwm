//! Frame production: rendering, Present submission and tree sync.

use super::*;

pub(crate) fn descendant_event_mask(existing: EventMask) -> EventMask {
    existing
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::SUBSTRUCTURE_NOTIFY
        // `_NET_WM_WINDOW_OPACITY` changes.
        | EventMask::PROPERTY_CHANGE
}

/// Collapse a long or redundant rectangle list to its bounding box.
fn bound(areas: &mut Vec<Area>) {
    if areas.len() > MAX_DAMAGE_RECTS {
        let union = areas.iter().copied().reduce(Area::union);
        areas.clear();
        areas.extend(union);
    }
}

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
                // Its damage was consumed and may never have reached the screen.
                self.damage_everything();
                if self.health.note_stall() {
                    self.fail(conn, "Present stopped completing frames");
                    return;
                }
            }
        }
        // Without the first MSC reply no frame is ever rendered, while the
        // redirected screen stays frozen.
        if !self.msc_ready && self.started.elapsed() > PENDING_FRAME_TIMEOUT {
            self.fail(conn, "Present never reported the display clock");
            return;
        }
        let now = Instant::now();
        self.end_holds(conn, |_, hold| hold.until <= now);
        self.run_settle(conn);
        self.step_fades();
        match self.update_redirection(conn) {
            // Nothing to compose; damage is repainted in full on return.
            Ok(true) => {
                self.dirty = false;
                return;
            }
            Ok(false) => {}
            Err(err) => {
                self.fail(conn, &format!("{err:#}"));
                return;
            }
        }
        if !self.dirty {
            return;
        }
        if let Err(err) = self.recover_starved_buffers(conn) {
            self.fail(conn, &format!("{err:#}"));
            return;
        }
        if let Err(err) = self.render(conn) {
            self.fail(conn, &format!("{err:#}"));
        }
    }

    /// Without its IdleNotify a buffer stays busy forever, and with no free
    /// buffer nothing is submitted, so no other watchdog would ever fire.
    /// Replace the buffers: the server keeps its own reference to any pixmap
    /// it is still reading.
    fn recover_starved_buffers(&mut self, conn: &RustConnection) -> Result<()> {
        if !self.msc_ready || self.pending_serial.is_some() || self.ready() {
            self.starved_since = None;
            return Ok(());
        }
        let since = *self.starved_since.get_or_insert_with(Instant::now);
        if since.elapsed() > PENDING_FRAME_TIMEOUT {
            tracing::warn!("Present never released the output buffers; replacing them");
            self.starved_since = None;
            if self.health.note_buffer_rebuild(Instant::now()) {
                return Err(anyhow!("output buffers keep getting stuck"));
            }
            self.create_buffers(conn)?;
            self.damage_everything();
        }
        Ok(())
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

        self.apply_pending_resize(conn)?;

        // In copy mode, periodically probe whether page flips work again
        // (e.g. after a transient post-resume downgrade latched copy mode).
        // The probe renders a full frame and submits it as a flip; a FLIP
        // completion leaves copy mode (see the CompleteNotify handler).
        let flip_probe = flip_probe_due(
            self.copy_mode,
            self.policy == PresentPolicy::Auto && !self.multi_crtc,
            self.force_copy,
            self.copy_frames,
        );

        let children = if self.sync_needed {
            self.sync_needed = false;
            self.sync_tree(conn)?
        } else {
            self.children.clone()
        };

        let Some(buffer_idx) = self.free_buffer_index(flip_probe) else {
            return Ok(());
        };

        // ConfigureNotify is asynchronous and several geometry changes can
        // already be queued while the WM is processing one event. Reconcile
        // against the server's current geometry before calculating damage or
        // naming a replacement Composite pixmap, just as Picom does when it
        // adopts pending geometry before laying out a frame.
        if self.geometry_check_needed {
            self.refresh_top_level_geometry(conn, &children);
            self.geometry_check_needed = false;
        }

        let Some((region, rects)) = self.frame_damage(buffer_idx, flip_probe) else {
            return Ok(());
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

        let (missing_surface, repair_area) =
            self.paint_windows(conn, &children, region, buffer_picture)?;

        // A freshly named pixmap can expose the server's new size before the
        // corresponding ConfigureNotify has been consumed. Never present a
        // frame clipped with the old geometry: damage just the reconciled
        // windows' old∪new extents and compose again with the fresh
        // dimensions (abandoning the frame keeps the previous screen
        // intact, so this also avoids a flash during rapid resizes).
        if let Some(area) = repair_area {
            // `frame_damage` consumed every pending rectangle, including ones
            // unrelated to the resized window: queue them again.
            self.add_damage(region);
            self.add_damage(area);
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

    /// Apply a queued screen resize. Busy buffers can be freed at once (the
    /// server holds its own reference), whereas waiting would stall: a
    /// flipped buffer only idles when a later frame replaces it.
    pub(super) fn apply_pending_resize(&mut self, conn: &RustConnection) -> Result<()> {
        if let Some((width, height)) = self.pending_size.take() {
            if width != self.width || height != self.height {
                self.width = width;
                self.height = height;
                self.create_buffers(conn)?;
                self.damage_everything();
            }
        }
        Ok(())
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

    /// The area of buffer `target` to repaint: what changed this frame plus
    /// whatever it missed while other buffers were being painted. `None` means
    /// the damage was entirely off-screen and no frame is needed.
    fn frame_damage(&mut self, target: usize, flip_probe: bool) -> Option<(Area, Vec<Rectangle>)> {
        let full = Area::new(0, 0, u32::from(self.width), u32::from(self.height));
        let changed: Vec<Area> = match self.take_damage() {
            FrameDamage::OffScreen => {
                self.dirty = false;
                return None;
            }
            FrameDamage::Region(rects) => rects.into_iter().map(Area::from).collect(),
            FrameDamage::Full => vec![full],
        };
        for (index, buffer) in self.buffers.iter_mut().enumerate() {
            if index != target {
                buffer.stale.extend_from_slice(&changed);
                bound(&mut buffer.stale);
            }
        }
        let mut areas = std::mem::take(&mut self.buffers[target].stale);
        // A probe must hand Present a complete frame.
        if flip_probe {
            areas = vec![full];
        } else {
            areas.extend(changed);
            bound(&mut areas);
        }
        let areas: Vec<Area> = areas
            .into_iter()
            .filter_map(|area| area.clamp(self.width, self.height))
            .collect();
        let region = areas.iter().copied().reduce(Area::union).unwrap_or(full);
        let mut rects: Vec<Rectangle> = areas.into_iter().map(Area::rectangle).collect();
        if rects.is_empty() {
            rects.push(full.rectangle());
        }
        Some((region, rects))
    }

    /// Refresh tracked root children from the X server. Geometry queries are
    /// pipelined so a burst of resizes costs one round trip, not one round trip
    /// per window. This closes the gap between queued ConfigureNotify events
    /// and the server's final geometry before the next frame is laid out.
    pub(super) fn refresh_top_level_geometry(
        &mut self,
        conn: &RustConnection,
        children: &[Window],
    ) {
        let mut pending = Vec::new();
        for &window in children {
            if window == self.overlay || window == self.selection_window {
                continue;
            }
            match conn.get_geometry(window) {
                Ok(cookie) => pending.push((window, cookie)),
                Err(error) => tracing::debug!(
                    window = window,
                    error = %error,
                    "could not queue geometry refresh"
                ),
            }
        }

        for (window, cookie) in pending {
            let Ok(geometry) = cookie.reply() else {
                // A DestroyNotify may still be queued. Stop painting a stale
                // named pixmap and let the next tree sync retire the XID.
                if self.windows.contains_key(&window) {
                    self.damage_window(window);
                    self.remove_window(conn, window);
                    self.sync_needed = true;
                }
                continue;
            };
            let Some(entry) = self.windows.get_mut(&window) else {
                continue;
            };
            let resized = entry.w != geometry.width
                || entry.h != geometry.height
                || entry.bw != geometry.border_width;
            let moved = entry.x != geometry.x || entry.y != geometry.y;
            if !resized && !moved {
                continue;
            }
            entry.x = geometry.x;
            entry.y = geometry.y;
            entry.w = geometry.width;
            entry.h = geometry.height;
            entry.bw = geometry.border_width;
            if resized && entry.held.is_none() {
                release_surface(conn, entry);
            }
            self.damage_geometry_change();
            if resized {
                self.begin_settle(window);
            }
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
    /// Returns `(missing_surface, repair_area)`: a window whose surface
    /// could not be named, and the union of old∪new extents of windows
    /// whose pixmap size disagreed with the cached geometry (the frame
    /// must be abandoned and retried with the reconciled dimensions,
    /// damaging only those extents).
    fn paint_windows(
        &mut self,
        conn: &RustConnection,
        children: &[Window],
        region: Area,
        buffer_picture: Picture,
    ) -> Result<(bool, Option<Area>)> {
        let mut missing_surface = false;
        let mut repair_area: Option<Area> = None;
        for &window in children {
            if window == self.overlay || window == self.selection_window {
                continue;
            }
            let alpha = self
                .windows
                .get(&window)
                .map_or(u16::MAX, |entry| self.window_alpha(window, entry.opacity));
            if let Some(entry) = self.windows.get(&window) {
                if entry.shadow && region.intersects(entry.paint_area()) {
                    self.paint_shadow(conn, buffer_picture, entry.outer_area(), alpha)?;
                }
            }
            let Some(entry) = self.windows.get_mut(&window) else {
                continue;
            };
            if !region.intersects(entry.paint_area()) {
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
                    // Do not draw with a clip region calculated from the stale
                    // dimensions. The next pass rebuilds damage from the
                    // reconciled extent (old∪new, so no border strip of the
                    // old size survives) and composes again.
                    let old_area = Area::new(
                        i32::from(old_geometry.0),
                        i32::from(old_geometry.1),
                        u32::from(old_geometry.2) + u32::from(old_geometry.4) * 2,
                        u32::from(old_geometry.3) + u32::from(old_geometry.4) * 2,
                    );
                    let old_area = if entry.shadow {
                        with_shadow(old_area)
                    } else {
                        old_area
                    };
                    let union = old_area.union(entry.paint_area());
                    repair_area = Some(match repair_area {
                        Some(area) => area.union(union),
                        None => union,
                    });
                    continue;
                }
            }
            let Some(picture) = entry.picture else {
                continue;
            };
            let (shown_width, shown_height) = entry.shown_size();
            let width = u32::from(entry.surface_width).min(shown_width) as u16;
            let height = u32::from(entry.surface_height).min(shown_height) as u16;
            if width == 0 || height == 0 {
                missing_surface = true;
                continue;
            }
            let op = if entry.depth == 32 || alpha < u16::MAX {
                PictOp::OVER
            } else {
                PictOp::SRC
            };
            // A translucent window is composited through a constant mask.
            let mask = if alpha < u16::MAX {
                let mask = conn.generate_id()?;
                let color = Color {
                    red: 0,
                    green: 0,
                    blue: 0,
                    alpha,
                };
                conn.render_create_solid_fill(mask, color)?;
                mask
            } else {
                x11rb::NONE
            };
            conn.render_composite(
                op,
                picture,
                mask,
                buffer_picture,
                0,
                0,
                0,
                0,
                entry.shown_origin().0,
                entry.shown_origin().1,
                width,
                height,
            )?;
            if mask != x11rb::NONE {
                conn.render_free_picture(mask)?;
            }
        }
        Ok((missing_surface, repair_area))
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

    /// Submit the finished buffer with Present (page flip or damage copy) and
    /// record the pending-frame bookkeeping.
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
        // The request is not `check()`ed: that would cost a round trip on every
        // frame. A rejection arrives as an error event carrying this sequence
        // number, which `observe` matches.
        let request = conn.present_pixmap(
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
        )?;
        self.present_sequence = Some(request.sequence_number());
        drop(request);
        conn.flush()?;

        if update != x11rb::NONE {
            let _ = conn.xfixes_destroy_region(update);
        }

        self.pending_serial = Some(self.serial);
        self.pending_since = Some(Instant::now());
        if flip_probe {
            self.probe_serial = Some(self.serial);
        }
        // A probe counts too. Otherwise the counter stays on a probe
        // boundary and a failed probe repeats on every refresh.
        if self.copy_mode {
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
                    let mut entry = entry;
                    entry.shadow = self.shadows && !entry.override_redirect;
                    entry.opacity = read_opacity(conn, window, self.opacity_atom);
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
                // A client may reparent an existing child (common in toolkit
                // tab/side-panel implementations). Refresh this association on
                // every tree walk, not only when the XID is first discovered;
                // otherwise future damage is routed to its former ancestor.
                self.top_level.insert(window, top);
                if visited.insert(window) {
                    self.ensure_watched(conn, window);
                    stack.push((window, top));
                }
            }
        }

        let gone: Vec<Window> = self
            .observed_masks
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

    /// Observe structure changes on every descendant, including InputOnly
    /// containers. InputOnly windows cannot have Damage objects, but they can
    /// own children; skipping them here used to hide nested tab/side-pane
    /// ConfigureNotify and CreateNotify events from the compositor.
    pub(crate) fn ensure_watched(&mut self, conn: &RustConnection, window: Window) {
        let Ok(cookie) = conn.get_window_attributes(window) else {
            return;
        };
        let Ok(attrs) = cookie.reply() else {
            return;
        };

        let first_observation = !self.observed_masks.contains_key(&window);
        let mask = descendant_event_mask(attrs.your_event_mask);
        if mask != attrs.your_event_mask {
            match conn.change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().event_mask(mask),
            ) {
                Ok(cookie) => {
                    if let Err(error) = cookie.check() {
                        tracing::debug!(
                            window = window,
                            error = %error,
                            "could not subscribe to descendant structure events"
                        );
                        return;
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        window = window,
                        error = %error,
                        "could not queue descendant structure event subscription"
                    );
                    return;
                }
            }
        }
        if first_observation {
            // Keep the mask before our addition so cleanup can restore the
            // WM's original selections without disturbing unrelated events.
            self.observed_masks.insert(window, attrs.your_event_mask);
        }

        // InputOnly windows participate in the tree walk and event routing,
        // but do not have a drawable that Damage can monitor.
        if attrs.class == WindowClass::INPUT_ONLY || self.watched.contains_key(&window) {
            return;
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
        self.settling.remove(&window);
        if let Some(damage) = self.watched.remove(&window) {
            self.damage_index.remove(&damage);
            let _ = conn.damage_destroy(damage);
        }
        self.top_level.remove(&window);

        // Restore just the two bits this compositor added. Preserve any other
        // event selections changed by the WM since the original subscription.
        if let Some(original) = self.observed_masks.remove(&window) {
            let current = conn
                .get_window_attributes(window)
                .ok()
                .and_then(|cookie| cookie.reply().ok());
            if let Some(attrs) = current {
                let structure = EventMask::STRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_NOTIFY;
                let mask = attrs.your_event_mask.remove(structure) | (original & structure);
                let _ = conn.change_window_attributes(
                    window,
                    &ChangeWindowAttributesAux::new().event_mask(mask),
                );
            }
        }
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
