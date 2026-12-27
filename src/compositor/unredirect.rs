//! Fullscreen unredirection (picom's `unredir-if-possible`): while one opaque
//! window covers the whole screen, the server draws it directly and no frames
//! are composed. The `_NET_WM_CM_Sn` selection is kept throughout.

use super::*;

/// How long a window must cover the screen before compositing is suspended,
/// so that short-lived fullscreen windows do not toggle redirection.
pub(super) const UNREDIRECT_DELAY: Duration = Duration::from_millis(200);

impl Compositor {
    /// True while frames are being composed (not failed, not unredirected).
    pub fn is_compositing(&self) -> bool {
        self.active && !self.unredirected
    }

    /// The topmost on-screen window hides everything else and has no alpha.
    fn screen_is_covered(&self) -> bool {
        self.children
            .iter()
            .rev()
            .filter_map(|window| self.windows.get(window))
            .find(|entry| !entry.off_screen(self.width, self.height))
            .is_some_and(|entry| {
                if entry.opacity != u16::MAX || !self.fading.is_empty() {
                    return false;
                }
                let area = entry.outer_area();
                entry.depth != 32
                    && area.x1 <= 0
                    && area.y1 <= 0
                    && area.x2 >= i32::from(self.width)
                    && area.y2 >= i32::from(self.height)
            })
    }

    /// Suspend or resume compositing to match the window stack. Returns true
    /// while unredirected.
    pub(super) fn update_redirection(&mut self, conn: &RustConnection) -> Result<bool> {
        if !self.unredirect_allowed || !self.msc_ready {
            return Ok(false);
        }
        // The stack and geometry must be current before judging them.
        self.apply_pending_resize(conn)?;
        if self.sync_needed {
            self.sync_tree(conn)?;
            self.sync_needed = false;
        }
        if self.geometry_check_needed {
            let children = self.children.clone();
            self.refresh_top_level_geometry(conn, &children);
            self.geometry_check_needed = false;
        }

        if !self.screen_is_covered() {
            self.covered_since = None;
            if self.unredirected {
                self.redirect(conn)?;
            }
            return Ok(false);
        }
        if self.unredirected {
            return Ok(true);
        }
        let since = *self.covered_since.get_or_insert_with(Instant::now);
        // Never pull the overlay out from under a frame still in flight.
        if since.elapsed() < UNREDIRECT_DELAY || self.pending_serial.is_some() {
            return Ok(false);
        }
        self.unredirect(conn)?;
        Ok(true)
    }

    fn unredirect(&mut self, conn: &RustConnection) -> Result<()> {
        for entry in self.windows.values_mut() {
            release_surface(conn, entry);
        }
        conn.composite_unredirect_subwindows(self.root, Redirect::MANUAL)?
            .check()?;
        self.redirected = false;
        conn.unmap_window(self.overlay)?.check()?;
        self.unredirected = true;
        self.settling.clear();
        tracing::debug!("fullscreen window: compositing suspended");
        Ok(())
    }

    fn redirect(&mut self, conn: &RustConnection) -> Result<()> {
        conn.composite_redirect_subwindows(self.root, Redirect::MANUAL)?
            .check()?;
        self.redirected = true;
        conn.map_window(self.overlay)?.check()?;
        self.unredirected = false;
        self.covered_since = None;
        self.damage_everything();
        tracing::debug!("compositing resumed");
        Ok(())
    }
}
