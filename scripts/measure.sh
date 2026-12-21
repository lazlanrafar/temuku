#!/bin/sh
# Measures what Temuku itself costs on a server: RAM and CPU of the agent, the deployer and the hub container.
# Run it on the server, as root. SECONDS_TO_AVERAGE=60 sets how long the CPU is averaged. It only reads.
# Deploy time and failed requests during a deploy: ONLY=load scripts/test-deployer.sh.
set -eu
secs=${SECONDS_TO_AVERAGE:-60}
tick=$(getconf CLK_TCK)

ticks() { awk '{print $14 + $15}' "/proc/$1/stat"; }
rss() { awk '/^VmRSS/ {printf "%.1f MB", $2 / 1024}' "/proc/$1/status"; }

pids=""
for name in temuku-agent temuku-deployer temuku-hub; do
	pid=$(pgrep -x "$name" | head -n 1 || true)
	[ -n "$pid" ] && pids="$pids $name:$pid:$(ticks "$pid")"
done
[ -n "$pids" ] || { echo "no Temuku process runs here" >&2; exit 1; }
sleep "$secs"
for entry in $pids; do
	name=${entry%%:*}; rest=${entry#*:}; pid=${rest%%:*}; before=${rest#*:}
	[ -r "/proc/$pid/stat" ] || { echo "$name ended meanwhile"; continue; }
	cpu=$(awk -v a="$before" -v b="$(ticks "$pid")" -v t="$tick" -v s="$secs" 'BEGIN {printf "%.2f", (b - a) / t / s * 100}')
	echo "$name: $(rss "$pid") RAM, $cpu% of one core over $secs s"
done
