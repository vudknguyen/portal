#!/bin/sh
# Containers keep running when the daemon goes away without warning, and the
# next daemon takes them over: their VMs, logs, networks, published ports,
# shared volumes and health checks. Needs the `docker` image and internet
# access for the first pull. Only DOCKER_HOST for this script is changed;
# your Docker contexts are not.
cd "$(dirname "$0")/.."
. scripts/test-home.sh
P="$PWD/target/release/portal"
home="${PORTAL_HOME:-$HOME/.portal}"
fails=0
check() { # check <name> <expected> <actual>
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected '$2', got '$3'"; fails=$((fails + 1)); fi
}
img=busybox:1.37
state() { docker inspect "$1" --format '{{.State.Status}} {{.State.ExitCode}}' 2>/dev/null; }
started() { docker inspect "$1" --format '{{.State.StartedAt}}' 2>/dev/null | cut -c1-19; }
# This home's runners and pipes only: their arguments name it.
count() { pgrep -f "$P $1 .*$home(/| |\$)" | wc -l | tr -d ' '; }
sandbox() { sed 's/.*"Sandbox":"\([^"]*\)".*/\1/' "$home/containers/$(docker inspect "$1" --format '{{.Id}}')/config.json"; }
# This home's daemon only: another (the usual one) may be running.
die() { pkill -9 -f "$P daemon home=$home( |\$)" 2>/dev/null; sleep 2; }
names="portal-live-count portal-live-web portal-live-short portal-live-lost portal-live-paused"

eval "$($P docker up)"
docker rm -f $names >/dev/null 2>&1
docker network create portal-live-net >/dev/null 2>&1
docker volume create portal-live-vol >/dev/null 2>&1
docker run -d --name portal-live-count --network portal-live-net -v portal-live-vol:/data $img \
  sh -c 'i=0; while true; do i=$((i+1)); echo $i; echo $i > /data/n; sleep 0.2; done' >/dev/null 2>&1
docker run -d --name portal-live-web --network portal-live-net -v portal-live-vol:/www:ro -p 18473:80 \
  --health-cmd 'wget -q -O /dev/null http://localhost/n' --health-interval 1s $img httpd -f -p 80 -h /www >/dev/null 2>&1
docker run -d --name portal-live-short $img sh -c 'sleep 5; echo last words; exit 7' >/dev/null 2>&1
docker run -d --name portal-live-lost $img sleep 300 >/dev/null 2>&1
docker run -d --name portal-live-paused $img sh -c 'i=0; while true; do i=$((i+1)); echo $i; sleep 0.2; done' >/dev/null 2>&1
sleep 2
docker pause portal-live-paused >/dev/null 2>&1
before=$(started portal-live-count)
lost=$(sandbox portal-live-lost)

# The daemon dies.
die
check "the containers' VMs outlive the daemon, and only they" 5 "$(count runner)"
check "a published port answers without a daemon" 1 "$(curl -s -m 3 http://localhost:18473/n | grep -c '^[0-9]')"
# Meanwhile one container ends, and another's VM is lost.
pkill -9 -f "$P runner.*$lost" 2>/dev/null
sleep 5

eval "$($P docker up)"
sleep 1
check "a running container is still running, from the same start" "running 0 $before" "$(state portal-live-count) $(started portal-live-count)"
check "its log has everything, in order" "whole" "$(docker logs portal-live-count 2>/dev/null | awk 'NR != $1 { gap = 1 } END { print (gap || NR < 30) ? "gap" : "whole" }')"
check "one that ended meanwhile has its exit code and output" "exited 7 last words" "$(state portal-live-short) $(docker logs portal-live-short 2>/dev/null)"
check "one whose VM was lost is marked failed" "exited 255" "$(state portal-live-lost)"
check "exec works" "hi" "$(docker exec portal-live-count echo hi 2>/dev/null)"
check "containers still reach each other by name" 1 "$(docker exec portal-live-web ping -c 1 -W 2 portal-live-count 2>/dev/null | grep -c '1 packets received')"
check "a new container joins their network" 1 "$(docker run --rm --network portal-live-net $img ping -c 1 -W 2 portal-live-count 2>/dev/null | grep -c '1 packets received')"
n=$(docker exec portal-live-web cat /www/n 2>/dev/null); sleep 1
check "a shared volume still passes writes on" 1 "$(docker exec portal-live-web cat /www/n 2>/dev/null | awk -v n="$n" '{ print ($1 > n) }')"
check "the published port is still listed" "18473" "$(docker port portal-live-web 80 2>/dev/null | sed 's/.*://')"
sleep 2
check "health checks resume" "healthy" "$(docker inspect portal-live-web --format '{{.State.Health.Status}}' 2>/dev/null)"
seen=$(docker logs portal-live-paused 2>/dev/null | wc -l); sleep 1
check "a paused container is still paused, and has done nothing since" "paused 0 0" "$(state portal-live-paused) $(($(docker logs portal-live-paused 2>/dev/null | wc -l) - seen))"
docker unpause portal-live-paused >/dev/null 2>&1; sleep 1
check "and goes on when unpaused" "running 0 1" "$(state portal-live-paused) $(docker logs portal-live-paused 2>/dev/null | wc -l | awk -v seen="$seen" '{ print ($1 > seen) }')"

# And once more, from a daemon that itself took them over.
die
eval "$($P docker up)"
sleep 1
check "a second daemon change is survived too" "running 0 $before" "$(state portal-live-count) $(started portal-live-count)"
check "the port still answers" 1 "$(curl -s -m 3 http://localhost:18473/n | grep -c '^[0-9]')"
docker stop -t 1 portal-live-count >/dev/null 2>&1
check "stop works on a container taken over" "exited" "$(docker inspect portal-live-count --format '{{.State.Status}}' 2>/dev/null)"
docker start portal-live-count >/dev/null 2>&1
check "and it starts again" "running 0" "$(state portal-live-count)"

docker rm -f $names >/dev/null 2>&1
docker volume rm portal-live-vol >/dev/null 2>&1
docker network rm portal-live-net >/dev/null 2>&1
$P docker down >/dev/null 2>&1
$P shutdown >/dev/null 2>&1
sleep 1
check "a clean shutdown leaves no VM and no helper" "0 0" "$(count runner) $(count pipe)"

echo
if [ "$fails" = 0 ]; then echo "all passed"; else echo "$fails failed"; fi
exit "$fails"
