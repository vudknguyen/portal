#!/bin/sh
# Time the hot paths: create from the warm pool, exec, and one-shot run.
# Usage: scripts/bench.sh [rounds]
cd "$(dirname "$0")/.."
P=target/release/portal
n="${1:-20}"
ms() { python3 -c 'import time; print(time.time() * 1000)'; }
summary() { sort -n | awk '{ v[NR] = $1 } END { printf "p50 %.1f ms  max %.1f ms  (n=%d)\n", v[int((NR + 1) / 2)], v[NR], NR }'; }

$P ls > /dev/null # make sure portald is up
sleep 1           # and has had time to warm the pool

echo "create, daemon-side (pool hit expected):"
for i in $(seq "$n"); do
  out=$(PORTAL_VERBOSE=1 $P create 2>&1)
  id=$(echo "$out" | head -1)
  echo "$out" | sed -n 's/^create: \([0-9.]*\) ms, pooled: true$/\1/p'
  $P destroy "$id"
  sleep 0.6 # let the pool refill
done > /tmp/portal-bench.txt
summary < /tmp/portal-bench.txt
echo "  pool hits: $(wc -l < /tmp/portal-bench.txt | tr -d ' ')/$n"

id=$($P create)
echo "exec 'true', CLI process included:"
for i in $(seq "$n"); do a=$(ms); $P exec "$id" true; b=$(ms); echo "$b - $a" | bc -l; done | summary
$P destroy "$id"
sleep 0.6

echo "one-shot run (create + exec + destroy), CLI process included:"
for i in $(seq "$n"); do a=$(ms); $P run true; b=$(ms); echo "$b - $a" | bc -l; sleep 0.6; done | summary

echo "memory (RSS):"
ps -axo rss=,command= | awk '/portal (daemon|runner)/ && !/awk/ { printf "  %6.1f MB  %s %s\n", $1 / 1024, $2, $3 }'
