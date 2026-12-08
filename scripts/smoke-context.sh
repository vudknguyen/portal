#!/bin/sh
# Checks for the `portal` Docker context: registered by `up`, made current
# only on request, and handed back afterwards. Runs against a temporary
# Docker settings folder (DOCKER_CONFIG), so your own contexts are not
# touched. Portal is left running or stopped, as it was found.
cd "$(dirname "$0")/.."
. scripts/test-home.sh
P=target/release/portal
fails=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; fails=$((fails + 1)); fi; }

DOCKER_CONFIG=$(mktemp -d)
export DOCKER_CONFIG
unset DOCKER_HOST
printf '{\n\t"auths": {},\n\t"currentContext": "other",\n\t"zeta": 1\n}\n' > "$DOCKER_CONFIG/config.json"
chmod 600 "$DOCKER_CONFIG/config.json"
before=$(cat "$DOCKER_CONFIG/config.json")
current() { sed -n 's/.*"currentContext": "\(.*\)".*/\1/p' "$DOCKER_CONFIG/config.json"; }
was_up=no
[ -S "${PORTAL_HOME:-$HOME/.portal}/docker.sock" ] && $P docker env >/dev/null 2>&1 && was_up=yes

$P docker up >/dev/null
check "up registers the context" "$(docker context inspect portal --format '{{.Endpoints.docker.Host}}')" "unix://${PORTAL_HOME:-$HOME/.portal}/docker.sock"
check "up leaves the current context alone" "$(cat "$DOCKER_CONFIG/config.json")" "$before"
check "the context reaches Portal" "$(docker --context portal info --format '{{.Driver}}')" "portal-vm"

$P docker activate
check "activate makes Portal current" "$(current)" "portal"
check "plain docker now reaches Portal" "$(docker info --format '{{.Driver}}')" "portal-vm"
check "the settings file keeps its permissions" "$(stat -f %Lp "$DOCKER_CONFIG/config.json")" "600"
$P docker activate
$P docker deactivate
check "deactivate restores the settings exactly" "$(cat "$DOCKER_CONFIG/config.json")" "$before"

$P docker activate
sed -i '' 's/"currentContext": "portal"/"currentContext": "mine"/' "$DOCKER_CONFIG/config.json"
$P docker deactivate
check "a context the user chose since is kept" "$(current)" "mine"

echo 'not json' > "$DOCKER_CONFIG/config.json"
$P docker activate 2>/dev/null
check "unreadable settings are refused" "$?" "125"
check "and left unchanged" "$(cat "$DOCKER_CONFIG/config.json")" "not json"

if [ "$was_up" = no ]; then
  echo "$before" > "$DOCKER_CONFIG/config.json"
  $P docker up --activate >/dev/null
  check "up --activate makes Portal current" "$(current)" "portal"
  $P docker down
  check "down hands the context back" "$(current)" "other"
fi

echo
[ "$fails" = 0 ] && echo "all passed" || echo "$fails failed"
exit "$fails"
