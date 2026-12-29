#!/bin/sh
# Manual runtime checks for rwm on a live X session (run from a terminal
# inside it). Nothing here is destructive; it reports PASS/FAIL per check.
# Needs: xdotool, xprop, Xvfb, xrandr, journalctl (or set RWM_LOG to a log file).
set -u
fail=0
pass() { printf 'PASS  %s\n' "$1"; }
bad()  { printf 'FAIL  %s\n' "$1"; fail=1; }
log() { if [ -n "${RWM_LOG:-}" ]; then cat "$RWM_LOG"; else journalctl --user -b --no-pager 2>/dev/null; fi; }

pid=$(pgrep -x rwm | head -n1)
[ -n "$pid" ] && pass "rwm running (pid $pid)" || { bad "rwm not running"; exit 1; }

# 1. child reaping. A shell started here is not a child of rwm, so it proves
#    nothing. reaper-test.sh has the running binary launch, inherit and reap
#    its own children on a private Xvfb; then look for zombies in this session.
"$(dirname "$0")/reaper-test.sh" "/proc/$pid/exe"
case $? in
0) pass "rwm reaps the children it launches and inherits" ;;
77) printf 'SKIP  child reaper test (install Xvfb, xdotool and xprop)\n' ;;
*) bad "child reaper test failed" ;;
esac
z=$(ps -o stat= --ppid "$pid" | grep -c '^Z')
[ "$z" -eq 0 ] && pass "no zombie children in this session" || bad "$z zombie children of rwm"

# 2. resize: drag-resize the active window with the keyboard-free xdotool path
#    and confirm the compositor did not disable itself.
if command -v xdotool >/dev/null 2>&1; then
    w=$(xdotool getactivewindow 2>/dev/null)
    if [ -n "$w" ]; then
        for s in 600 900 700 1000 640; do xdotool windowsize "$w" "$s" "$s"; sleep 0.1; done
        pass "resized active window five times (look for border trails)"
    fi
fi
log | tail -n 300 | grep -q "compositor stopped" \
    && bad "compositor stopped during the checks (see log)" \
    || pass "compositor still running"

# 3. RandR: re-apply the current mode, which fires a screen-change event.
if command -v xrandr >/dev/null 2>&1; then
    out=$(xrandr --query | awk '/ connected/{print $1; exit}')
    if [ -n "$out" ]; then
        xrandr --output "$out" --auto && sleep 1 && pass "RandR re-apply on $out"
    fi
fi

# 4. Resource footprint: report current RSS and open descriptors. Compare
#    before/after a long session; sustained growth indicates a leak.
rss=$(awk '/^VmRSS:/{print $2}' "/proc/$pid/status" 2>/dev/null)
fds=$(ls "/proc/$pid/fd" 2>/dev/null | wc -l)
printf 'INFO  rwm footprint: RSS %s KiB, open fds %s\n' "${rss:-?}" "$fds"

# 5. Multi-monitor inventory, if RandR is present.
if command -v xrandr >/dev/null 2>&1; then
    monitors=$(xrandr --listmonitors 2>/dev/null | awk 'NR==1{print $2}')
    [ -n "$monitors" ] && printf 'INFO  active monitors: %s\n' "$monitors"
    if [ "${monitors:-0}" -gt 1 ] 2>/dev/null; then
        pass "multi-monitor layout active; verify one bar per monitor and hotplug"
    fi
fi

# 6. suspend: manual. Suspend, wake, then re-run this script; the log must
#    contain 'system resume detected' and no 'compositor stopped' afterwards.
log | grep -q "system resume detected" \
    && pass "a resume was detected earlier this boot" \
    || printf 'INFO  no suspend/resume seen yet this boot; suspend and re-run\n'

exit "$fail"
