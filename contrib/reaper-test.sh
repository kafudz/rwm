#!/bin/sh
# Check that rwm reaps its own children. Every child here is started by rwm
# itself, or handed to it across exec, never by this shell's job control, so a
# zombie can only mean rwm failed to reap it. Runs on a private Xvfb and does
# not touch the live session, its volume or its brightness.
# usage: reaper-test.sh [rwm] [launches]
# exit status: 0 passed, 1 failed, 77 skipped (a tool is missing)
set -u
BIN=${1:-./target/release/rwm}
COUNT=${2:-20}
for tool in Xvfb xdotool xprop; do
    command -v "$tool" >/dev/null 2>&1 || { echo "reaper: $tool not found, skipping"; exit 77; }
done
[ -x "$BIN" ] || { echo "reaper: $BIN is not executable"; exit 1; }
BIN=$(readlink -f "$BIN")

DIR=$(mktemp -d)
XPID='' WM=''
cleanup() {
    [ -s "$DIR/calls" ] && while read -r p _; do kill "$p" 2>/dev/null; done <"$DIR/calls"
    [ -n "$WM" ] && kill "$WM" 2>/dev/null
    [ -n "$XPID" ] && kill "$XPID" 2>/dev/null
    wait 2>/dev/null
    cp "$DIR/log" "${REAPER_LOG:-/tmp/rwm-reaper.log}" 2>/dev/null
    rm -rf "$DIR"
}
trap cleanup EXIT
trap 'exit 1' INT TERM
fail() {
    echo "reaper: FAIL: $1"
    grep -E "WARN|ERROR|panic" "$DIR/log" 2>/dev/null | head -20
    exit 1
}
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
state() { awk '{sub(/^.*\) /, ""); print $1}' "/proc/$1/stat" 2>/dev/null; }
gone() { [ ! -e "/proc/$1" ]; }
zombie() { [ "$(state "$1")" = Z ]; }

# 0. The detector must be able to see a zombie at all.
sh -c 'sleep 0.1 & echo $! >"$1"; exec sleep 5' sh "$DIR/z" &
holder=$!
wait_for 20 test -s "$DIR/z" || fail "self-test child did not start"
wait_for 20 zombie "$(cat "$DIR/z")" || fail "self-test could not observe a zombie"
kill "$holder"
wait "$holder" 2>/dev/null

# Stand-ins for the programs behind the volume keys. Only the key actions are
# recorded; rwm's own status queries are not.
cat >"$DIR/pactl" <<EOF
#!/bin/sh
case "\$1" in
set-*)
    echo "\$\$ \$PPID" >>"$DIR/calls"
    [ -e "$DIR/slow" ] && exec sleep 60
    ;;
esac
exit 0
EOF
chmod +x "$DIR/pactl"
: >"$DIR/calls"

Xvfb -displayfd 3 -screen 0 800x600x24 -noreset >/dev/null 2>&1 3>"$DIR/display" &
XPID=$!
wait_for 100 test -s "$DIR/display" || fail "Xvfb did not start"
export DISPLAY=":$(cat "$DIR/display")" NO_COLOR=1 USER="${USER:-$(id -un)}"

# 1. rwm inherits a running child across exec and must still reap it.
PATH="$DIR:$PATH" RUST_LOG=rwm=debug \
    sh -c 'sleep 3 & echo $! >"$1"; exec "$2"' sh "$DIR/inherited" "$BIN" >"$DIR/log" 2>&1 &
WM=$!
ready() { xprop -root _NET_SUPPORTING_WM_CHECK 2>/dev/null | grep -q 'window id'; }
wait_for 100 ready || fail "rwm did not start"
child=$(cat "$DIR/inherited")
wait_for 80 gone "$child" || fail "inherited child $child left in state $(state "$child")"
echo "reaper: inherited child reaped"

# 2. Children rwm launches itself.
calls() { [ "$(wc -l <"$DIR/calls")" -ge "$1" ]; }
i=0
while [ "$i" -lt "$COUNT" ]; do
    i=$((i + 1))
    xdotool key XF86AudioRaiseVolume
    wait_for 50 calls "$i" || fail "rwm did not launch child $i"
done
while read -r pid parent; do
    [ "$parent" = "$WM" ] || fail "child $pid was not launched by rwm"
    wait_for 30 gone "$pid" || fail "launched child $pid left in state $(state "$pid")"
done <"$DIR/calls"
echo "reaper: $COUNT launched children reaped"

# 3. A child that outlives an in-place restart.
: >"$DIR/slow"
: >"$DIR/calls"
xdotool key XF86AudioRaiseVolume
wait_for 50 calls 1 || fail "rwm did not launch the long-running child"
read -r pid parent <"$DIR/calls"
[ "$parent" = "$WM" ] || fail "child $pid was not launched by rwm"
starts() { grep -c "built-in compositor enabled" "$DIR/log"; }
before=$(starts)
xdotool key alt+shift+r
restarted() { [ "$(starts)" -gt "$before" ] && ready; }
wait_for 100 restarted || fail "rwm did not restart"
[ -e "/proc/$pid" ] || fail "child $pid did not survive the restart"
kill "$pid"
wait_for 30 gone "$pid" || fail "child $pid left in state $(state "$pid") after restart"
echo "reaper: child reaped after restart"
echo "reaper: OK"
