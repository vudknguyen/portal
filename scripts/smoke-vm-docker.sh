#!/bin/sh
# End-to-end checks for the default Docker mode: Portal answers the Docker
# API and runs every container in its own VM. Driven by the real Docker CLI
# and Docker Compose. Needs the `docker` image (scripts/mk-containers-image.sh)
# and internet access for the first pull. Only DOCKER_HOST for this script is
# changed; your Docker contexts are not.
cd "$(dirname "$0")/.."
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
check "each container has its own kernel" 1 "$(docker run --rm $img sh -c 'ls /proc | grep -c "^1$"' 2>/dev/null)"
check "containers reach the internet" 1 "$(docker run --rm $img sh -c 'wget -q -O - http://dl-cdn.alpinelinux.org/alpine/v3.23/main/aarch64/APKINDEX.tar.gz | wc -c' 2>/dev/null | awk '{ print ($1 > 100000) }')"
check "--network none has no network" "lo" "$(docker run --rm --network none $img ls /sys/class/net 2>/dev/null | tr '\n' ' ' | sed 's/ $//')"
check "removed containers leave no VM behind" 0 "$($P ls | grep -c minimal)"

docker run -d --name portal-smoke-web -p 18473:8080 $img sh -c 'mkdir /www; echo served > /www/index.html; httpd -f -p 8080 -h /www' >/dev/null 2>&1
sleep 1
check "detached container is listed as running" "running" "$(docker inspect portal-smoke-web --format '{{.State.Status}}' 2>/dev/null)"
check "published port reachable on localhost" "served" "$(curl -s -m 5 http://127.0.0.1:18473/)"
check "another container finds it by name" "served" "$(docker run --rm $img wget -q -T 5 -O - http://portal-smoke-web:8080/ 2>/dev/null)"
check "docker exec runs in the same VM" "in-exec" "$(docker exec portal-smoke-web echo in-exec 2>/dev/null)"
check "docker exec passes the exit code" 3 "$(docker exec portal-smoke-web sh -c 'exit 3' >/dev/null 2>&1; echo $?)"
docker exec portal-smoke-web sh -c 'echo logged > /proc/1/fd/1' >/dev/null 2>&1
docker network create portal-smoke-net >/dev/null 2>&1
check "a different network cannot reach it" "blocked" "$(docker run --rm --network portal-smoke-net $img sh -c "ping -c 1 -W 1 $(docker inspect portal-smoke-web --format '{{.NetworkSettings.IPAddress}}') >/dev/null 2>&1 && echo reached || echo blocked" 2>/dev/null)"
docker network rm portal-smoke-net >/dev/null 2>&1
docker stop -t 2 portal-smoke-web >/dev/null 2>&1
check "stop ends the container with SIGTERM" "exited 143" "$(docker inspect portal-smoke-web --format '{{.State.Status}} {{.State.ExitCode}}' 2>/dev/null)"
check "logs are kept after exit" 0 "$(docker logs portal-smoke-web >/dev/null 2>&1; echo $?)"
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
docker rmi -f portal-smoke >/dev/null 2>&1

cat > "$work/compose.yaml" <<YAML
services:
  web:
    image: $img
    command: sh -c "mkdir -p /www && echo served-by-web > /www/index.html && httpd -f -p 8080 -h /www"
    ports: ["18473:8080"]
  client:
    image: $img
    depends_on: [web]
    command: sh -c "sleep 1; wget -q -O - http://web:8080/"
YAML
(cd "$work" && docker compose up -d >/dev/null 2>&1)
sleep 4
check "compose: service reaches another by name" "served-by-web" "$(cd "$work" && docker compose logs client 2>/dev/null | sed 's/.*| //' | tail -1)"
check "compose: published port reachable on localhost" "served-by-web" "$(curl -s -m 5 http://127.0.0.1:18473/)"
(cd "$work" && docker compose down >/dev/null 2>&1)
check "compose down removes its containers" 0 "$(docker ps -aq 2>/dev/null | wc -l | tr -d ' ')"

$P docker down
check "docker down removes the socket" 0 "$(ls "${PORTAL_HOME:-$HOME/.portal}" | grep -c '^docker.sock$')"
check "docker down leaves no VM running" 0 "$($P ls | grep -c running)"
$P docker env >/dev/null 2>&1; check "docker env fails when down" 125 $?

echo
[ "$fails" = 0 ] && echo "all passed" || echo "$fails failed"
exit "$fails"
