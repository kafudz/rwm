#!/bin/sh
# Headless smoke test: boot rwm on a private Xvfb display, exercise the
# bar, menu, calendar and workspace cycling, spawn a client if a terminal
# is available, then quit cleanly. Skips (exit 0) when Xvfb/xdotool or the
# binary are unavailable so minimal images stay green.
set -u

BIN=${1:-./target/release/rwm}
# Optional second argument: the tray-dock test client (examples/tray-client).
TRAY_CLIENT=${2:-}
# Optional third argument: fallback managed-window client
# (examples/smoke-client) used when no terminal is available.
SMOKE_CLIENT=${3:-}
if ! command -v Xvfb >/dev/null 2>&1; then
    echo "smoke: Xvfb not found, skipping"
    exit 0
fi
if ! command -v xdotool >/dev/null 2>&1; then
    echo "smoke: xdotool not found, skipping"
    exit 0
fi
if [ ! -x "$BIN" ]; then
    echo "smoke: $BIN not built, skipping"
    exit 0
fi

export DISPLAY=:98
# Containers often lack USER; the locker (and other tools) rely on it.
: "${USER:=$(id -un)}"
export USER
rm -f /tmp/.X98-lock
Xvfb "$DISPLAY" -screen 0 1280x800x24 >/tmp/smoke-xvfb.log 2>&1 &
XVFB_PID=$!
WM_PID=""
CLIENT_PID=""
TRAY_PID=""
LOCK_PID=""
cleanup() {
    [ -n "$LOCK_PID" ] && kill "$LOCK_PID" 2>/dev/null
    [ -n "$TRAY_PID" ] && kill "$TRAY_PID" 2>/dev/null
    [ -n "$CLIENT_PID" ] && kill "$CLIENT_PID" 2>/dev/null
    [ -n "$WM_PID" ] && kill "$WM_PID" 2>/dev/null
    kill "$XVFB_PID" 2>/dev/null
    wait "$XVFB_PID" 2>/dev/null
    return 0
}
trap cleanup EXIT INT TERM

fail() {
    echo "smoke: FAIL: $1"
    echo "--- smoke-wm log:"; cat /tmp/smoke-wm.log 2>/dev/null | head -20
    echo "--- smoke-xvfb log:"; cat /tmp/smoke-xvfb.log 2>/dev/null | head -10
    exit 1
}

sleep 1
"$BIN" >/tmp/smoke-wm.log 2>&1 &
WM_PID=$!
sleep 2
kill -0 "$WM_PID" 2>/dev/null || fail "WM exited during startup (see /tmp/smoke-wm.log)"

win() {
    xdotool search --name "^$1\$" 2>/dev/null | head -n1
}

# Bar window exists (full-width strip at the top of the tree).
xwininfo -root -tree 2>/dev/null | grep -q '1280x' || fail "bar window missing"

# RandR is queryable and the WM survives it (full hotplug paths are unit
# tested; a mode change against Xvfb's fixed screen is not reliable here).
if command -v xrandr >/dev/null 2>&1; then
    xrandr >/dev/null 2>&1 || true
    kill -0 "$WM_PID" 2>/dev/null || fail "WM died after RandR query"
fi

# Menu opens on Mod+P and closes on Escape.
xdotool key --clearmodifiers alt+p
sleep 2
[ -n "$(win 'rwm menu')" ] || fail "menu did not open"
xdotool key Escape
sleep 1
[ -z "$(win 'rwm menu')" ] || fail "menu did not close"

# Calendar opens on clock click (centre of the bar) and closes on Escape.
xdotool mousemove --sync 640 18
xdotool click 1
sleep 3
[ -n "$(win 'rwm calendar')" ] || fail "calendar did not open"
xdotool key Escape
sleep 1

# Workspace cycling neither crashes nor hangs the WM.
xdotool key --clearmodifiers alt+Tab
sleep 0.5
xdotool key --clearmodifiers alt+shift+Tab
sleep 0.5
kill -0 "$WM_PID" 2>/dev/null || fail "WM died during workspace cycling"

# A managed client appears and can be closed. Prefer a real terminal
# (vexterm, then xterm — xterm hangs silently in bare containers);
# otherwise fall back to the built-in smoke-client helper, which maps
# a plain named window with no font/pty dependencies.
SMOKE_CLIENT_BIN=""
SMOKE_CLIENT_ARGS=""
if command -v vexterm >/dev/null 2>&1; then
    SMOKE_CLIENT_BIN=$(command -v vexterm)
    SMOKE_CLIENT_ARGS="-T smokewin -e sleep 15"
elif command -v xterm >/dev/null 2>&1; then
    SMOKE_CLIENT_BIN=$(command -v xterm)
    SMOKE_CLIENT_ARGS="-T smokewin -e sleep 15"
elif [ -n "${SMOKE_CLIENT:-}" ] && [ -x "$SMOKE_CLIENT" ]; then
    SMOKE_CLIENT_BIN=$SMOKE_CLIENT
fi
if [ -n "$SMOKE_CLIENT_BIN" ]; then
    # shellcheck disable=SC2086
    "$SMOKE_CLIENT_BIN" $SMOKE_CLIENT_ARGS >/tmp/smoke-client.log 2>&1 &
    CLIENT_PID=$!
    # Poll instead of a fixed sleep: cold containers map windows slowly.
    tries=0
    while [ -z "$(win 'smokewin')" ] && [ $tries -lt 20 ]; do
        sleep 0.5
        tries=$((tries + 1))
    done
    if [ -z "$(win 'smokewin')" ]; then
        echo "--- smoke-client log:"; cat /tmp/smoke-client.log 2>/dev/null | head -10
        fail "client window did not appear"
    fi
    # Click-to-focus: clicking the client must make it the active window.
    SMOKEWIN=$(win 'smokewin')
    GEOM=$(xdotool getwindowgeometry "$SMOKEWIN" 2>/dev/null)
    GX=$(printf '%s' "$GEOM" | sed -n 's/.*Position: \([0-9-]*\),.*/\1/p')
    GY=$(printf '%s' "$GEOM" | sed -n 's/.*Position: [0-9-]*,\([0-9-]*\).*/\1/p')
    GSIZE=$(printf '%s' "$GEOM" | sed -n 's/.*Geometry: \([0-9]*\)x\([0-9]*\).*/\1 \2/p')
    GW=$(printf '%s' "$GSIZE" | cut -d' ' -f1)
    GH=$(printf '%s' "$GSIZE" | cut -d' ' -f2)
    if [ -n "$GX" ] && [ -n "$GY" ] && [ -n "$GW" ] && [ -n "$GH" ]; then
        xdotool mousemove --sync $((GX + GW / 2)) $((GY + GH / 2)) click 1
        sleep 1
        ACTIVE=$(xprop -root _NET_ACTIVE_WINDOW 2>/dev/null | sed 's/.*# //')
        [ "$ACTIVE" = "$(printf '0x%x' "$SMOKEWIN")" ] || fail "click did not focus smokewin (active=$ACTIVE)"
    fi
    # Keyboard focus cycling neither crashes nor hangs the WM.
    xdotool key --clearmodifiers alt+j
    sleep 0.5
    xdotool key --clearmodifiers alt+k
    sleep 0.5
    kill -0 "$WM_PID" 2>/dev/null || fail "WM died during keyboard focus cycling"
    xdotool windowclose "$(win 'smokewin')" 2>/dev/null || true
    sleep 1
    CLIENT_PID=""
fi

# System tray: dock a fake icon, check the tray window sizes up with the
# icon inside it, then undock by killing the client.
if [ -n "$TRAY_CLIENT" ] && [ -x "$TRAY_CLIENT" ]; then
    TRAY_CLIENT_SIZE=1 "$TRAY_CLIENT" >/tmp/smoke-tray.log 2>&1 &
    TRAY_PID=$!
    sleep 2
    kill -0 "$TRAY_PID" 2>/dev/null || fail "tray client exited early (see /tmp/smoke-tray.log)"
    TRAY_OWNER=$(sed -n 's/.*TRAY_OWNER=\(0x[0-9a-fA-F]*\).*/\1/p' /tmp/smoke-tray.log | head -n1)
    ICON=$(sed -n 's/.*ICON=\(0x[0-9a-fA-F]*\).*/\1/p' /tmp/smoke-tray.log | head -n1)
    [ -n "$TRAY_OWNER" ] && [ -n "$ICON" ] || fail "tray client did not report window ids"
    TRAY_GEOM=$(xwininfo -id "$TRAY_OWNER" 2>/dev/null)
    TRAY_W=$(printf '%s' "$TRAY_GEOM" | sed -n 's/.*Width: \([0-9]*\).*/\1/p')
    TRAY_H=$(printf '%s' "$TRAY_GEOM" | sed -n 's/.*Height: \([0-9]*\).*/\1/p')
    [ "${TRAY_W:-0}" -gt 1 ] 2>/dev/null || fail "tray window has no width after dock (w=$TRAY_W)"
    [ "${TRAY_H:-0}" -ge 16 ] 2>/dev/null || fail "tray window height implausible (h=$TRAY_H)"
    xwininfo -root -tree 2>/dev/null | grep -qF "$ICON (" || fail "tray icon missing from window tree after dock"
    kill "$TRAY_PID" 2>/dev/null
    TRAY_PID=""
    sleep 2
    kill -0 "$WM_PID" 2>/dev/null || fail "WM died after tray icon exit"
fi

# Native locker: grabs input and shows its prompt, accepts typed input.
# With RWM_SMOKE_LOCK_USER/PASSWORD set (CI creates a throwaway user),
# exercise a real unlock: the locker verifies the user it runs as, so
# it must run as that user (runuser), never as root. Type the known
# password, press Enter, and require the locker process to exit.
# Without them, never submit: a wrong password would burn a
# pam_faillock strike on machines where this script runs against the
# developer's real account (CI containers are disposable, laptops
# aren't). The PAM accept/reject path is also covered by the opt-in
# unit tests in src/locker.rs.
LOCK_USER=${RWM_SMOKE_LOCK_USER:-}
LOCK_PASSWORD=${RWM_SMOKE_LOCK_PASSWORD:-}
if [ -n "$LOCK_PASSWORD" ]; then
    [ -n "$LOCK_USER" ] || fail "RWM_SMOKE_LOCK_USER must be set with RWM_SMOKE_LOCK_PASSWORD"
    runuser -u "$LOCK_USER" -- env DISPLAY="$DISPLAY" "$BIN" --lock >/tmp/smoke-lock.log 2>&1 &
else
    "$BIN" --lock >/tmp/smoke-lock.log 2>&1 &
fi
LOCK_PID=$!
sleep 2
kill -0 "$LOCK_PID" 2>/dev/null || fail "native locker exited at startup (see /tmp/smoke-lock.log)"
if [ -n "$LOCK_PASSWORD" ]; then
    xdotool type --delay 50 "$LOCK_PASSWORD"
    sleep 0.5
    xdotool key Return
    sleep 4
    if kill -0 "$LOCK_PID" 2>/dev/null; then
        fail "native locker did not unlock with the correct password (see /tmp/smoke-lock.log)"
    fi
    LOCK_PID=""
else
    xdotool type --delay 50 'wrongpass'
    sleep 1
    kill -0 "$LOCK_PID" 2>/dev/null || fail "native locker exited while typing"
    kill "$LOCK_PID" 2>/dev/null
    LOCK_PID=""
fi
sleep 1
kill -0 "$WM_PID" 2>/dev/null || fail "WM died after locker test"

# Clean quit via the configured binding.
xdotool key --clearmodifiers alt+shift+q
wait "$WM_PID"
rc=$?
WM_PID=""
[ "$rc" -eq 0 ] || fail "WM exited with rc=$rc, expected 0"

echo "smoke: OK"
