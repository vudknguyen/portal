# Sourced by the smoke suites: run them against a Portal home of their own,
# so they neither see nor stop the containers, volumes and sandboxes in the
# usual one (~/.portal), and can run while it is in use.
#
#   PORTAL_HOME    the suites' home; default ~/.portal-test. It is kept
#                  between runs, so images pulled once stay pulled.
#   DOCKER_CONFIG  a Docker settings folder inside it, so `portal docker up`
#                  registers the `portal` context there, not in ~/.docker.
#
# A daemon whose home is not ~/.portal takes its VMs' MAC addresses (and
# fallback IP addresses) from a block of its own, so the two daemons never
# hand out the same ones on the Mac's NAT network.
#
# Set PORTAL_TEST_HOME=usual to run against ~/.portal as before.

usual="$HOME/.portal"
if [ "${PORTAL_TEST_HOME:-}" = usual ]; then
  export PORTAL_HOME="$usual"
else
  export PORTAL_HOME="${PORTAL_TEST_HOME:-$HOME/.portal-test}"
  if [ "$PORTAL_HOME" = "$usual" ]; then
    echo "test-home: PORTAL_TEST_HOME is the usual home; set PORTAL_TEST_HOME=usual to mean it" >&2
    exit 2
  fi
  mkdir -p "$PORTAL_HOME/images"

  # The images the suites boot, as built into the usual home by
  # mk-guest-assets.sh and mk-image.sh: cloned (APFS, so instant and taking
  # no space) on every run, so a suite tests what was built last.
  for dir in "$usual"/images/*/; do
    name=$(basename "$dir")
    mkdir -p "$PORTAL_HOME/images/$name"
    for file in "$dir"*; do
      [ -f "$file" ] || continue
      target="$PORTAL_HOME/images/$name/$(basename "$file")"
      # A clone is newer than what it was cloned from: skip it until that
      # is rebuilt.
      [ -e "$target" ] && [ ! "$file" -nt "$target" ] && continue
      rm -f "$target"
      cp -c "$file" "$target"
    done
  done

  # The image engine's pulled images and the disks made from them: cloned
  # once, if the usual engine is not running (a disk in use may be caught
  # half written). Otherwise the suites pull what they need themselves.
  if [ ! -e "$PORTAL_HOME/engine/data.img" ] && [ -f "$usual/engine/data.img" ] &&
    ! pgrep -f "data=$usual/engine/data.img" >/dev/null; then
    mkdir -p "$PORTAL_HOME/engine"
    cp -c "$usual/engine/data.img" "$PORTAL_HOME/engine/data.img"
    [ -d "$usual/oci" ] && [ ! -e "$PORTAL_HOME/oci" ] && cp -c -R "$usual/oci" "$PORTAL_HOME/oci"
  fi

  # Docker's settings for the suites: its own contexts, the usual plugins
  # (docker compose, buildx).
  if [ -z "${DOCKER_CONFIG:-}" ]; then
    export DOCKER_CONFIG="$PORTAL_HOME/docker-config"
    mkdir -p "$DOCKER_CONFIG"
    if [ -d "$HOME/.docker/cli-plugins" ] && [ ! -e "$DOCKER_CONFIG/cli-plugins" ]; then
      ln -s "$HOME/.docker/cli-plugins" "$DOCKER_CONFIG/cli-plugins"
    fi
  fi
fi
unset DOCKER_HOST DOCKER_CONTEXT
