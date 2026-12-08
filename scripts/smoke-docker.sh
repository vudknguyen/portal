#!/bin/sh
# End-to-end checks for the shared-engine mode (portal docker up --shared:
# all containers in one engine VM), driven by the real Docker CLI and Docker
# Compose. Needs the containers image
# (scripts/mk-containers-image.sh), docker, and internet access for pulls.
# Only DOCKER_HOST for this script is changed; your Docker contexts are not.
cd "$(dirname "$0")/.."
. scripts/test-home.sh
P="$PWD/target/release/portal"
fails=0
check() { # check <name> <expected> <actual>
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected '$2', got '$3'"; fails=$((fails + 1)); fi
}
work=$(mktemp -d)

eval "$($P docker up --shared)"
check "docker up prints DOCKER_HOST" "unix://${PORTAL_HOME:-$HOME/.portal}/shared.sock" "$DOCKER_HOST"
check "second docker up reuses the engine" "$(cat "${PORTAL_HOME:-$HOME/.portal}/docker.id")" \
  "$($P docker up --shared >/dev/null; cat "${PORTAL_HOME:-$HOME/.portal}/docker.id")"
check "docker reaches a linux/arm64 engine" "linux/arm64" "$(docker version --format '{{.Server.Os}}/{{.Server.Arch}}' 2>/dev/null)"
check "docker run" "hi" "$(docker run --rm busybox echo hi 2>/dev/null)"
check "exit code passes through" 3 "$(docker run --rm busybox sh -c 'exit 3' >/dev/null 2>&1; echo $?)"
check "memory limit is enforced by cgroups" 67108864 "$(docker run --rm -m 64m busybox cat /sys/fs/cgroup/memory.max 2>/dev/null)"
check "containers reach the internet" 1 "$(docker run --rm busybox sh -c 'wget -q -O - http://dl-cdn.alpinelinux.org/alpine/v3.23/main/aarch64/APKINDEX.tar.gz | wc -c' 2>/dev/null | awk '{ print ($1 > 100000) }')"

printf 'FROM busybox\nRUN echo built > /out\nCMD cat /out\n' > "$work/Dockerfile"
DOCKER_BUILDKIT=0 docker build -q -t portal-smoke "$work" >/dev/null 2>&1
check "docker build (classic builder)" "built" "$(docker run --rm portal-smoke 2>/dev/null)"

cat > "$work/compose.yaml" <<'EOF'
services:
  web:
    image: busybox
    command: sh -c "mkdir -p /www && echo served-by-web > /www/index.html && httpd -f -p 8080 -h /www"
    ports: ["18473:8080"]
  client:
    image: busybox
    depends_on: [web]
    command: sh -c "sleep 1; wget -q -O - http://web:8080/"
EOF
(cd "$work" && docker compose up -d >/dev/null 2>&1)
sleep 4
check "compose: service reaches another by name" "served-by-web" "$(cd "$work" && docker compose logs client 2>/dev/null | sed 's/.*| //' | tail -1)"
id=$(cat "${PORTAL_HOME:-$HOME/.portal}/docker.id")
ip=$($P exec "$id" -- sh -c "ip -4 addr show eth0 | sed -n 's/.*inet \([0-9.]*\).*/\1/p'")
check "compose: published port reachable at the VM address" "served-by-web" "$(curl -s -m 5 "http://$ip:18473/")"
check "compose: published port reachable on localhost" "served-by-web" "$(curl -s -m 5 http://127.0.0.1:18473/)"
(cd "$work" && docker compose down >/dev/null 2>&1)
sleep 1.5
check "localhost port released after compose down" "" "$(curl -s -m 2 http://127.0.0.1:18473/)"

# Bind mounts need a folder under your home directory (the shared root).
bind="$HOME/.portal-smoke-bind-$$"; mkdir -p "$bind"; echo host-file > "$bind/in.txt"
check "bind mount: container reads a host file" "host-file" "$(docker run --rm -v "$bind:/data" busybox cat /data/in.txt 2>/dev/null)"
docker run --rm -v "$bind:/data" busybox sh -c 'echo container-file > /data/out.txt' >/dev/null 2>&1
check "bind mount: container writes reach the host" "container-file" "$(cat "$bind/out.txt" 2>/dev/null)"
rm "$bind/in.txt" "$bind/out.txt"; rmdir "$bind"
docker rmi -f portal-smoke >/dev/null 2>&1

$P docker down
check "docker down removes the socket" 0 "$(ls "${PORTAL_HOME:-$HOME/.portal}" | grep -c '^shared.sock$')"
$P docker env --shared >/dev/null 2>&1; check "docker env fails when down" 125 $?

echo
[ "$fails" = 0 ] && echo "all passed" || echo "$fails failed"
exit "$fails"
