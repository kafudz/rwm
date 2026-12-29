#!/bin/sh
# Stress rwm's compositor on a private Xvfb: drags, tag switches, virtual
# monitor changes and screen resizes. Fails on a crash, a compositor failure,
# or an idle desktop that keeps presenting frames.
# Xvfb has a single CRTC, so this cannot replace testing on real monitors.
# usage: stress-test.sh [rwm] [smoke-client] [rounds]
# exit status: 0 passed, 1 failed, 77 skipped (a tool is missing)
set -u
BIN=${1:-./target/release/rwm}
CLIENT=${2:-./target/release/examples/smoke-client}
ROUNDS=${3:-15}
for tool in Xvfb xdotool xrandr xprop; do
    command -v "$tool" >/dev/null 2>&1 || { echo "stress: $tool not found, skipping"; exit 77; }
done
[ -x "$BIN" ] && [ -x "$CLIENT" ] || { echo "stress: build rwm and the smoke-client example first"; exit 1; }

: "${USER:=$(id -un)}"
export USER NO_COLOR=1
LOG=$(mktemp)
DISPLAY_FILE=$(mktemp)
PIDS=''
cleanup() {
    # shellcheck disable=SC2086
    kill $PIDS 2>/dev/null
    wait 2>/dev/null
    cp "$LOG" "${STRESS_LOG:-/tmp/rwm-stress.log}" 2>/dev/null
    rm -f "$LOG" "$DISPLAY_FILE"
}
trap cleanup EXIT
trap 'exit 1' INT TERM
# wait_for <tenths of a second> <command...>
wait_for() {
    n=$1
    shift
    while ! "$@"; do
        n=$((n - 1))
        [ "$n" -gt 0 ] || return 1
        sleep 0.1
    done
}

# The server picks a free display number, so parallel or leftover runs cannot
# collide; -noreset keeps it from resetting when a client disconnects.
Xvfb -displayfd 3 -screen 0 1920x1080x24 -noreset >/dev/null 2>&1 3>"$DISPLAY_FILE" &
PIDS=$!
wait_for 100 test -s "$DISPLAY_FILE" || { echo "stress: FAIL: Xvfb did not start"; exit 1; }
DISPLAY=":$(cat "$DISPLAY_FILE")"
export DISPLAY
RUST_LOG=rwm=debug "$BIN" >"$LOG" 2>&1 &
WM=$!
PIDS="$WM $PIDS"
# Wait for states, not fixed delays: a slow machine must not change the result.
ready() { xprop -root _NET_SUPPORTING_WM_CHECK 2>/dev/null | grep -q 'window id'; }
wait_for 100 ready || { echo "stress: FAIL: rwm did not start"; exit 1; }
for _ in 1 2 3 4; do
    "$CLIENT" >/dev/null 2>&1 &
    PIDS="$! $PIDS"
done
managed() { [ "$(xprop -root _NET_CLIENT_LIST 2>/dev/null | grep -o '0x[0-9a-f]*' | wc -l)" -ge 4 ]; }
wait_for 100 managed || { echo "stress: FAIL: the test windows were not managed"; exit 1; }

rss_kib() { awk '/^VmRSS:/{print $2}' "/proc/$1/status" 2>/dev/null || echo 0; }
fd_count() { ls "/proc/$1/fd" 2>/dev/null | wc -l; }
RSS_START=$(rss_kib "$WM")
FDS_START=$(fd_count "$WM")

fail() {
    echo "stress: FAIL: $1"
    grep -E "WARN|ERROR|panic" "$LOG" | head -20
    exit 1
}

drag() { # button
    xdotool mousemove 400 400 keydown alt mousedown "$1"
    for p in "700 500" "1500 900" "100 100" "1900 1050" "600 300"; do
        # shellcheck disable=SC2086
        xdotool mousemove $p
        sleep 0.02
    done
    xdotool mouseup "$1" keyup alt
}

i=0
while [ "$i" -lt "$ROUNDS" ]; do
    i=$((i + 1))
    drag 1
    drag 3
    xdotool key alt+2 key alt+1
    case $((i % 3)) in
    0) # two virtual side-by-side monitors, then back to one
        xrandr --setmonitor L 960/250x1080/270+0+0 screen >/dev/null
        xrandr --setmonitor R 960/250x1080/270+960+0 none >/dev/null
        sleep 0.2
        drag 1
        xrandr --delmonitor L
        xrandr --delmonitor R
        ;;
    1) # shrink the screen and restore it, as an output change would.
       # Xvfb's root pixmap is fixed at the startup size and its only mode
       # is 1280x1024, so --off/--mode 1920x1080 cannot be restored there;
       # a combined mode+fb change is a harmless no-op on Xvfb and a real
       # output resize on hardware.
        if xrandr --output screen --mode 1280x1024 --fb 1280x1024 >/dev/null 2>&1; then
            sleep 0.2
            drag 1
            xrandr --output screen --mode 1280x1024 --fb 1920x1080 >/dev/null 2>&1 || fail "could not restore the screen"
        fi
        ;;
    esac
    sleep 0.2
    kill -0 "$WM" 2>/dev/null || fail "rwm exited in round $i"
done

sleep 3
before=$(grep -c "Present frame completed" "$LOG")
sleep 5
after=$(grep -c "Present frame completed" "$LOG")
[ "$before" -gt 0 ] || fail "no frame was ever presented"
[ $((after - before)) -le 10 ] || fail "idle desktop presented $((after - before)) frames in 5 s"
RSS_END=$(rss_kib "$WM")
FDS_END=$(fd_count "$WM")
# Generous bounds above allocator caching: catch runaway per-round growth,
# not small one-off increases from the first client/frame paths.
[ $((RSS_END - RSS_START)) -le 65536 ] || fail "resident memory grew $((RSS_END - RSS_START)) KiB over $ROUNDS rounds"
[ $((FDS_END - FDS_START)) -le 8 ] || fail "open file descriptors grew from $FDS_START to $FDS_END"
grep -qE "compositor stopped|panic" "$LOG" && fail "compositor failure in log"
echo "stress: OK ($ROUNDS rounds, $after frames, $((after - before)) while idle, RSS ${RSS_START}->${RSS_END} KiB, fds ${FDS_START}->${FDS_END})"
