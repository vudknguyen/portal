#!/bin/sh
# End-to-end smoke test against a signed release build and the minimal image.
# Usage: scripts/smoke.sh   (run scripts/mk-guest-assets.sh first)
cd "$(dirname "$0")/.."
. scripts/test-home.sh
P=target/release/portal
fails=0
check() { # check <name> <expected> <actual>
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected '$2', got '$3'"; fails=$((fails + 1)); fi
}

id=$($P create)
check "create returns an id" 8 "${#id}"
check "ls shows it running" 1 "$($P ls | grep -c "$id.*running")"

check "stdout" "hi" "$($P exec "$id" echo hi)"
check "stderr" "oops" "$($P exec "$id" -- sh -c 'echo oops >&2' 2>&1 >/dev/null)"
$P exec "$id" -- sh -c 'exit 7'; check "exit code" 7 $?
check "busybox and applets installed" 306 "$($P exec "$id" -- sh -c 'ls /bin | wc -l' | tr -d ' ')"
$P exec "$id" -- sh -c 'echo state > /tmp/f'
check "state persists between execs" "state" "$($P exec "$id" cat /tmp/f)"
check "stdin with -i" "PIPED" "$(echo piped | $P exec -i "$id" tr a-z A-Z)"
check "no stdin without -i" 0 "$(echo piped | $P exec "$id" wc -c | tr -d ' ')"
check "env and cwd" "bar /tmp" "$($P exec -e FOO=bar -w /tmp "$id" -- sh -c 'echo $FOO $PWD')"
check "runs as root in /root" "0 /root" "$($P exec "$id" -- sh -c 'echo $(id -u) $PWD')"

$P exec --timeout 1 "$id" sleep 30 2>/dev/null; check "timeout exit code" 125 $?
sleep 0.2
check "timed-out command was killed" 0 "$($P exec "$id" -- sh -c 'ps | grep -c "[s]leep 30"')"
$P exec "$id" nosuchcmd 2>/dev/null; check "missing command" 125 $?
check "5 MB binary stdout intact" "$(head -c 5000000 /dev/zero | md5 -q)" \
  "$($P exec "$id" head -c 5000000 /dev/zero | md5 -q)"
check "5 MB binary stdin intact" "$(head -c 5000000 /dev/urandom | tee /tmp/portal-smoke.bin | md5 -q)" \
  "$($P exec -i "$id" md5sum < /tmp/portal-smoke.bin | cut -d' ' -f1)"
check "loopback only, and it is up" "lo" "$($P exec "$id" ls /sys/class/net | tr '\n' ' ' | sed 's/ $//')"
check "orphans are reaped" 0 "$($P exec "$id" -- sh -c '(sleep 0.1 &) ; sleep 0.3; ps | grep -c " [Z] "')"

check "loopback works" 1 "$($P exec "$id" -- sh -c 'ping -c 1 -W 1 127.0.0.1 >/dev/null 2>&1 && echo 1')"
$P exec "$id" -- sh -c '(while true; do echo tcp-ok | nc -l -p 9000; done >/dev/null 2>&1 &)'
$P forward "$id" 19000 9000
check "localhost port forward" "tcp-ok" "$(nc -w 2 127.0.0.1 19000 </dev/null)"
$P forward "$id" 19000 9000 2>/dev/null; check "a taken host port is refused" 125 $?
share=$(mktemp -d); mkdir "$share/rw" "$share/ro"; echo from-host > "$share/rw/a.txt"; echo ref > "$share/ro/b.txt"
m=$($P create --mount "$share/rw:/work" --mount "$share/ro:/ref:ro")
check "shared folder is readable" "from-host ref" "$($P exec "$m" -- sh -c 'echo $(cat /work/a.txt) $(cat /ref/b.txt)')"
$P exec "$m" -- sh -c 'echo from-guest > /work/c.txt'
check "guest writes reach the host" "from-guest" "$(cat "$share/rw/c.txt")"
$P exec "$m" -- sh -c 'echo x > /ref/nope' 2>/dev/null; check "read-only share rejects writes" 1 $?
check "read-only share left untouched" 1 "$(ls "$share/ro" | wc -l | tr -d ' ')"
$P destroy "$m"
$P create --mount /nonexistent:/x 2>/dev/null; check "mount of a missing folder is refused" 125 $?

$P cp /tmp/portal-smoke.bin "$id:/data/in/blob.bin"
$P cp "$id:/data/in/blob.bin" /tmp/portal-smoke.out
check "cp round trip" "$(md5 -q /tmp/portal-smoke.bin)" "$(md5 -q /tmp/portal-smoke.out)"
$P cp "$id:/nope" /tmp/portal-smoke.out 2>/dev/null; check "cp of a missing file fails" 125 $?

$P destroy "$id"
check "forward closes with its sandbox" "" "$(nc -w 1 127.0.0.1 19000 </dev/null 2>/dev/null)"
check "destroyed sandbox is gone" 0 "$($P ls | grep -c "$id")"
$P exec "$id" true 2>/dev/null; check "exec after destroy fails" 125 $?
check "one-shot run" "one-shot" "$($P run echo one-shot)"

echo
[ "$fails" = 0 ] && echo "all passed" || echo "$fails failed"
exit "$fails"
