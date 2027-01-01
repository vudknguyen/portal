#!/bin/sh
# Docker behaviour that scripts and tools count on: what filters leave alone,
# which containers `docker ps` names, `docker restart` with --rm, an empty
# command, and published ports (UDP, -P). Takes about half a minute.
#
# It prunes volumes and networks, so it only runs in a home of its own.
cd "$(dirname "$0")/.."
. scripts/test-home.sh
[ "$PORTAL_HOME" != "$HOME/.portal" ] || { echo "this suite prunes: it does not run in ~/.portal" >&2; exit 2; }
P="$PWD/target/release/portal"
img=busybox:1.37
fails=0
check() { # check <name> <expected> <actual>
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected '$2', got '$3'"; fails=$((fails + 1)); fi
}
eval "$($P docker up)"
work=$(mktemp -d)
api() { # api <method> <path> [<json body>]
  curl -sg -m 30 --unix-socket "${DOCKER_HOST#unix://}" -X "$1" -H 'Content-Type: application/json' ${3:+-d "$3"} "http://localhost$2"
}
# The filters as a query, in the form older clients and docker-py use.
pruned() { curl -sg -m 30 --unix-socket "${DOCKER_HOST#unix://}" -X POST -G "http://localhost/$1/prune" --data-urlencode "filters=$2" -o /dev/null -w '%{http_code}'; }
volumes() { docker volume ls -q --filter name=portal-compat | sort | tr '\n' ' ' | sed 's/ $//'; }
networks() { docker network ls --filter name=portal-compat --format '{{.Name}}' | sort | tr '\n' ' ' | sed 's/ $//'; }
clean() {
  docker rm -f $(docker ps -aq --filter name=portal-compat) >/dev/null 2>&1
  docker volume rm portal-compat-a portal-compat-b >/dev/null 2>&1
  docker network rm portal-compat-a portal-compat-b >/dev/null 2>&1
}
clean
docker image inspect $img >/dev/null 2>&1 || docker pull -q $img >/dev/null

# --- What a filter leaves out stays.
make() {
  docker volume create --label compat=a portal-compat-a >/dev/null; docker volume create portal-compat-b >/dev/null
  docker network create --label compat=a portal-compat-a >/dev/null 2>&1; docker network create portal-compat-b >/dev/null 2>&1
}
make
check "a prune filter Portal does not know is refused" "400 400 400" "$(pruned volumes '{"all":["true"],"until":["1h"]}') $(pruned networks '{"until":["1h"]}') $(pruned images '{"until":["1h"]}')"
check "and nothing is deleted" "portal-compat-a portal-compat-b / portal-compat-a portal-compat-b" "$(volumes) / $(networks)"
docker volume prune -a -f --filter label=compat=a >/dev/null
check "volume prune by label, from the docker command" "portal-compat-b" "$(volumes)"
make
pruned volumes '{"all":["true"],"label":["compat=a"]}' >/dev/null
check "volume prune by label, from an older client" "portal-compat-b" "$(volumes)"
make
docker volume prune -f >/dev/null
check "volume prune without -a keeps named volumes" "portal-compat-a portal-compat-b" "$(volumes)"
docker volume prune -a -f --filter 'label!=compat=a' >/dev/null
check "volume prune by the lack of a label" "portal-compat-a" "$(volumes)"
make
docker network prune -f --filter label=compat=a >/dev/null
check "network prune by label" "portal-compat-b" "$(networks)"
make
docker run -d --name portal-compat-user -v portal-compat-a:/v $img sleep 300 >/dev/null 2>&1
check "volume ls: dangling ones are those no container has" "portal-compat-b" "$(docker volume ls -q --filter name=portal-compat --filter dangling=true)"
docker volume prune -a -f >/dev/null
check "volume prune -a removes the unused ones only" "portal-compat-a" "$(volumes)"
printf 'FROM %s\nLABEL compat=a\n' $img | docker build -q -t portal-compat-a - >/dev/null 2>&1
printf 'FROM %s\nLABEL compat=b\n' $img | docker build -q -t portal-compat-b - >/dev/null 2>&1
docker image prune -a -f --filter label=compat=a >/dev/null
check "image prune by label" "portal-compat-b:latest" "$(docker images --format '{{.Repository}}:{{.Tag}}' | grep portal-compat)"
docker rmi portal-compat-b >/dev/null 2>&1

# --- docker ps.
docker run -d --name portal-compat-web --label n=2 -p 18475:80 $img sleep 300 >/dev/null 2>&1
docker run --name portal-compat-last $img sh -c 'exit 3' >/dev/null 2>&1
names() { docker ps --format '{{.Names}}' "$@" | sort | tr '\n' ' ' | sed 's/ $//'; }
check "docker ps -l: the last one, though it has ended" "portal-compat-last" "$(names -l)"
check "docker ps -n 2" "portal-compat-last portal-compat-web" "$(names -n 2)"
check "docker ps --filter exited" "portal-compat-last" "$(names -a --filter exited=3)"
check "docker ps --filter publish" "portal-compat-web" "$(names --filter publish=18475)"
check "docker ps --filter volume" "portal-compat-user" "$(names --filter volume=portal-compat-a)"
check "docker ps --filter before and since" "portal-compat-user / portal-compat-last" "$(names -a --filter name=portal-compat --filter before=portal-compat-web) / $(names -a --filter since=portal-compat-web)"
check "docker ps with a filter Portal does not know is refused" 1 "$(docker ps --filter isolation=x 2>&1 | grep -c 'not supported')"

# --- docker restart keeps a --rm container, and its files.
docker run -d --rm --name portal-compat-rm $img sh -c 'echo run >> /runs; exec sleep 300' >/dev/null 2>&1
docker restart -t 1 portal-compat-rm >/dev/null 2>&1
check "docker restart: a --rm container goes on, with its files" "2" "$(docker exec portal-compat-rm sh -c 'wc -l < /runs' 2>/dev/null)"
docker stop -t 1 portal-compat-rm >/dev/null 2>&1
check "and is removed when it is stopped" 0 "$(docker ps -aq --filter name=portal-compat-rm | wc -l | tr -d ' ')"

# --- An empty command is the image's (Testcontainers sends one).
printf 'FROM %s\nCMD ["echo", "from-the-image"]\n' $img | docker build -q -t portal-compat-cmd - >/dev/null 2>&1
api POST '/containers/create?name=portal-compat-cmd' '{"Image":"portal-compat-cmd","Cmd":[]}' >/dev/null
check "an empty command runs the image's" "from-the-image" "$(docker start -a portal-compat-cmd 2>/dev/null)"
check '--entrypoint "" takes the command as it is' "plain" "$(docker run --rm --entrypoint '' portal-compat-cmd echo plain 2>/dev/null)"

# --- Ports. Each line sent is answered; `serve` answers with the sender's
# own port too, so that two clients can be told apart.
cat > "$work/udp.py" <<'PY'
import socket, sys, time
port, size = int(sys.argv[1]), int(sys.argv[2])
socks = [socket.socket(socket.AF_INET, socket.SOCK_DGRAM) for _ in range(2)]
good = 0
for n, s in enumerate(socks):
    s.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 1 << 18)
    s.settimeout(1)
    for turn in range(3):
        sent = (b"%d-%d-" % (n, turn)) + b"x" * size
        for attempt in range(8):
            s.sendto(sent, ("127.0.0.1", port))
            try:
                while s.recv(65536) != sent: pass
                good += 1
                break
            except OSError: time.sleep(0.2)
print(good)
PY
udp() { python3 "$work/udp.py" "$1" "$2"; }
printf 'FROM python:3-alpine\nEXPOSE 53/udp 80/tcp\nCMD ["python3", "-uc", "import socket\\ns=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)\\ns.bind((chr(48)+chr(46)+chr(48)+chr(46)+chr(48)+chr(46)+chr(48),53))\\nwhile True:\\n  d,a=s.recvfrom(65536)\\n  s.sendto(d,a)"]\n' | docker build -q -t portal-compat-echo - >/dev/null 2>&1
docker run -d --name portal-compat-udp -p 18474:53/udp portal-compat-echo >/dev/null 2>&1
check "a UDP port is published" "53/udp -> 127.0.0.1:18474" "$(docker port portal-compat-udp 2>/dev/null)"
check "two clients each get their own answers" 6 "$(udp 18474 10)"
check "a large datagram passes whole" 6 "$(udp 18474 60000)"
docker restart -t 1 portal-compat-udp >/dev/null 2>&1
check "UDP answers after a restart" 6 "$(udp 18474 10)"
docker run -d --name portal-compat-all -P portal-compat-echo >/dev/null 2>&1
check "-P publishes every exposed port" "53/udp 80/tcp" "$(docker port portal-compat-all 2>/dev/null | cut -d' ' -f1 | sort | tr '\n' ' ' | sed 's/ $//')"
check "and they answer" 6 "$(udp "$(docker port portal-compat-all 53/udp 2>/dev/null | sed 's/.*://')" 10)"
check "a port of another kind is refused" 1 "$(docker run --rm -p 18476:9/sctp $img true 2>&1 | grep -c 'TCP and UDP')"
cat > "$work/compose.yaml" <<YAML
services:
  echo: { image: portal-compat-echo, ports: ["18477:53/udp"] }
  other: { image: $img, command: sleep 300 }
YAML
compose() { docker compose -p portal-compat-stack -f "$work/compose.yaml" "$@"; }
compose up -d >/dev/null 2>&1
check "compose: a UDP port is published" 6 "$(udp 18477 10)"
compose restart -t 1 echo >/dev/null 2>&1
check "compose: and after one service restarts" 6 "$(udp 18477 10)"
compose down -t 1 >/dev/null 2>&1

clean
docker rmi -f portal-compat-cmd portal-compat-echo >/dev/null 2>&1
rm "$work/udp.py" "$work/compose.yaml"; rmdir "$work"
$P docker down
$P shutdown >/dev/null 2>&1
echo
[ "$fails" = 0 ] && echo "all passed" || echo "$fails failed"
exit "$fails"
