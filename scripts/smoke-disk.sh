#!/bin/sh
# End-to-end checks for disk images, fork, snapshot and NAT networking.
# Needs the alpine image: scripts/mk-image.sh alpine
cd "$(dirname "$0")/.."
P=target/release/portal
fails=0
check() { # check <name> <expected> <actual>
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected '$2', got '$3'"; fails=$((fails + 1)); fi
}

a=$($P create --image alpine)
check "root is the ext4 disk" "/dev/vda ext4" "$($P exec "$a" -- sh -c 'mount | grep " / "' | cut -d' ' -f1,5)"
check "alpine userland" "1" "$($P exec "$a" -- sh -c 'test -x /sbin/apk && grep -c . /etc/alpine-release')"
check "no network by default" "lo" "$($P exec "$a" ls /sys/class/net | tr '\n' ' ' | sed 's/ $//')"
host=$(date +%s); guest=$($P exec "$a" date +%s)
check "guest clock within 2 s of host" 1 "$([ $((guest - host)) -ge -2 ] && [ $((guest - host)) -le 2 ] && echo 1)"

# Fork: files carry over, then the two diverge.
$P exec "$a" -- sh -c 'head -c 20000000 /dev/urandom > /root/blob; echo base > /root/note; (sleep 300 &)'
sum=$($P exec "$a" md5sum /root/blob | cut -d' ' -f1)
b=$($P fork "$a")
check "fork has the parent's files" "$sum base" "$($P exec "$b" -- sh -c 'echo $(md5sum /root/blob | cut -d" " -f1) $(cat /root/note)')"
check "fork does not carry processes" 0 "$($P exec "$b" -- sh -c 'ps | grep -c "[s]leep 300"')"
check "parent keeps running through a fork" 1 "$($P exec "$a" -- sh -c 'ps | grep -c "[s]leep 300"')"
$P exec "$b" -- sh -c 'echo forked > /root/note'
$P exec "$a" -- sh -c 'echo parent > /root/note'
check "fork and parent diverge" "parent forked" "$($P exec "$a" cat /root/note) $($P exec "$b" cat /root/note)"
check "parent filesystem still writable" 0 "$($P exec "$a" -- sh -c 'touch /root/after-fork; echo $?')"

# Snapshot: becomes an image new sandboxes start from.
snap="smoke-$$"
$P snapshot "$b" "$snap"
check "snapshot is listed as an image" 1 "$($P images | grep -c "^$snap ")"
c=$($P create --image "$snap")
check "sandbox from snapshot has its files" "$sum forked" "$($P exec "$c" -- sh -c 'echo $(md5sum /root/blob | cut -d" " -f1) $(cat /root/note)')"
$P snapshot "$a" "$snap" 2>/dev/null; check "snapshot will not overwrite an image" 125 $?
m=$($P create); $P fork "$m" 2>/dev/null; check "fork of a memory-only sandbox is refused" 125 $?

# Fresh sandboxes never see another sandbox's writes.
d=$($P create --image alpine)
check "fresh sandbox is clean" 0 "$($P exec "$d" -- sh -c 'ls /root | wc -l' | tr -d ' ')"

# Network on request.
n=$($P create --image alpine --net nat)
check "nat sandbox has an address" 1 "$($P exec "$n" -- sh -c 'ip -4 addr show eth0 | grep -c "inet "')"
check "nat sandbox resolves and fetches" 1 "$($P exec --timeout 30 "$n" -- sh -c 'wget -q -O - http://dl-cdn.alpinelinux.org/alpine/v3.23/main/aarch64/APKINDEX.tar.gz | wc -c | awk "{ print (\$1 > 100000) }"')"
$P create --net bogus 2>/dev/null; check "unknown network mode is refused" 125 $?

for id in "$a" "$b" "$c" "$d" "$m" "$n"; do $P destroy "$id"; done
check "disk clones are deleted with their sandboxes" 0 "$(ls "${PORTAL_HOME:-$HOME/.portal}/run" | grep -c -E "^($a|$b|$c|$d|$n)\.disk$")"
$P rmi "$snap"
check "removed image is gone" 0 "$($P images | grep -c "^$snap ")"
$P rmi minimal 2>/dev/null; check "the stock image cannot be removed" 125 $?
echo
[ "$fails" = 0 ] && echo "all passed" || echo "$fails failed"
exit "$fails"
