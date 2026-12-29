#!/bin/sh
# Sample the running rwm: CPU time, memory, open descriptors and zombies.
# Run it on real hardware with the desktop left idle, or for hours of normal
# use, including a suspend. usage: resource-check.sh [minutes] [pid]
set -u
minutes=${1:-10}
pid=${2:-$(pgrep -o -x rwm)}
[ -r "/proc/$pid/stat" ] || { echo "resource-check: rwm is not running" >&2; exit 1; }
hz=$(getconf CLK_TCK)
ticks() { awk '{sub(/^.*\) /, ""); print $12 + $13}' "/proc/$pid/stat"; }
sample() {
    rss=$(awk '/^VmRSS/ {print $2}' "/proc/$pid/status")
    fds=$(ls "/proc/$pid/fd" | wc -l)
    zombies=$(ps -o stat= --ppid "$pid" | grep -c '^Z')
}
sample
first_rss=$rss first_fds=$fds
start=$(ticks)
previous=$start
i=0
printf 'minute  cpu%%   rss_kib  fds  zombies\n'
while [ "$i" -lt "$minutes" ]; do
    sleep 60
    i=$((i + 1))
    [ -r "/proc/$pid/stat" ] || { echo "resource-check: rwm exited" >&2; exit 1; }
    now=$(ticks)
    sample
    awk -v m="$i" -v d=$((now - previous)) -v hz="$hz" -v r="$rss" -v f="$fds" -v z="$zombies" \
        'BEGIN { printf "%6d  %5.2f  %8d  %3d  %7d\n", m, d * 100 / hz / 60, r, f, z }'
    previous=$now
done
awk -v d=$((previous - start)) -v hz="$hz" -v s=$((minutes * 60)) -v r=$((rss - first_rss)) -v f=$((fds - first_fds)) \
    'BEGIN { printf "total: %.2f%% CPU, RSS %+d KiB, descriptors %+d\n", d * 100 / hz / s, r, f }'
