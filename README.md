# rwm

A dynamic window manager for X11 written in safe Rust (`x11rb`, `fontdue`),
with a built-in tear-free compositor, status bar and application launcher.
Our own code contains no `unsafe`; the only C library linked is libpam
(via the `pam` crate) for screen-locker authentication.

### Effects

The compositor draws drop shadows, fades new windows in and honors
`_NET_WM_WINDOW_OPACITY`. Turn the first two off with `shadows` and
`animations` in `src/config.rs`.

### Fullscreen unredirect

While an opaque window covers the whole screen for 200 ms, rwm stops
compositing so the window is drawn directly. It resumes as soon as anything
appears on top. With several monitors this only applies if one window spans all
of them. Set `RWM_NO_UNREDIRECT=1` to disable it.

To run without the compositor, for example to find out whether a screen fault
comes from it, set `RWM_NO_COMPOSITOR=1`.

## Platform

Linux only. rwm uses `pidfd_open` (kernel ≥ 5.3) via `rustix` for
child reaping and scans `/proc` to adopt inherited children, and speaks
X11 directly, so it needs a running X server (Xorg or compatible) — no
Wayland. CI and the PKGBUILD are Arch-oriented, but the crate builds on
any distribution with Rust ≥ 1.82 (`rust-version` in `Cargo.toml`).

## Build

```sh
cargo build --release
```

Building also needs `clang` and the PAM headers (`libpam`) for the
locker's PAM bindings — on Arch: `sudo pacman -S clang pam`.

Run it from `~/.xinitrc` with `exec rwm`. The display-manager session
(`contrib/rwm-session`, installed as `rwm-session` by the PKGBUILD)
runs `~/.xinitrc` when present and falls back to starting `rwm` directly.

rwm picks the DPI (96, 120, 144 or 192) from the primary monitor's resolution and
physical size when it starts, and publishes it as `Xft.dpi` for applications. To
choose it yourself, set `Xft.dpi` in `~/.Xresources` or set `RWM_DPI`.

rwm's own bar, popups and notifications do not follow that value: they stay at 96
DPI (a 36 px bar) on every screen. Set `RWM_DPI` (for example `120`) to enlarge
them too.

### Opening folders from a browser

rwm names itself `rwm` in `XDG_CURRENT_DESKTOP` and passes the display to D-Bus
and systemd services. The package sets a default file manager for folders and
selects the GTK portal. To choose the file manager yourself:

```sh
xdg-mime default pcmanfm.desktop inode/directory
```

### Arch package from your local tree

```sh
cd packaging/local
makepkg -si
```

This packages the files as they are on disk, including uncommitted changes,
as `rwm-local`.

To package the latest committed `main` as `rwm-git` instead, run `makepkg -si`
in `packaging/git`. Neither PKGBUILD sits at the repository root, because
makepkg's work directory there would be `src/`, the Rust sources.

## Runtime dependencies

Required: an X11 server (Xorg or compatible) and system fonts (`fontdb`
scans them; the bar uses JetBrainsMono Nerd Font, which the packages install,
for its text and icons). There is no Xlib/libX11 dependency — the X protocol is
pure Rust via `x11rb`. Building needs `cargo`/`rustc` plus `clang` and
the libpam headers for the locker's PAM bindings (see Build below).

Everything below is optional. A missing tool only disables its own
feature (a popup section or status icon); the window manager keeps
running. Program names are `Config` fields in `src/config.rs` (`nmcli_cmd`,
`pactl_cmd`, …), so wrappers or alternatives can be substituted there:

- `vexterm` — preferred terminal when installed (`Mod+Return`, scratchpad, `Terminal=true` apps)
- `xterm` — used when `vexterm` is not installed; the packages depend on it, so a new install always has a terminal
- `nmcli` (NetworkManager) — Wi-Fi/ethernet status and network popup;
  `nm-connection-editor` for the connection editor button
- `pactl` (PipeWire/PulseAudio) — volume display and keys
- `brightnessctl` — brightness keys and the screen popup
- `bluetoothctl` + `rfkill` (BlueZ) — Bluetooth status and controls
- screen lock is built in (`rwm --lock`, PAM-verified; set `lock_cmd`
  in `src/config.rs` to use an external locker such as `i3lock` instead);
  `loginctl`/`systemctl` (systemd) — power actions;
  `notify-send` (libnotify) — notifications

The clock and calendar read the system zone directly (`TZ`,
`/etc/localtime` TZif data) in pure Rust; no `date(1)` is needed.

## Popups

All dialogs are built in — the same binary re-invokes itself as a
short-lived child, so no external menu/dmenu binary is required:

- **Launcher** (`Mod+p`, `Mod+o`, or the menu icon left of the tags;
  the same keys or `Escape` close it): searchable list of
  `.desktop` applications.
- **Calendar** (click the clock): month grid under the local time/date.
  Makes no network requests.
- **Network** (click the network icon or connection name): connections and
  Wi-Fi, plus a Bluetooth section and a connection-editor button. The bar
  status shows the active Wi-Fi/ethernet connection name next to its icon.
- **Volume** (click the volume icon): output device and
  volume controls.
- **Screen** (click the screen icon): monitor name and screen-on time,
  brightness, a stepped **text size** slider (0.75×–2×, text only; it replaces
  an `Xft.dpi` set in your own X resources), **scale** buttons (1×–2×, the whole
  interface) and the monitor's resolutions. With more than one monitor, pick
  which to configure from the header or the layout diagram (the diagram does not
  move monitors). Text size and scale restart rwm in place; apps pick them up
  when next started. A new resolution is undone after 15 s unless you keep it;
  kept ones are restored at startup. Choices are stored in `~/.config/rwm/`.
  `RWM_DPI` overrides the scale buttons.
- **Battery** (click the battery icon): battery state.
- **Power** (click the power button, right of the clock): lock, log out, reboot, and
  shut down.

## Menu bar

The bar is laid out like the macOS menu bar: menu button, workspaces, layout
icon and the focused app's name on the left; tray, status icons and the clock
on the right, with the power button after the clock. The selected workspace
sits on a rounded highlight, while the open or hovered item uses a slightly
rounded rectangular highlight with 3 px corners; empty workspaces are dimmed.
Text is centred on the height of the capital letters. Set `clock_right: false`
in `src/config.rs` to centre the clock instead, or `show_window_title: false`
to hide the app name.

## Notifications

rwm is its own notification daemon (`org.freedesktop.Notifications`), so
`notify-send` and applications using libnotify work without dunst. Install
`libnotify` for `notify-send`:

```sh
notify-send "Build finished" "All tests passed"
notify-send -u critical "Battery low" "5% remaining"
```

Cards stack in the top-right corner. Left-click runs the default action (or a
button) and closes the card; right-click dismisses it. Low urgency stays for
4 s, normal for 6 s, and critical until dismissed, unless the sender sets its
own time; a card under the pointer waits. Application icons, images, sounds
and history are not shown.

rwm also raises its own notifications:

- Wi-Fi and Ethernet connected or disconnected, with the network name from
  `nmcli` when NetworkManager is present.
- Charger connected or disconnected, battery full, and low battery at 20 %
  and 10 %.
- File copy finished, or stopped before the whole file arrived. rwm watches
  `cp`, `mv`, `rsync`, `dd`, `scp`, PCManFM, Thunar, Nautilus, Nemo, Dolphin,
  RustFM, Folnix and Vexfm; add others with
  `RWM_COPY_PROGRAMS=name,name`. Files under 1 MiB, copies that take less than
  about a second, and moves within one disk (a rename) are not reported.

It needs a D-Bus session bus. If another daemon (dunst, mako, ...) already owns
the name, rwm leaves it in charge; remove it from `~/.xinitrc` to use the
built-in one.

## Window placement and the bar

- New floating windows open in the middle of the monitor (`center_new_windows`),
  including when the floating layout is active. Tiling layouts keep placing
  new windows in tiles; `Mod+Shift+space` toggles floating for the focused
  window. Dialogs open over their parent window.
- Bar items light up under the pointer. The scroll wheel changes the volume on
  the volume icon and the brightness on the screen icon.
- Caps Lock sits at the left of the system tray (`systray_after_caps_lock`).
- The screen popup shows brightness and screen-on time for this X session. The
  time is sampled once a minute and counts neither suspend nor DPMS-off time.

## Configure

There is deliberately no runtime configuration file (no `config.toml`):
configuration is compile-time only. Edit `src/config.rs`, rebuild with
`cargo build --release`, reinstall, and restart (`Mod+Shift+r` restarts
in place). Keybindings, colours, fonts, rules and layouts all live there,
as do the external tool program names listed above. `Mod` is `Alt`; `Mod+Return` opens `vexterm` when installed, otherwise `xterm` (the same choice serves `.desktop` entries with `Terminal=true`), `Mod+p` opens the menu, and
`Mod+Shift+q` quits.
`Mod+q` asks the focused window to close; `Mod+Ctrl+q` disconnects one that
does not respond (unsaved work is lost).

Layouts: `Mod+t` tiling, `Mod+f` floating, `Mod+m` monocle, `Mod+g` tiling with 12 px
window gaps (press again to go back to plain tiling), `Mod+Space` cycles all four.
`Mod+v` toggles hiding vacant tags in the bar; urgent tags blink once a second.

`Mod+grave` toggles a scratchpad terminal: spawned floating on first use, then
shown/hidden in place on the current tag (command and title in `src/config.rs`).
`Mod`+right-drag resizes from the corner nearest the pointer, and edges snap to
the screen. `Mod+arrows` focuses by direction, and `Mod+Tab` / `Mod+Shift+Tab` cycle
workspaces. The calendar popup shows the current time above the month grid
and makes no network requests.


## Limitations

- X11 only. There is no Wayland backend, and rwm expects one X screen; RandR
  outputs are mapped to monitor areas, but driver-specific multi-GPU/PRIME
  behaviour and exotic Xinerama setups are not part of the automated suite.
- The built-in compositor is intentionally small: drop shadows, fade-in and
  `_NET_WM_WINDOW_OPACITY`, with no blur, rounded corners or animation
  framework. Page flips require exactly one active CRTC rectangle matching the
  screen; mirrored outputs, multiple monitors, Xvfb and some drivers fall back
  to damage-copy presentation, which may tear on large updates. A stuck
  Present path is detected and rebuilt with back-off, while direct rendering
  keeps the session usable in the meantime.
- Configuration is compiled in. There is no runtime config file, no plugin ABI
  and no scripting layer; changing bindings, colours, fonts, rules or layouts
  means rebuilding and restarting (`Mod+Shift+r`).
- Popups, the launcher, calendar and status modules are separate invocations
  of the same binary. Optional status features depend on the external tools
  listed above; missing tools hide their own section rather than installing a
  replacement.
- The built-in locker authenticates through PAM (`/etc/pam.d/rwm`, installed
  from `contrib/pam.d/rwm`) and has no multi-display or remote-session support.
- Xvfb CI cannot reproduce physical page flips, GPU VSync behaviour, real
  suspend/resume or hotplug of real monitors. Those checks remain part of
  live-session validation before a stable release, as do real package
  install/upgrade tests.

## Recovery and troubleshooting

- **Restart in place:** `Mod+Shift+r` re-executes the installed binary, restores
  hidden windows and keeps workspaces and clients. **Quit:** `Mod+Shift+q`.
- **Screen corruption or compositor faults:** restart with
  `RWM_NO_COMPOSITOR=1` to run direct-rendering only, or `RWM_NO_UNREDIRECT=1`
  to disable fullscreen unredirect. `RWM_PRESENT_MODE=copy` (also
  `damage-copy`) forces damage-copy presentation and `RWM_PRESENT_MODE=flip`
  requests page flips; leave it unset for automatic selection. These are
  diagnostic environment variables, not a configuration system.
- **After suspend/resume:** rwm detects a boot-time clock jump, rebuilds the
  compositor, refreshes monitor geometry, status and systray, and retries a
  failed rebuild with back-off. The event loop wakes at least once a second
  even on a completely idle desktop, so recovery does not wait for an unrelated
  X event. If the screen still looks stale, trigger `Mod+Shift+r`; if the X
  connection itself was lost, rwm exits cleanly after logging the loss instead
  of busy-looping and the display/session manager ends the session.
- **Diagnostics:** run `RUST_LOG=rwm=debug rwm` (or inspect `journalctl --user`
  under systemd) and `contrib/runtime-checks.sh` inside the live session. The
  script reports zombies, resize/compositor health, RandR re-apply, memory/FD
  footprint, monitor count and resume detection without modifying the session.
- Malformed or oversized X properties, unexpected client messages and invalid
  X events are ignored or bounded; a panic in one event-loop step is logged and
  three within a minute trigger an in-place restart. Keep the log from such a
  restart when reporting a defect.

## Validation

Local validation before tagging a release:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
xvfb-run -a -s "-noreset -screen 0 800x600x24" \
  cargo test --locked --lib x_tests -- --ignored --test-threads=1
cargo build --locked --release
./contrib/smoke-test.sh ./target/release/rwm \
  ./target/release/examples/tray-client ./target/release/examples/smoke-client
./contrib/stress-test.sh ./target/release/rwm \
  ./target/release/examples/smoke-client
```

CI runs formatting, clippy, unit/property tests, the Xvfb compositor
regressions above (damage tracking, Present buffer ownership, repeated resize
and destruction-during-presentation), dependency audit, smoke and release
builds. `contrib/stress-test.sh` adds monitor/tag/drag churn, idle frame-rate
checking and resident-memory/FD growth bounds.

Live-session validation is still required for release candidates:

1. Install/upgrade the Arch package (`packaging/local` while developing,
   `packaging/release` from a tag) and verify `rwm --version`, the session
   desktop entry, PAM locker and default wallpaper lookup.
2. Exercise multi-monitor hotplug/mirroring, suspend/resume, lock/unlock, and
   at least one browser, terminal, video player, Electron/Chromium app and
   GL application (resizing, fullscreen/unredirect, popups).
3. Run `contrib/runtime-checks.sh` before and after extended daily use, and
   compare the reported RSS/open-FD values. No known release-blocking defect
   should remain; document any hardware-specific limitation in the release
   notes.

`contrib/reaper-test.sh ./target/release/rwm` checks that rwm reaps the
children it launches, inherits across exec and keeps across a restart.
`contrib/resource-check.sh 60` samples CPU, memory, descriptors and zombies of
the running session.

## Release requirements

A stable release is gated on all five requirements, each enforced by the
local validation commands above or by the named regression tests:

1. **No stale resize pixels.** Repeated resizes and moves must not leave
   torn or stale regions behind; damage tracking must be exact (regions and
   overflow/clipping bounds handled). Gated by the Xvfb regressions
   `repeated_resizes_leave_no_stale_pixels`, `damage_tracking_keeps_precise_regions_and_bounds_overflow`,
   `resizing_window_does_not_blink` and `abandoned_frame_keeps_unrelated_damage`.
2. **Correct Present buffer ownership.** A Present buffer is released only
   after Idle (the protocol guarantee), copy mode waits for Idle before
   reusing a persistent buffer, and lost Idle notifications do not freeze
   the screen. Gated by `present_complete_does_not_release_a_buffer_until_idle`,
   `copy_mode_waits_for_idle_before_reusing_persistent_buffer` and
   `lost_idle_notifications_do_not_freeze_the_screen`.
3. **No compositor deadlocks or restart loops.** A window destroyed while
   a Present is pending must not wedge the compositor, a stuck Present path
   is detected and rebuilt with back-off, and a client that never redraws
   is not held forever. Gated by
   `window_destroyed_while_present_is_pending_does_not_wedge_compositor`,
   `stuck_present_wakes_the_loop_and_requests_a_rebuild` and
   `a_client_that_never_redraws_is_not_held_forever`.
4. **Reliable suspend/resume and monitor recovery.** The event loop wakes
   at least once a second on an idle desktop, X connection loss exits
   cleanly, and monitor geometry/clock jumps are rebuilt with back-off.
   Gated by the idle/resume bound tests and `contrib/runtime-checks.sh`.
5. **No prolonged-run resource growth.** Stress rounds must stay within
   RSS and open-FD bounds, with no frames while idle and no leaked
   processes/windows. Gated by `contrib/stress-test.sh`.

Live-session hardware checks (real page flips, VSync, suspend/resume, real
multi-monitor hotplug and application compatibility) remain outside the
automated suite, as listed under Limitations.

MIT licence.
