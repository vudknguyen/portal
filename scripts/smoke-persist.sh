#!/bin/sh
# What must outlive a container's VM and the daemon: a stopped container's
# files, and containers, networks and logs across a daemon restart, clean or
# not (a clean one stops the containers; after any other they run on). Needs the `docker` image and internet access for the first pull. Only
# DOCKER_HOST for this script is changed; your Docker contexts are not.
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

eval "$($P docker up)"
docker rm -f portal-keep portal-run portal-crash >/dev/null 2>&1
docker network rm portal-keep-net >/dev/null 2>&1

# A stopped container keeps its files and its log.
docker run --name portal-keep $img sh -c 'cat /count 2>/dev/null; echo run >> /count; echo "runs: $(wc -l < /count)"' >/dev/null 2>&1
check "start -a shows the second run's output" "runs: 2" "$(docker start -a portal-keep 2>/dev/null | tail -1)"
check "the log holds both runs" 2 "$(docker logs portal-keep 2>/dev/null | grep -c '^runs:')"
id=$(docker inspect portal-keep --format '{{.Id}}' 2>/dev/null)
check "the container has its own disk on the Mac" "yes" "$([ -f "$home/containers/$id/rootfs.img" ] && echo yes)"

# A killed container keeps what it wrote.
docker run -d --name portal-run --label portal-smoke=persist $img sh -c 'echo before-kill > /f; sleep 300' >/dev/null 2>&1
sleep 1
docker kill portal-run >/dev/null 2>&1
check "kill ends the container" "exited 137" "$(state portal-run)"
docker start portal-run >/dev/null 2>&1
check "its files are there after a kill" "before-kill" "$(docker exec portal-run cat /f 2>/dev/null)"

# A clean daemon restart.
docker network create portal-keep-net >/dev/null 2>&1
subnet=$(docker network inspect portal-keep-net --format '{{(index .IPAM.Config 0).Subnet}}' 2>/dev/null)
$P shutdown >/dev/null 2>&1
sleep 1
eval "$($P docker up)"
check "a stopped container survives the daemon" "exited 0" "$(state portal-keep)"
check "a running one comes back stopped" "exited 143" "$(state portal-run)"
check "logs survive the daemon" 2 "$(docker logs portal-keep 2>/dev/null | grep -c '^runs:')"
check "networks survive, with their range" "$subnet" "$(docker network inspect portal-keep-net --format '{{(index .IPAM.Config 0).Subnet}}' 2>/dev/null)"
check "it starts again with its files" "runs: 3" "$(docker start -a portal-keep 2>/dev/null | tail -1)"
check "names are still taken" 1 "$(docker create --name portal-keep $img true 2>&1 | grep -c 'already in use')"

# The daemon dies without warning: the container runs on (smoke-restart.sh
# has the details).
docker run -d --name portal-crash $img sh -c 'echo saved > /f; sync; sleep 300' >/dev/null 2>&1
sleep 1
pkill -9 -f "$P daemon home=$home( |\$)" 2>/dev/null
sleep 2
check "a container's VM outlives a dead daemon, and nothing else does" 1 "$(pgrep -f "$P runner .*$home(/| |\$)" | wc -l | tr -d ' ')"
eval "$($P docker up)"
check "the container is still running" "running 0" "$(state portal-crash)"
check "with its files" "saved" "$(docker exec portal-crash cat /f 2>/dev/null)"

# Removal deletes the files; prune removes what is stopped.
crashed=$(docker inspect portal-crash --format '{{.Id}}' 2>/dev/null)
docker rm -f portal-crash >/dev/null 2>&1
docker stop -t 1 portal-run >/dev/null 2>&1
# Only this script's own: other containers on this Mac are not its to remove.
mine=$(docker ps -aq --no-trunc --filter label=portal-smoke=persist 2>/dev/null)
docker container prune -f --filter label=portal-smoke=persist >/dev/null 2>&1
check "prune removes stopped containers" "1 0" "$(echo "$mine" | grep -c .) $(docker ps -aq --filter label=portal-smoke=persist 2>/dev/null | wc -l | tr -d ' ')"
check "removed containers leave nothing on disk" 0 "$(for id in $mine $crashed; do ls -d "$home/containers/$id" 2>/dev/null; done | wc -l | tr -d ' ')"
check "a prune with a filter Portal does not know is refused" 1 "$(docker container prune -f --filter until=1h 2>&1 | grep -c 'not supported here')"
docker rm -f portal-keep >/dev/null 2>&1
docker network rm portal-keep-net >/dev/null 2>&1
$P docker down >/dev/null 2>&1

echo
if [ "$fails" = 0 ]; then echo "all passed"; else echo "$fails failed"; fi
exit "$fails"
