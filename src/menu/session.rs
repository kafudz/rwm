//! Popup input session: pointer/keyboard grabs for modal popups.

use super::*;

/// Hand a dismissing outside click to the WM before closing, so it can
/// retarget the click in the same gesture: a click on a bar item closes
/// this popup and opens that item's popup (overline included); other
/// clicks are simply consumed by the closed popup, as before. (Replaying
/// the press with `AllowEvents` does not work here: this grab was taken
/// by request, not activated by the press, so there is nothing to replay.)
pub(crate) fn relay_click_to_wm(conn: &RustConnection, window: Window, press: &ButtonPressEvent) {
    // ClientMessages are delivered to the client that created the target
    // window, so address the WM's supporting-wm-check window (published
    // on the root) rather than the root itself.
    let Some(root) = conn
        .query_tree(window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|tree| tree.parent)
    else {
        return;
    };
    let Some(check_atom) = conn
        .intern_atom(false, b"_NET_SUPPORTING_WM_CHECK")
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.atom)
    else {
        return;
    };
    let Some(target) = conn
        .get_property(false, root, check_atom, AtomEnum::WINDOW, 0, 1)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(|reply| reply.value32().and_then(|mut it| it.next()))
    else {
        return;
    };
    let Some(atom) = conn
        .intern_atom(false, b"_RWM_POPUP_CLICK")
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.atom)
    else {
        return;
    };
    let _ = conn.send_event(
        false,
        target,
        EventMask::NO_EVENT,
        ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: target,
            type_: atom,
            data: ClientMessageData::from([
                press.root_x as i32 as u32,
                press.root_y as i32 as u32,
                u32::from(press.detail),
                u32::from(press.state),
                press.time,
            ]),
        },
    );
    let _ = conn.flush();
}

pub(crate) fn grab_keyboard(conn: &RustConnection, window: Window) -> bool {
    for _ in 0..120 {
        let status = conn
            .grab_keyboard(
                false,
                window,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.status);
        if status == Some(GrabStatus::SUCCESS) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

/// Own both input grabs for the lifetime of a popup.
///
/// A popup that failed to acquire either grab used to enter its blocking event
/// loop anyway. In that state Escape could be ignored and clicks outside the
/// window were never delivered to it, leaving an apparently frozen popup on
/// screen. Acquiring the grabs is now an all-or-nothing operation. The pointer
/// grab uses `owner_events = false`, so outside clicks are always delivered to
/// the popup window with coordinates relative to that window.
pub(crate) struct PopupSession<'a> {
    conn: &'a RustConnection,
    previous_revert_to: InputFocus,
    previous_focus: Window,
}

impl<'a> PopupSession<'a> {
    pub(crate) fn acquire(
        conn: &'a RustConnection,
        window: Window,
        pointer_events: EventMask,
    ) -> Result<Self> {
        let previous = conn.get_input_focus()?.reply()?;

        if !grab_keyboard(conn, window) {
            return Err(anyhow!("could not acquire the X11 keyboard grab for popup"));
        }

        let mut pointer_grabbed = false;
        for _ in 0..120 {
            let status = conn
                .grab_pointer(
                    false,
                    window,
                    pointer_events,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    x11rb::CURRENT_TIME,
                )
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|reply| reply.status);
            if status == Some(GrabStatus::SUCCESS) {
                pointer_grabbed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        if !pointer_grabbed {
            conn.ungrab_keyboard(x11rb::CURRENT_TIME).ok();
            conn.set_input_focus(previous.revert_to, previous.focus, x11rb::CURRENT_TIME)
                .ok();
            conn.flush().ok();
            return Err(anyhow!("could not acquire the X11 pointer grab for popup"));
        }

        let focus_cookie =
            match conn.set_input_focus(InputFocus::POINTER_ROOT, window, x11rb::CURRENT_TIME) {
                Ok(cookie) => cookie,
                Err(error) => {
                    conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
                    conn.ungrab_keyboard(x11rb::CURRENT_TIME).ok();
                    conn.set_input_focus(previous.revert_to, previous.focus, x11rb::CURRENT_TIME)
                        .ok();
                    conn.flush().ok();
                    return Err(error.into());
                }
            };
        if let Err(error) = focus_cookie.check() {
            conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
            conn.ungrab_keyboard(x11rb::CURRENT_TIME).ok();
            conn.set_input_focus(previous.revert_to, previous.focus, x11rb::CURRENT_TIME)
                .ok();
            conn.flush().ok();
            return Err(error.into());
        }

        let session = Self {
            conn,
            previous_revert_to: previous.revert_to,
            previous_focus: previous.focus,
        };
        // If flushing fails, `session` is dropped and releases both grabs.
        conn.flush()?;
        Ok(session)
    }
}

/// Make a popup process exit when the window manager that started it is gone
/// (crash, kill, replaced by another WM). Without this a popup could outlive
/// rwm and sit on the screen of the next session.
pub(crate) fn exit_when_orphaned() {
    let parent = std::os::unix::process::parent_id();
    let result = std::thread::Builder::new()
        .name("rwm-popup-parent-watch".into())
        .stack_size(128 * 1024)
        .spawn(move || watch_parent_exit(parent));
    if let Err(error) = result {
        tracing::error!(%error, "could not start popup parent watcher; closing popup safely");
        std::process::exit(1);
    }
}

/// Sleep in the kernel until the window-manager parent exits. Linux pidfds
/// avoid the old 500 ms timer wake-up while a popup is open. Older kernels or
/// restricted environments retain a low-frequency parent-ID fallback.
#[cfg(target_os = "linux")]
fn watch_parent_exit(parent: u32) {
    if std::os::unix::process::parent_id() != parent {
        std::process::exit(0);
    }

    let parent_pid = i32::try_from(parent).ok().and_then(Pid::from_raw);
    if let Some(parent_pid) = parent_pid {
        match pidfd_open(parent_pid, PidfdFlags::empty()) {
            Ok(parent_fd) => {
                if std::os::unix::process::parent_id() != parent {
                    std::process::exit(0);
                }
                let mut fds = [PollFd::new(&parent_fd, PollFlags::IN)];
                loop {
                    match poll(&mut fds, None) {
                        // A pidfd becomes readable when the referenced process
                        // exits. The popup must not outlive its window manager.
                        Ok(_) => std::process::exit(0),
                        Err(Errno::INTR) => continue,
                        Err(error) => {
                            tracing::warn!(%error, "pidfd parent watch failed; using timed fallback");
                            break;
                        }
                    }
                }
            }
            Err(error) => {
                tracing::debug!(%error, "pidfd parent watch unavailable; using timed fallback");
            }
        }
    }

    while std::os::unix::process::parent_id() == parent {
        std::thread::sleep(Duration::from_millis(500));
    }
    std::process::exit(0);
}

/// Non-Linux Unix targets use the conservative, low-frequency fallback.
#[cfg(not(target_os = "linux"))]
fn watch_parent_exit(parent: u32) {
    while std::os::unix::process::parent_id() == parent {
        std::thread::sleep(Duration::from_millis(500));
    }
    std::process::exit(0);
}

/// Closes a popup when the user switches workspace.
///
/// rwm publishes the tag set shown on every monitor in
/// `_RWM_SELECTED_TAGS` on the root window. The popup watches it itself, so
/// it goes away on a workspace change even if the window manager could not
/// stop it.
pub(crate) struct WorkspaceWatch {
    root: Window,
    atom: Atom,
    last: Vec<u32>,
}

impl WorkspaceWatch {
    pub(crate) fn new(conn: &RustConnection, root: Window) -> Option<Self> {
        let atom = conn
            .intern_atom(false, b"_RWM_SELECTED_TAGS")
            .ok()?
            .reply()
            .ok()?
            .atom;
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .ok()?;
        let last = Self::read(conn, root, atom);
        Some(Self { root, atom, last })
    }

    fn read(conn: &RustConnection, root: Window, atom: Atom) -> Vec<u32> {
        conn.get_property(false, root, atom, AtomEnum::CARDINAL, 0, 64)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| reply.value32().map(|values| values.collect()))
            .unwrap_or_default()
    }

    /// Whether `event` reports a different set of visible workspaces than the
    /// one the popup was opened on. Rewrites of the same value are ignored.
    pub(crate) fn changed(&mut self, conn: &RustConnection, event: &Event) -> bool {
        let Event::PropertyNotify(e) = event else {
            return false;
        };
        if e.window != self.root || e.atom != self.atom {
            return false;
        }
        let now = Self::read(conn, self.root, self.atom);
        if now == self.last {
            return false;
        }
        self.last = now;
        true
    }
}

impl Drop for PopupSession<'_> {
    fn drop(&mut self) {
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
        self.conn.ungrab_keyboard(x11rb::CURRENT_TIME).ok();
        self.conn
            .set_input_focus(
                self.previous_revert_to,
                self.previous_focus,
                x11rb::CURRENT_TIME,
            )
            .ok();
        self.conn.flush().ok();
    }
}
