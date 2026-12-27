//! Compositor startup/rebuild supervision and post-resume recovery. Split from `wm.rs`; same `Wm` inherent impl.

use super::*;

impl Wm {
    /// Start the built-in compositor when it is enabled and the server
    /// supports it. Failure leaves the normal direct-rendering path intact.
    pub(crate) fn start_compositor(&mut self) {
        if !self.config.compositor || self.compositor.is_some() {
            return;
        }
        match Compositor::new(&self.conn, self.root, self.screen_num) {
            Ok(mut compositor) => {
                compositor.set_effects(self.config.shadows, self.config.animations);
                // Existing windows were scanned before the compositor started.
                // Their default NorthWest bit gravity could have copied old
                // border pixels into their current backing pixmaps on earlier
                // resizes. Re-arm BitForget and request a complete repaint for
                // each one before the first composited frame is submitted.
                for window in self.clients.iter().map(|(_, client)| client.window) {
                    if let Err(error) = crate::compositor::prepare_existing_window_for_compositor(
                        &self.conn, window,
                    ) {
                        tracing::debug!(
                            window = window,
                            error = %error,
                            "could not prepare existing client for compositing"
                        );
                    }
                }

                crate::present::set_compositor_active(true);
                self.compositor = Some(compositor);
                self.compositor_started = Some(Instant::now());
                tracing::info!("built-in compositor enabled");
            }
            Err(err) => {
                tracing::warn!("built-in compositor unavailable: {err:#}");
                // A transient failure (X server still starting, another
                // compositor momentarily holding the selection, stale
                // post-resume driver resources) must not latch direct
                // rendering forever: `supervise_compositor` retries with
                // back-off until the attempt budget is spent.
                self.schedule_compositor_retry();
            }
        }
    }

    pub(crate) fn stop_compositor(&mut self) {
        if let Some(mut compositor) = self.compositor.take() {
            compositor.shutdown(&self.conn);
        }
        crate::present::set_compositor_active(false);
    }

    /// Rebuild a compositor that failed at run time (stalled Present, stale
    /// surfaces, runaway buffer allocation, a render error), with exponential
    /// back-off. Direct rendering keeps the screen usable in between.
    pub(crate) fn supervise_compositor(&mut self) {
        if self
            .compositor
            .as_ref()
            .is_some_and(Compositor::needs_restart)
        {
            let stable = self
                .compositor_started
                .is_some_and(|at| at.elapsed() >= COMPOSITOR_STABLE_AFTER);
            if stable {
                self.compositor_backoff = COMPOSITOR_RETRY_MIN;
                self.compositor_attempts = 0;
            }
            self.stop_compositor();
            self.compositor_started = None;
            self.schedule_compositor_retry();
            self.draw_all_bars();
            let _ = self.conn.flush();
            return;
        }
        let due = self.compositor_retry.is_some_and(|at| Instant::now() >= at);
        if !due || self.compositor.is_some() {
            return;
        }
        self.compositor_retry = None;
        self.start_compositor();
        if self.compositor.is_some() {
            self.compositor_started = Some(Instant::now());
            tracing::info!("compositor rebuilt after a failure");
            self.draw_all_bars();
            let _ = self.conn.flush();
        }
        // On failure `start_compositor` has already scheduled the next
        // retry with back-off.
    }

    pub(crate) fn schedule_compositor_retry(&mut self) {
        if !self.config.compositor {
            self.compositor_retry = None;
            return;
        }
        self.compositor_attempts = self.compositor_attempts.saturating_add(1);
        if self.compositor_attempts > COMPOSITOR_MAX_ATTEMPTS {
            // Never latch off permanently: a post-resume Xorg composite
            // state that rejects manual redirection clears only on its
            // own schedule (next suspend cycle, X restart), and giving up
            // would strand the session on direct rendering until the WM
            // itself is restarted. Reset the budget and keep retrying at
            // the capped backoff; direct rendering covers the interim.
            tracing::warn!(
                "compositor unavailable after repeated attempts; retrying indefinitely at reduced rate"
            );
            self.compositor_attempts = 0;
            self.compositor_backoff = COMPOSITOR_RETRY_MAX;
            self.compositor_retry = Some(Instant::now() + self.compositor_backoff);
            return;
        }
        self.compositor_retry = Some(Instant::now() + self.compositor_backoff);
        self.compositor_backoff = next_compositor_backoff(self.compositor_backoff);
    }

    /// Time until a scheduled compositor rebuild is due.
    pub(crate) fn compositor_retry_timeout(&self) -> Option<Duration> {
        self.compositor_retry
            .map(|at| at.saturating_duration_since(Instant::now()))
    }

    pub(crate) fn present_compositor(&mut self) {
        self.supervise_compositor();
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.present_if_dirty(&self.conn);
        }
    }

    /// Check whether the machine resumed from suspend and rebuild X11 display
    /// resources. GPU pixmaps, Present buffers and sync fences can become stale
    /// across deep sleep even though the X connection itself remains open.
    pub(crate) fn check_for_resume(&mut self) {
        if !self.resume_detector.resumed() {
            return;
        }

        // A compositor that ran stably before suspend gets a fresh retry
        // budget: failures from before the suspend say nothing about the
        // post-resume driver state.
        let stable = self
            .compositor_started
            .is_some_and(|at| at.elapsed() >= COMPOSITOR_STABLE_AFTER);
        if stable {
            self.compositor_attempts = 0;
            self.compositor_backoff = COMPOSITOR_RETRY_MIN;
        }

        tracing::info!("system resume detected; rebuilding compositor resources");
        if let Err(error) = self.recover_after_resume() {
            tracing::warn!("display recovery after resume was incomplete: {error:#}");
            // Prefer correct direct rendering over a compositor that may still
            // reference invalid driver resources, and let supervision rebuild
            // it with back-off instead of waiting for the next resume.
            // (`start_compositor` already scheduled a retry when the restart
            // itself failed; schedule one here for failures at other steps.)
            self.stop_compositor();
            if self.compositor_retry.is_none() {
                self.schedule_compositor_retry();
            }
            self.draw_all_bars();
            let _ = self.conn.flush();
        }
    }

    pub(crate) fn recover_after_resume(&mut self) -> Result<()> {
        // Stop first: shutdown unredirects the old tree and releases the old
        // overlay, Present buffers, Render pictures, Damage objects and fences.
        self.stop_compositor();

        // Refresh the root drawable size before querying RandR. Some X servers
        // deliver the screen-change notification slightly after the first
        // post-resume input event.
        if let Some(geometry) = self
            .conn
            .get_geometry(self.root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        {
            self.screen_rect =
                Rect::new(0, 0, u32::from(geometry.width), u32::from(geometry.height));
        } else {
            tracing::warn!("could not refresh root geometry after resume; retaining cached size");
        }

        if let Err(error) = self.update_geometry() {
            tracing::warn!("could not refresh monitor geometry after resume: {error:#}");
        }
        if let Some(caps_lock) = caps_lock_active(&self.conn) {
            self.caps_lock = caps_lock;
        }
        self.update_clock();
        self.update_status();
        if let Err(error) = self.refresh_systray() {
            tracing::warn!("could not refresh system tray after resume: {error:#}");
        }

        // Construct a completely new Composite/Present pipeline. This obtains
        // a fresh overlay, selection owner, redirected pixmaps, fences and
        // output buffers from the post-resume X server/driver state.
        self.start_compositor();
        if self.compositor.is_none() {
            // `start_compositor` schedules the supervised retry; report the
            // failure so the caller falls back to direct rendering meanwhile.
            return Err(anyhow::anyhow!(
                "compositor did not restart after resume (retry scheduled)"
            ));
        }
        self.draw_all_bars();
        self.present_compositor();
        self.conn.flush()?;
        Ok(())
    }

    // ---------------------------------------------------------------- setup
}
