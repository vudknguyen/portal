#!/bin/sh
# End-to-end checks for the default Docker mode: Portal answers the Docker
# API and runs every container in its own VM. Driven by the real Docker CLI
# and Docker Compose. Needs the `docker` image (scripts/mk-containers-image.sh)
# and internet access for the first pull. Only DOCKER_HOST for this script is
# changed; your Docker contexts are not.
cd "$(dirname "$0")/.."
. scripts/test-home.sh
P="$PWD/target/release/portal"
fails=0
check() { # check <name> <expected> <actual>
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected '$2', got '$3'"; fails=$((fails + 1)); fi
}
img=busybox:1.37
work=$(mktemp -d)

eval "$($P docker up)"
check "docker up prints DOCKER_HOST" "unix://${PORTAL_HOME:-$HOME/.portal}/docker.sock" "$DOCKER_HOST"
check "docker run prints output" "hi" "$(docker run --rm $img echo hi 2>/dev/null)"
check "exit code passes through" 7 "$(docker run --rm $img sh -c 'exit 7' >/dev/null 2>&1; echo $?)"
check "stderr is separate from stdout" "out" "$(docker run --rm $img sh -c 'echo out; echo err >&2' 2>/dev/null)"
check "stdin reaches the container" "piped" "$(echo piped | docker run --rm -i $img cat 2>/dev/null)"
check "env and working directory" "bar /tmp" "$(docker run --rm -e FOO=bar -w /tmp $img sh -c 'echo $FOO $(pwd)' 2>/dev/null)"
check "with no working directory it starts in /" "/" "$(docker run --rm $img pwd 2>/dev/null)"
check "a missing working directory is made, as root" "/made/here root" "$(docker run --rm -u nobody -w /made/here $img sh -c 'echo $(pwd) $(stat -c %U .)' 2>/dev/null)"
check "/dev/stdout and /dev/stderr reach the log" "err out" "$(docker run --rm $img sh -c 'echo out > /dev/stdout; echo err > /dev/stderr' 2>&1 | sort | tr '\n' ' ' | sed 's/ $//')"
check "each container has its own kernel" 1 "$(docker run --rm $img sh -c 'ls /proc | grep -c "^1$"' 2>/dev/null)"
check "containers reach the internet" 1 "$(docker run --rm $img sh -c 'wget -q -O - http://dl-cdn.alpinelinux.org/alpine/v3.23/main/aarch64/APKINDEX.tar.gz | wc -c' 2>/dev/null | awk '{ print ($1 > 100000) }')"
check "--network none has no network" "lo" "$(docker run --rm --network none $img ls /sys/class/net 2>/dev/null | tr '\n' ' ' | sed 's/ $//')"
check "removed containers leave no VM behind" 0 "$($P ls | grep -c minimal)"

docker run -d --name portal-smoke-web -p 18473:8080 $img sh -c 'mkdir /www; echo served > /www/index.html; httpd -f -p 8080 -h /www' >/dev/null 2>&1
sleep 1
check "detached container is listed as running" "running" "$(docker inspect portal-smoke-web --format '{{.State.Status}}' 2>/dev/null)"
check "it says which command started it" 1 "$(docker inspect portal-smoke-web --format '{{index .Config.Labels "dev.portal.started-by"}}' 2>/dev/null | grep -c ': docker run -d --name portal-smoke-web ')"
check "and in which folder" "$PWD" "$(docker inspect portal-smoke-web --format '{{index .Config.Labels "dev.portal.cwd"}}' 2>/dev/null)"
check "published port reachable on localhost" "served" "$(curl -s -m 5 http://127.0.0.1:18473/)"
check "another container finds it by name" "served" "$(docker run --rm $img wget -q -T 5 -O - http://portal-smoke-web:8080/ 2>/dev/null)"
check "docker exec runs in the same VM" "in-exec" "$(docker exec portal-smoke-web echo in-exec 2>/dev/null)"
check "docker exec passes the exit code" 3 "$(docker exec portal-smoke-web sh -c 'exit 3' >/dev/null 2>&1; echo $?)"
check "docker exec -w a missing folder fails" 126 "$(docker exec -w /no/such portal-smoke-web pwd >/dev/null 2>&1; echo $?)"
docker exec portal-smoke-web sh -c 'echo logged > /proc/1/fd/1' >/dev/null 2>&1
docker network create portal-smoke-net >/dev/null 2>&1
check "a different network cannot reach it" "blocked" "$(docker run --rm --network portal-smoke-net $img sh -c "ping -c 1 -W 1 $(docker inspect portal-smoke-web --format '{{.NetworkSettings.IPAddress}}') >/dev/null 2>&1 && echo reached || echo blocked" 2>/dev/null)"
docker network rm portal-smoke-net >/dev/null 2>&1
docker stop -t 2 portal-smoke-web >/dev/null 2>&1
check "stop ends the container with SIGTERM" "exited 143" "$(docker inspect portal-smoke-web --format '{{.State.Status}} {{.State.ExitCode}}' 2>/dev/null)"
check "logs are kept after exit" 0 "$(docker logs portal-smoke-web >/dev/null 2>&1; echo $?)"
docker run --name portal-smoke-tail $img sh -c 'for i in 1 2 3 4 5; do echo line$i; done; sleep 0.3; echo oops >&2; sleep 0.3; printf last' >/dev/null 2>&1
check "logs --tail shows the last lines of both streams" "oops last" "$(docker logs --tail 2 portal-smoke-tail 2>&1 | tr '\n' ' ')"
check "logs -t puts the time before each line" 1 "$(docker logs -t portal-smoke-tail 2>/dev/null | head -1 | grep -cE '^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:]{8}\.[0-9]{9}Z line1$')"
check "logs --since and --until choose by time" "7 0 0" "$(docker logs --since 1 portal-smoke-tail 2>&1 | grep -c .) $(docker logs --since "$(($(date +%s) + 60))" portal-smoke-tail 2>&1 | grep -c .) $(docker logs --until 1 portal-smoke-tail 2>&1 | grep -c .)"
check "logs --tail 0 shows nothing, and all shows everything" "0 7" "$(docker logs --tail 0 portal-smoke-tail 2>&1 | wc -c | tr -d ' ') $(docker logs --tail all portal-smoke-tail 2>&1 | grep -c .)"
docker rm portal-smoke-tail >/dev/null 2>&1
docker rm portal-smoke-web >/dev/null 2>&1
check "localhost port released after stop" "" "$(curl -s -m 2 http://127.0.0.1:18473/)"

bind="$HOME/.portal-smoke-bind-$$"; mkdir -p "$bind"; echo host-file > "$bind/in.txt"
check "bind mount: container reads a host file" "host-file" "$(docker run --rm -v "$bind:/data" $img cat /data/in.txt 2>/dev/null)"
docker run --rm -v "$bind:/data" $img sh -c 'echo container-file > /data/out.txt' >/dev/null 2>&1
check "bind mount: container writes reach the host" "container-file" "$(cat "$bind/out.txt" 2>/dev/null)"
check "read-only bind mount rejects writes" "refused" "$(docker run --rm -v "$bind:/data:ro" $img sh -c 'echo x > /data/no 2>/dev/null && echo written || echo refused' 2>/dev/null)"
rm "$bind/in.txt" "$bind/out.txt"; rmdir "$bind"
docker run --rm -v portal-smoke-vol:/v $img sh -c 'echo kept > /v/f' >/dev/null 2>&1
check "named volume keeps data between containers" "kept" "$(docker run --rm -v portal-smoke-vol:/v $img cat /v/f 2>/dev/null)"
docker volume rm portal-smoke-vol >/dev/null 2>&1

printf 'FROM %s\nRUN echo built > /out\nCMD ["cat", "/out"]\n' $img > "$work/Dockerfile"
docker build -q -t portal-smoke "$work" >/dev/null 2>&1
check "docker build, then run the built image" "built" "$(docker run --rm portal-smoke 2>/dev/null)"
# Rebuilding the tag drops the old platform manifest from the engine.
# A container created before the rebuild still needs it for its first start.
docker create --name portal-smoke-old portal-smoke >/dev/null 2>&1
old=$(docker inspect --format '{{.Image}}' portal-smoke-old | cut -c8-31)
disk="$PORTAL_HOME/oci/$old/rootfs.img"
printf 'FROM %s\nRUN echo rebuilt > /out\n' $img | docker build -q -t portal-smoke - >/dev/null 2>&1
check "a tag can be rebuilt while the old build is in use" 0 "$?"
docker rmi -f portal-smoke >/dev/null 2>&1

cat > "$work/compose.yaml" <<YAML
services:
  web:
    image: $img
    command: sh -c "mkdir -p /www && echo served-by-web > /www/index.html && httpd -f -p 8080 -h /www"
    ports: ["18473:8080"]
    labels: { dev.portal.stack-memory: 3g }
  client:
    image: $img
    depends_on: [web]
    command: sh -c "sleep 1; wget -q -O - http://web:8080/"
  loner:
    image: $img
    command: sh -c "grep NoNewPrivs /proc/self/status > /tmp/nnp && exec sleep 300"
    security_opt: ["no-new-privileges:true"]
    networks: [other]
  admin:
    image: $img
    command: sleep 300
    cap_add: [SYS_ADMIN]
networks:
  other:
YAML
(cd "$work" && docker compose up -d >/dev/null 2>&1)
sleep 4
check "compose: service reaches another by name" "served-by-web" "$(cd "$work" && docker compose logs client 2>/dev/null | sed 's/.*| //' | tail -1)"
check "compose: published port reachable on localhost" "served-by-web" "$(curl -s -m 5 http://127.0.0.1:18473/)"
check "compose: a second up leaves running services alone" 0 "$(cd "$work" && docker compose up -d 2>&1 | grep -c Recreate)"
# A stack's containers share one VM, each in a cell of its own.
in_stack() { (cd "$work" && docker compose exec -T "$@" 2>/dev/null); }
check "compose: no-new-privileges on the service" 1 "$(in_stack loner cut -f2 /tmp/nnp)"
check "compose: no-new-privileges on exec" 1 "$(in_stack loner grep NoNewPrivs /proc/self/status | cut -f2)"
check "compose: a sibling keeps its own setting" 0 "$(in_stack web grep NoNewPrivs /proc/self/status | cut -f2)"
check "compose: a stack's containers share one VM" 1 "$([ -n "$(in_stack web cat /proc/sys/kernel/random/boot_id)" ] && [ "$(in_stack web cat /proc/sys/kernel/random/boot_id)" = "$(in_stack loner cat /proc/sys/kernel/random/boot_id)" ] && echo 1)"
check "compose: one that adds SYS_ADMIN gets a VM of its own" 1 "$([ -n "$(in_stack admin cat /proc/sys/kernel/random/boot_id)" ] && [ "$(in_stack admin cat /proc/sys/kernel/random/boot_id)" != "$(in_stack web cat /proc/sys/kernel/random/boot_id)" ] && echo 1)"
check "compose: each has its own host name and processes" "1 1" "$([ "$(in_stack web hostname)" != "$(in_stack loner hostname)" ] && echo 1) $(in_stack loner ps -o comm | grep -c httpd | awk '{ print ($1 == 0) }')"
web_ip=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$(cd "$work" && docker compose ps -q web)" 2>/dev/null)
web_net=$(docker inspect -f '{{range $name, $_ := .NetworkSettings.Networks}}{{$name}}{{end}}' "$(cd "$work" && docker compose ps -q web)" 2>/dev/null)
check "compose: a service on another network cannot reach it" "blocked" "$(in_stack loner wget -T 2 -q -O - "http://$web_ip:8080/" || echo blocked)"
check "compose: a container outside the stack reaches it on its network" "served-by-web" "$(docker run --rm --network "$web_net" $img wget -T 5 -q -O - http://web:8080/ 2>/dev/null)"
check "compose: one service restarts on its own, twice" "back back" "$(for n in 1 2; do (cd "$work" && docker compose restart loner >/dev/null 2>&1); in_stack loner echo back; done | tr '\n' ' ' | sed 's/ $//')"
# An idle stack sleeps, and wakes for whoever uses it.
project=$(docker inspect -f '{{index .Config.Labels "com.docker.compose.project"}}' "$(cd "$work" && docker compose ps -q web)" 2>/dev/null)
# The stack's VM as a whole: its memory, and which containers share it (not
# admin, which asked for a capability a shared VM does not give).
admin_id=$(cd "$work" && docker compose ps -q admin 2>/dev/null)
web_id=$(cd "$work" && docker compose ps -q web 2>/dev/null)
check "stack stats: the VM's memory, and the containers sharing it" "yes yes no" "$(curl -s -m 10 --unix-socket "${DOCKER_HOST#unix://}" "http://localhost/portal/stacks/$project/stats?stream=false" | python3 -c '
import json, sys
d = json.load(sys.stdin)
yes = lambda b: "yes" if b else "no"
print(yes(d["memory_stats"]["limit"] > 0), yes(sys.argv[1] in d["Cells"]), yes(sys.argv[2] in d["Cells"]))' "$web_id" "$admin_id" 2>/dev/null)"
stack_sleep() { curl -s -o /dev/null --unix-socket "${DOCKER_HOST#unix://}" -X POST "http://localhost/portal/stacks/$project/sleep"; }
sleeping() { (cd "$work" && docker compose ps --format '{{.Status}}' 2>/dev/null) | grep -c sleeping; }
stack_sleep
check "sleep: a stack's containers sleep together" 2 "$(sleeping)"
check "sleep: a request to its port wakes it" "served-by-web" "$(curl -s -m 5 http://127.0.0.1:18473/)"
check "sleep: awake again" 0 "$(sleeping)"
stack_sleep
check "sleep: docker exec wakes it" "woke" "$(in_stack loner echo woke)"
# Clean-up rules: the defaults, and a bad rule is refused.
api() { curl -s --unix-socket "${DOCKER_HOST#unix://}" "$@"; }
check "rules: the defaults are there" 6 "$(api http://localhost/portal/rules | python3 -c 'import json,sys; print(len(json.load(sys.stdin)["rules"]))' 2>/dev/null)"
check "rules: a rule that makes no sense is refused" 400 "$(api -o /dev/null -w '%{http_code}' -X PUT -d '{"rules":[{"name":"x","images":"dangling","when":{"age_hours":1},"then":"stop"}]}' http://localhost/portal/rules)"
# The stack VM's memory ceiling: the label's, then one set for the stack,
# which a restart of the stack puts in place.
ceiling() { api "http://localhost/portal/stacks/$project/stats?stream=false&one-shot=true" | python3 -c 'import json,sys; c = json.load(sys.stdin)["Ceiling"]; print(c["MB"], c["Source"], c["NextMB"], c["NextSource"])' 2>/dev/null; }
check "ceiling: the label sets it" "3072 label 3072 label" "$(ceiling)"
api -o /dev/null -X PUT -d '{"MemoryMB": 2048}' "http://localhost/portal/stacks/$project/settings"
check "ceiling: a stack's setting waits for a restart" "3072 label 2048 stack" "$(ceiling)"
api -o /dev/null -X POST "http://localhost/portal/stacks/$project/restart"
check "ceiling: the restarted stack has it" "2048 stack 2048 stack" "$(ceiling)"
check "ceiling: the restarted stack serves again" "served-by-web" "$(curl -s -m 5 http://127.0.0.1:18473/)"
check "ceiling: out of range is refused" 400 "$(api -o /dev/null -w '%{http_code}' -X PUT -d '{"MemoryMB": 1}' "http://localhost/portal/stacks/$project/settings")"
api -o /dev/null -X PUT -d '{"MemoryMB": null}' "http://localhost/portal/stacks/$project/settings"
(cd "$work" && docker compose down >/dev/null 2>&1)
check "compose down removes its containers" 0 "$(docker ps -aq --filter "label=com.docker.compose.project.working_dir=$work" 2>/dev/null | wc -l | tr -d ' ')"

# Out of memory: the kernel kills it, and Docker hears so.
docker run --name portal-smoke-oom -m 64m $img awk 'BEGIN { s = "x"; while (1) s = s s }' >/dev/null 2>&1
check "out of memory: OOMKilled, exit 137" "true 137" "$(docker inspect -f '{{.State.OOMKilled}} {{.State.ExitCode}}' portal-smoke-oom 2>/dev/null)"
docker rm -f portal-smoke-oom >/dev/null 2>&1

# A container on two networks reaches both; the networks stay apart.
docker network create portal-smoke-front >/dev/null 2>&1; docker network create portal-smoke-back >/dev/null 2>&1
docker run -d --name portal-smoke-inner --network portal-smoke-back $img sleep 120 >/dev/null 2>&1
docker run -d --name portal-smoke-outer --network portal-smoke-front $img sleep 120 >/dev/null 2>&1
docker create --name portal-smoke-both --network portal-smoke-front $img sleep 120 >/dev/null 2>&1
docker network connect --alias inside-name portal-smoke-back portal-smoke-both >/dev/null 2>&1
docker start portal-smoke-both >/dev/null 2>&1
check "a container on two networks reaches both" "1 1" "$(docker exec portal-smoke-both sh -c 'ping -c1 -W2 portal-smoke-inner | grep -c "bytes from"; ping -c1 -W2 portal-smoke-outer | grep -c "bytes from"' 2>/dev/null | tr '\n' ' ' | sed 's/ $//')"
check "it has an address on each" 2 "$(docker inspect portal-smoke-both --format '{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}' 2>/dev/null | wc -w | tr -d ' ')"
check "an alias is known on its own network" 1 "$(docker exec portal-smoke-inner ping -c1 -W2 inside-name 2>/dev/null | grep -c 'bytes from')"
check "and not on the other" 0 "$(docker exec portal-smoke-outer ping -c1 -W2 inside-name 2>/dev/null | grep -c 'bytes from')"
check "the two networks still cannot reach each other" 0 "$(docker exec portal-smoke-outer ping -c1 -W2 portal-smoke-inner 2>/dev/null | grep -c 'bytes from')"
docker network connect portal-smoke-back portal-smoke-outer >/dev/null 2>&1
check "a running container joins a network" 1 "$(docker exec portal-smoke-outer ping -c1 -W2 portal-smoke-inner 2>/dev/null | grep -c 'bytes from')"
check "and is found there by name" 1 "$(docker exec portal-smoke-inner ping -c1 -W2 portal-smoke-outer 2>/dev/null | grep -c 'bytes from')"
docker network disconnect portal-smoke-back portal-smoke-outer >/dev/null 2>&1
check "and leaves it while running" 0 "$(docker exec portal-smoke-outer ping -c1 -W2 portal-smoke-inner 2>/dev/null | grep -c 'bytes from')"
check "keeping its first network" 1 "$(docker exec portal-smoke-outer ping -c1 -W2 portal-smoke-both 2>/dev/null | grep -c 'bytes from')"
docker rm -f portal-smoke-inner portal-smoke-outer portal-smoke-both >/dev/null 2>&1
docker network rm portal-smoke-front portal-smoke-back >/dev/null 2>&1

# What real stacks lean on: files mounted singly, volumes a database can own,
# health checks, restart policies, extra host names.
files="$HOME/.portal-smoke-files"; mkdir -p "$files"; echo single > "$files/one.txt"; echo beside > "$files/other.txt"
check "a single file can be mounted" "single" "$(docker run --rm -v "$files/one.txt:/etc/one.txt:ro" $img cat /etc/one.txt 2>/dev/null)"
check "the files beside it are not exposed" 1 "$(docker run --rm -v "$files/one.txt:/etc/one.txt:ro" $img sh -c 'ls /run/portal-files/ro | wc -l' 2>/dev/null | tr -d ' ')"
check "a file mounted read-only cannot be written" "single" "$(docker run --rm -v "$files/one.txt:/etc/one.txt:ro" $img sh -c 'echo x > /etc/one.txt; echo x > /run/portal-files/ro/0' >/dev/null 2>&1; cat "$files/one.txt")"
docker run --rm -v "$files/one.txt:/one.txt" $img sh -c 'echo changed > /one.txt' >/dev/null 2>&1
check "a file mounted read-write is written through" "changed" "$(cat "$files/one.txt")"
rm -rf "$files"
docker volume rm portal-smoke-own >/dev/null 2>&1
check "a volume lets its owner be changed" "1000:1000 700" "$(docker run --rm -v portal-smoke-own:/v $img sh -c 'chown 1000:1000 /v && chmod 700 /v && stat -c "%u:%g %a" /v' 2>/dev/null)"
check "a new volume starts with the image's files" "yes" "$(docker volume rm portal-smoke-own >/dev/null 2>&1; docker run --rm -v portal-smoke-own:/etc $img sh -c '[ -f /etc/passwd ] && echo yes' 2>/dev/null)"
# A volume shared by running containers: the first one's VM has the disk
# and passes it on to the others.
docker volume rm portal-smoke-own >/dev/null 2>&1
docker run -d --name portal-smoke-hold -v portal-smoke-own:/v:ro $img sleep 300 >/dev/null 2>&1
docker run -d --name portal-smoke-peer -v portal-smoke-own:/data $img sleep 300 >/dev/null 2>&1
check "a second container mounts a volume in use" "9p" "$(docker exec portal-smoke-peer sh -c 'grep " /data " /proc/mounts | cut -d" " -f3' 2>/dev/null)"
docker exec portal-smoke-peer sh -c 'echo shared > /data/f; mkdir /data/d; ln -s f /data/link; ln /data/f /data/hard; chown 1000:1000 /data/d; chmod 750 /data/d' >/dev/null 2>&1
check "what one writes the other reads" "shared shared 1000:1000 750 2" "$(docker exec portal-smoke-hold sh -c 'echo $(cat /v/f) $(cat /v/link) $(stat -c "%u:%g %a" /v/d) $(stat -c %h /v/hard)' 2>/dev/null)"
check "read-only for one, writable for another" "shared" "$(docker exec portal-smoke-hold sh -c 'echo x > /v/f' >/dev/null 2>&1; docker exec portal-smoke-peer cat /data/f 2>/dev/null)"
check "a file made by a user is theirs" "1000:1000" "$(docker exec portal-smoke-peer sh -c 'chmod 777 /data' >/dev/null 2>&1; docker exec -u 1000:1000 portal-smoke-peer sh -c 'echo mine > /data/mine' >/dev/null 2>&1; docker exec portal-smoke-hold stat -c '%u:%g' /v/mine 2>/dev/null)"
check "another user cannot write a private folder" "refused" "$(docker exec -u 2000:2000 portal-smoke-peer sh -c 'echo x > /data/d/x' >/dev/null 2>&1 && echo written || echo refused)"
check "a large file arrives whole" "$(docker exec portal-smoke-peer sh -c 'dd if=/dev/urandom of=/data/big bs=1M count=24 2>/dev/null; md5sum < /data/big' 2>/dev/null)" "$(docker run --rm -v portal-smoke-own:/third $img sh -c 'md5sum < /third/big' 2>/dev/null)"
check "rename, remove and list" "d hard link mine moved" "$(docker exec portal-smoke-peer sh -c 'mv /data/f /data/moved; rm /data/big; ls /data | tr "\n" " " | sed "s/ $//"' 2>/dev/null)"
docker exec -d portal-smoke-peer sh -c 'flock /data/moved sleep 3' >/dev/null 2>&1; sleep 1
check "a file lock holds across containers" "busy" "$(docker run --rm -v portal-smoke-own:/v $img sh -c 'flock -n /v/moved true && echo free || echo busy' 2>/dev/null)"
check "a volume in use cannot be removed" 1 "$(docker volume rm portal-smoke-own 2>&1 | grep -c 'in use')"
# The container whose VM has the disk ends first: the others keep the volume.
docker rm -f portal-smoke-hold >/dev/null 2>&1
check "it outlives the container that had it first" "shared" "$(docker exec portal-smoke-peer cat /data/moved 2>/dev/null)"
check "the VM that serves it stays, and only that" 2 "$($P ls | grep -c minimal)"
check "a container started now still gets it" "shared" "$(docker run --rm -v portal-smoke-own:/v $img cat /v/moved 2>/dev/null)"
docker exec portal-smoke-peer sh -c 'echo last > /data/last' >/dev/null 2>&1
docker rm -f portal-smoke-peer >/dev/null 2>&1
check "the last one to leave takes that VM along" 0 "$($P ls | grep -c minimal)"
check "everything written is on the disk afterwards" "last shared" "$(docker run --rm -v portal-smoke-own:/v $img sh -c 'echo $(cat /v/last) $(cat /v/moved)' 2>/dev/null)"
# A container that restarts while its old VM still serves the volume.
docker run -d --name portal-smoke-hold -v portal-smoke-own:/v $img sh -c 'echo run >> /root/runs; sleep 300' >/dev/null 2>&1
docker run -d --name portal-smoke-peer -v portal-smoke-own:/data $img sleep 300 >/dev/null 2>&1
docker restart -t 1 portal-smoke-hold >/dev/null 2>&1
check "the first container restarts beside its old VM" "2 9p" "$(docker exec portal-smoke-hold sh -c 'echo $(wc -l < /root/runs) $(grep " /v " /proc/mounts | cut -d" " -f3)' 2>/dev/null)"
docker rm -f portal-smoke-hold portal-smoke-peer >/dev/null 2>&1
check "no VM is left behind" 0 "$($P ls | grep -c minimal)"
docker volume rm portal-smoke-own >/dev/null 2>&1
check "tmpfs" 1 "$(docker run --rm --tmpfs /scratch $img sh -c 'mount | grep -c "on /scratch type tmpfs"' 2>/dev/null)"
check "--add-host and host.docker.internal" 2 "$(docker run --rm --add-host legacy:10.1.2.3 $img sh -c 'grep -cE "^10.1.2.3 legacy$|host.docker.internal" /etc/hosts' 2>/dev/null)"
docker run -d --name portal-smoke-health --health-cmd 'test -f /ok' --health-interval 1s --health-retries 2 $img sh -c 'sleep 6; touch /ok; sleep 60' >/dev/null 2>&1
sleep 1; check "health: starting" "starting" "$(docker inspect portal-smoke-health --format '{{.State.Health.Status}}' 2>/dev/null)"
sleep 3; check "health: unhealthy after failures" "unhealthy" "$(docker inspect portal-smoke-health --format '{{.State.Health.Status}}' 2>/dev/null)"
sleep 5; check "health: healthy once the check passes" "healthy" "$(docker inspect portal-smoke-health --format '{{.State.Health.Status}}' 2>/dev/null)"
docker rename portal-smoke-health portal-smoke-renamed >/dev/null 2>&1
check "rename" 1 "$(docker ps --filter name=portal-smoke-renamed -q | wc -l | tr -d ' ')"
docker rm -f portal-smoke-renamed >/dev/null 2>&1
docker run -d --name portal-smoke-again --restart on-failure:2 $img sh -c 'exit 1' >/dev/null 2>&1; sleep 5
check "restart policy: on-failure stops at its limit" "2 exited" "$(docker inspect portal-smoke-again --format '{{.RestartCount}} {{.State.Status}}' 2>/dev/null)"
docker rm -f portal-smoke-again >/dev/null 2>&1
docker run -d --name portal-smoke-always --restart always $img sh -c 'sleep 1' >/dev/null 2>&1; sleep 4; docker stop -t 1 portal-smoke-always >/dev/null 2>&1; sleep 2
check "restart policy: a stopped container stays stopped" "exited" "$(docker inspect portal-smoke-always --format '{{.State.Status}}' 2>/dev/null)"
docker rm -f portal-smoke-always >/dev/null 2>&1
check "a failed start of a --rm container ends, and removes it" "125 0" "$(docker run --rm --name portal-smoke-bad -v /etc/hosts:relative $img true >/dev/null 2>&1; echo "$? $(docker ps -aq --filter name=portal-smoke-bad | wc -l | tr -d ' ')")"

# A read-only root, and copying files in and out.
check "read-only root: the root refuses writes, tmpfs takes them" "tmpfs" "$(docker run --rm --read-only --tmpfs /scratch $img sh -c 'touch /x 2>/dev/null && echo root; touch /scratch/x && echo tmpfs' 2>/dev/null)"
check "read-only root: no remount, no write to the disk as a device, no kernel hook" "held" "$(docker run --rm --read-only $img sh -c 'mount -o remount,rw /; touch /x && echo remounted; mknod /tmp/disk b 254 0; echo x | dd of=/tmp/disk conv=notrunc && echo raw; test -e /dev/vda && echo device; echo "|/bin/sh" > /proc/sys/kernel/core_pattern && echo hook; echo held' 2>/dev/null)"
docker volume create portal-smoke-rov >/dev/null 2>&1
check "read-only volume: no writable way around" "0 held" "$(docker run --rm -v portal-smoke-rov:/data:ro $img sh -c 'touch /data/x && echo written; mount -o remount,rw /data && echo remounted; test -e /dev/vdb && echo device; mknod /tmp/disk b 254 16 && echo x | dd of=/tmp/disk conv=notrunc && echo raw; dd if=/dev/vdb of=/dev/null count=1 && echo read; echo "$(grep -c portal-volume /proc/mounts) held"' 2>/dev/null)"
docker volume rm portal-smoke-rov >/dev/null 2>&1

check "no-new-privileges on a standalone container" 1 "$(docker run --rm --security-opt no-new-privileges $img grep NoNewPrivs /proc/self/status 2>/dev/null | cut -f2)"
# Capabilities: Docker's default set, changed by --cap-add and --cap-drop.
caps() { docker run --rm "$@" $img sh -c 'grep CapEff /proc/self/status | cut -f2' 2>/dev/null; }
check "capabilities: the default set" "00000000a80425fb" "$(caps)"
check "capabilities: none for another user" "0000000000000000" "$(caps -u 1000)"
check "capabilities: --cap-add and --cap-drop" "00000000a82425fa" "$(caps --cap-add SYS_ADMIN --cap-drop cap_chown)"
check "capabilities: --cap-drop ALL" "0000000000000000" "$(caps --cap-drop ALL)"
check "capabilities: --privileged keeps them all" "000001ffffffffff" "$(caps --privileged)"
check "capabilities: an unknown one is refused" 125 "$(docker run --rm --cap-add NOPE $img true >/dev/null 2>&1; echo $?)"
check "kernel settings are read-only, unless privileged" "refused set" "$(docker run --rm $img sh -c 'echo 1 > /proc/sys/net/ipv4/ip_forward || echo refused' 2>/dev/null) $(docker run --rm --privileged $img sh -c 'echo 1 > /proc/sys/net/ipv4/ip_forward && echo set' 2>/dev/null)"
docker run -d --name portal-smoke-ro --read-only $img sleep 60 >/dev/null 2>&1
docker run -d --name portal-smoke-cp $img sleep 60 >/dev/null 2>&1
sleep 1
check "read-only root: other containers' names still arrive" 1 "$(docker exec portal-smoke-ro grep -c portal-smoke-cp /etc/hosts 2>/dev/null)"
check "exec has the container's capabilities, and all with --privileged" "00000000a80425fb 000001ffffffffff" "$(docker exec portal-smoke-ro grep CapEff /proc/self/status 2>/dev/null | cut -f2) $(docker exec --privileged portal-smoke-ro grep CapEff /proc/self/status 2>/dev/null | cut -f2)"
check "the agent is out of a container's reach" "refused" "$(docker exec portal-smoke-ro sh -c 'cat /proc/1/environ >/dev/null 2>&1 && echo open || echo refused' 2>/dev/null)"
mkdir -p "$work/tree/sub"; echo top > "$work/tree/a"; echo deep > "$work/tree/sub/b"; ln -s a "$work/tree/link"
docker cp "$work/tree" portal-smoke-cp:/tmp/ >/dev/null 2>&1
check "docker cp into a container: files, folders and links" "top deep a" "$(docker exec portal-smoke-cp sh -c 'cat /tmp/tree/a /tmp/tree/sub/b; readlink /tmp/tree/link' 2>/dev/null | tr '\n' ' ' | sed 's/ $//')"
docker exec portal-smoke-cp sh -c 'echo changed > /tmp/tree/sub/b' >/dev/null 2>&1
docker cp portal-smoke-cp:/tmp/tree "$work/back" >/dev/null 2>&1
check "docker cp out of a container" "changed a" "$(cat "$work/back/sub/b" 2>/dev/null) $(readlink "$work/back/link" 2>/dev/null)"
check "docker cp of a missing path says so" 1 "$(docker cp portal-smoke-cp:/no/such "$work/x" 2>&1 | grep -c 'Could not find the file')"

# What a container is running and using.
docker exec -d portal-smoke-cp sleep 77 >/dev/null 2>&1
check "docker top lists the container's processes, and not Portal's agent" "1 0" "$(docker top portal-smoke-cp 2>/dev/null | grep -c 'sleep 77') $(docker top portal-smoke-cp 2>/dev/null | grep -c init)"
check "docker top: who runs a process, and its parent" 1 "$(docker top portal-smoke-cp 2>/dev/null | awk '$1 == "root" && $2 > 1 && $3 > 0 && /sleep 77/' | wc -l | tr -d ' ')"
check "docker stats: processes, and memory in use within the limit" "1 1" "$(docker stats --no-stream --format '{{.PIDs}} {{.MemPerc}}' portal-smoke-cp 2>/dev/null | awk '{ print ($1 >= 2 && $1 < 10), ($2 + 0 > 0 && $2 + 0 < 50) }')"
check "docker stats: CPU and network counters" "1 1 1" "$(curl -s --unix-socket "${DOCKER_HOST#unix://}" 'http://d/containers/portal-smoke-cp/stats?stream=false' | python3 -c 'import json, sys; s = json.load(sys.stdin); c, p = s["cpu_stats"], s["precpu_stats"]; print(int(c["cpu_usage"]["total_usage"] >= p["cpu_usage"]["total_usage"] > 0), int(c["system_cpu_usage"] > p["system_cpu_usage"]), int(s["networks"]["eth0"]["rx_bytes"] > 0))' 2>/dev/null)"
check "docker stats keeps reporting until the client leaves" 1 "$(curl -s -m 3.5 --unix-socket "${DOCKER_HOST#unix://}" http://d/containers/portal-smoke-cp/stats | wc -l | awk '{ print ($1 >= 3) }')"

# Pause: the VM stands still, and goes on with the right time.
docker pause portal-smoke-cp >/dev/null 2>&1
check "docker pause: the container counts as paused" "paused true 1" "$(docker inspect portal-smoke-cp --format '{{.State.Status}} {{.State.Paused}}' 2>/dev/null) $(docker ps --filter name=portal-smoke-cp --format '{{.Status}}' 2>/dev/null | grep -c '(Paused)')"
check "exec in a paused container is refused, with the reason" 1 "$(docker exec portal-smoke-cp true 2>&1 | grep -c 'is paused')"
check "pausing it again is refused" 1 "$(docker pause portal-smoke-cp 2>&1 | grep -c 'already paused')"
sleep 3
docker unpause portal-smoke-cp >/dev/null 2>&1
check "docker unpause: it runs again, with the right time" "running 1" "$(docker inspect portal-smoke-cp --format '{{.State.Status}}' 2>/dev/null) $(docker exec portal-smoke-cp date +%s 2>/dev/null | awk -v now="$(date +%s)" '{ d = $1 - now; print (d > -3 && d < 3) }')"
docker pause portal-smoke-cp >/dev/null 2>&1
docker stop -t 1 portal-smoke-cp >/dev/null 2>&1
check "a paused container can be stopped" "exited" "$(docker inspect portal-smoke-cp --format '{{.State.Status}}' 2>/dev/null)"
check "a stopped container: zero stats, and top says it is not running" "0 1" "$(curl -s --unix-socket "${DOCKER_HOST#unix://}" 'http://d/containers/portal-smoke-cp/stats?stream=false&one-shot=true' | python3 -c 'import json, sys; print(json.load(sys.stdin)["memory_stats"]["usage"])' 2>/dev/null) $(docker top portal-smoke-cp 2>&1 | grep -c 'is not running')"
# Docker's /dev: the usual devices and no more, unless privileged or asked for.
check "/dev has only the usual devices" "core fd full mqueue null ptmx pts random shm stderr stdin stdout tty urandom zero" "$(docker run --rm $img ls /dev 2>/dev/null | tr '\n' ' ' | sed 's/ $//')"
check "--device adds one, at the path asked for" "a,e5" "$(docker run --rm --device /dev/fuse:/dev/myfuse $img stat -c '%t,%T' /dev/myfuse 2>/dev/null)"
check "a privileged container sees the VM's devices" 1 "$(docker run --rm --privileged $img ls /dev 2>/dev/null | grep -c '^vda$')"
check "a terminal still works" 1 "$(script -q /dev/null docker run --rm -t $img tty </dev/null 2>/dev/null | grep -c '/dev/pts/')"
check "/dev/shm is 64 MB, as with Docker" 65536 "$(docker run --rm $img df -k /dev/shm 2>/dev/null | awk 'NR == 2 { print $2 }')"
check "--shm-size sets it" 32768 "$(docker run --rm --shm-size 32m $img df -k /dev/shm 2>/dev/null | awk 'NR == 2 { print $2 }')"
printf 'services:\n  s:\n    image: %s\n    shm_size: 16m\n    volumes: ["data:/data"]\n    command: sleep 120\nvolumes:\n  data:\n' "$img" > "$work/shm.yaml"
docker compose -p portal-smoke-shm -f "$work/shm.yaml" up -d >/dev/null 2>&1
check "and shm_size in a stack" 16384 "$(docker compose -p portal-smoke-shm -f "$work/shm.yaml" exec -T s df -k /dev/shm 2>/dev/null | awk 'NR == 2 { print $2 }')"
check "compose: a volume mounts before the first cell starts" "ext4" "$(docker compose -p portal-smoke-shm -f "$work/shm.yaml" exec -T s sh -c 'grep " /data " /proc/mounts | cut -d" " -f3' 2>/dev/null)"
docker compose -p portal-smoke-shm -f "$work/shm.yaml" down -v -t 1 >/dev/null 2>&1

# A stopped container's files, through a VM booted for the copy; /tmp is
# on its root disk, as with Docker, so what was left there is kept.
check "docker cp out of a stopped container" "root" "$(docker cp portal-smoke-cp:/etc/passwd - 2>/dev/null | tar -xO 2>/dev/null | head -1 | cut -d: -f1)"
check "/tmp is kept when a container stops" "changed" "$(docker cp portal-smoke-cp:/tmp/tree/sub/b - 2>/dev/null | tar -xO 2>/dev/null)"
echo stays > "$work/stays"
docker cp "$work/stays" portal-smoke-cp:/stays >/dev/null 2>&1
check "docker cp into a stopped container keeps the file" "stays" "$(docker cp portal-smoke-cp:/stays - 2>/dev/null | tar -xO 2>/dev/null)"
docker rm -f portal-smoke-ro portal-smoke-cp >/dev/null 2>&1

# What is in use is kept: an image, a network, a volume.
docker network create portal-smoke-used >/dev/null 2>&1
docker run -d --name portal-smoke-user --network portal-smoke-used -v portal-smoke-kept:/data $img sh -c 'dd if=/dev/urandom of=/data/blob bs=1M count=8 2>/dev/null; sync; sleep 60' >/dev/null 2>&1
sleep 3
check "an image a container was made from is not removed" 1 "$(docker rmi $img 2>&1 | grep -c 'image is being used by container')"
check "a network a running container is on is not removed" 1 "$(docker network rm portal-smoke-used 2>&1 | grep -c 'in use by container portal-smoke-user')"
check "a volume reports what it holds, and how many containers mount it" "1 1" "$(curl -s --unix-socket "${DOCKER_HOST#unix://}" http://d/volumes | python3 -c 'import json, sys; v = [v for v in json.load(sys.stdin)["Volumes"] if v["Name"] == "portal-smoke-kept"][0]["UsageData"]; print(int(v["Size"] > 4 << 20), v["RefCount"])' 2>/dev/null)"
docker rm -f portal-smoke-user >/dev/null 2>&1
check "once nothing is on it the network goes" 0 "$(docker network rm portal-smoke-used >/dev/null 2>&1; docker network ls --format '{{.Name}}' | grep -c portal-smoke-used)"
docker volume rm portal-smoke-kept >/dev/null 2>&1

# x86-64 images run with Rosetta, where the Mac has it.
if [ -e /Library/Apple/usr/libexec/oah/RosettaLinux ]; then
  check "an amd64 image runs, with Rosetta" "x86_64" "$(docker run --rm --platform linux/amd64 $img uname -m 2>/dev/null)"
  check "the arm64 one is still the default" "aarch64" "$(docker run --rm $img uname -m 2>/dev/null)"
  check "an amd64 build runs its steps with Rosetta" "x86_64" "$(printf 'FROM %s\nRUN uname -m > /arch\n' $img | docker build -q --platform linux/amd64 -t portal-smoke-amd64 - >/dev/null 2>&1 && docker run --rm portal-smoke-amd64 cat /arch 2>/dev/null)"
  docker rmi portal-smoke-amd64 >/dev/null 2>&1
  check "a platform Portal cannot run is refused" 1 "$(docker run --rm --platform linux/s390x $img true 2>&1 | grep -c 'Portal runs arm64 and amd64')"
else
  echo "skip amd64 checks: Rosetta is not installed"
fi

$P docker down
check "a created container pins its old image disk" yes "$(test -f "$disk" && echo yes)"
check "docker down removes the socket" 0 "$(ls "${PORTAL_HOME:-$HOME/.portal}" | grep -c '^docker.sock$')"
check "docker down leaves no VM running" 0 "$($P ls | grep -c running)"
$P docker env >/dev/null 2>&1; check "docker env fails when down" 125 $?

# A VM uses the address macOS has leased to its MAC at once, and renews the
# lease on the side.
fetch="wget -q -T 10 -O - http://dl-cdn.alpinelinux.org/alpine/v3.23/main/aarch64/APKINDEX.tar.gz | wc -c"
$P docker up >/dev/null
docker run --rm $img true # there is a lease from here on
check "a leased address is used at once, and is the one DHCP confirms" "same" "$(docker run --rm $img sh -c '
  a=$(sed "s/.*portal.lease=\([0-9.]*\).*/\1/" /proc/cmdline); sleep 1
  ip -4 addr show eth0 | grep -q "inet $a/" && [ "$(ip route | grep -c "^default")" = 1 ] && echo same')"
check "with a leased address a container reaches the internet, by name" 1 "$(docker run --rm $img sh -c "$fetch" 2>/dev/null | awk '{ print ($1 > 100000) }')"
# A record that is wrong: every address of this home's block says .199.
$P docker down >/dev/null; $P shutdown >/dev/null
mac=$(sed -n 's/.*hw_address=1,\(2:50:4f:[0-9a-f]*\):0:0$/\1/p' /var/db/dhcpd_leases)
for m in $mac; do for n in 0 1 2 3 4 5; do
  printf '{\n\tip_address=192.168.64.199\n\thw_address=1,%s:0:%s\n\tlease=0xffffffff\n}\n' "$m" "$n"
done; done > "$PORTAL_HOME/wrong-leases"
PORTAL_LEASES="$PORTAL_HOME/wrong-leases" $P docker up >/dev/null
check "a wrong lease record is put right by DHCP" "started with .199, ended without" "$(docker run --rm $img sh -c '
  grep -q "portal.lease=192.168.64.199:" /proc/cmdline && echo "started with .199, ended $(sleep 2; ip -4 addr show eth0 | grep -q "\.199/" && echo with || echo without)"')"
check "and the container still reaches the internet, by name" 1 "$(docker run --rm $img sh -c "sleep 2; $fetch" 2>/dev/null | awk '{ print ($1 > 100000) }')"
$P docker down >/dev/null; $P shutdown >/dev/null
rm "$PORTAL_HOME/wrong-leases"

# The Mac's DHCP server for VMs is sometimes unreachable (security software
# has been seen dropping every request to it). A container then takes an
# address set aside for it, and still has a network.
PORTAL_DHCP=off $P docker up >/dev/null
check "without DHCP a container still reaches the internet, by name" 1 "$(docker run --rm $img sh -c 'wget -q -O - http://dl-cdn.alpinelinux.org/alpine/v3.23/main/aarch64/APKINDEX.tar.gz | wc -c' 2>/dev/null | awk '{ print ($1 > 100000) }')"
docker run -d --name portal-smoke-static $img sleep 30 >/dev/null 2>&1
check "two such containers get different addresses" 2 "$( (docker exec portal-smoke-static ip -4 -o addr show eth0; docker run --rm $img ip -4 -o addr show eth0) 2>/dev/null | awk '{ print $4 }' | sort -u | wc -l | tr -d ' ')"
docker rm -f portal-smoke-static >/dev/null 2>&1
check "the original build still starts" built "$(docker start -a portal-smoke-old 2>/dev/null)"
docker rm portal-smoke-old >/dev/null 2>&1
docker image ls >/dev/null 2>&1
$P docker down
check "an unreferenced image disk is reclaimed" yes "$(test ! -e "$disk" && echo yes)"

echo
[ "$fails" = 0 ] && echo "all passed" || echo "$fails failed"
exit "$fails"
