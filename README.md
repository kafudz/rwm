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
scans them; a Nerd Font such as JetBrainsMono Nerd Font is recommended for
the bar icons). There is no Xlib/libX11 dependency — the X protocol is
pure Rust via `x11rb`. Building needs `cargo`/`rustc` plus `clang` and
the libpam headers for the locker's PAM bindings (see Build below).

Everything below is optional. A missing tool only disables its own
feature (a popup section or status icon); the window manager keeps
running. Program names are `Config` fields in `src/config.rs` (`nmcli_cmd`,
`pactl_cmd`, …), so wrappers or alternatives can be substituted there:

- `xterm` — default terminal (`Mod+Return`, scratchpad, `Terminal=true` apps; install `xterm` from Arch extra)
- `vexterm` — optional fallback terminal used automatically when `xterm` is not installed (same `-T`/`-e` interface)
- `nmcli` (NetworkManager) — Wi-Fi/ethernet status and network popup;
  `nm-connection-editor` for the connection editor button
- `pactl` (PipeWire/PulseAudio) — volume display and keys
- `brightnessctl` — brightness keys and the system popup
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
- **Volume** (click the volume icon or its percentage): output device and
  volume controls.
- **System** (click the battery icon or its percentage): brightness and
  battery state.
- **Power** (click the right-edge power button): lock, log out, reboot, and
  shut down.

## Configure

There is deliberately no runtime configuration file (no `config.toml`):
configuration is compile-time only. Edit `src/config.rs`, rebuild with
`cargo build --release`, reinstall, and restart (`Mod+Shift+r` restarts
in place). Keybindings, colours, fonts, rules and layouts all live there,
as do the external tool program names listed above. `Mod` is `Alt`; `Mod+Return` opens `xterm` when installed, or the optional `vexterm` fallback when only that is available (both are also used for `.desktop` entries with `Terminal=true`), `Mod+p` opens the menu, and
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

MIT licence.
