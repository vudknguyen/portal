#!/bin/sh
# Build a container-engine image: Alpine + an engine + this kernel's modules,
# with a boot hook that starts the engine's Docker-compatible API service.
#
#   scripts/mk-containers-image.sh [docker|podman]    (default: docker)
#
# docker -> image `docker`:     dockerd + containerd, BuildKit built in.
# podman -> image `containers`: Podman's Docker-compatible API.
#
# Built with Portal's own primitives: start an Alpine sandbox with network,
# install into it, snapshot it as the new image. Needs: scripts/mk-image.sh alpine
set -e
cd "$(dirname "$0")/.."
P=target/release/portal
engine="${1:-docker}"
apk="${2:-assets/apk/linux-virt-6.18.63-r0.apk}"
case "$engine" in
  docker) image=docker; packages="docker-engine docker-cli e2fsprogs iptables"
    start='nohup sh -c "while :; do dockerd; sleep 1; done" > /var/log/engine.log 2>&1 &' ;; # restarted if it dies
  podman) image=containers; packages="podman iptables"
    start='mkdir -p /run/podman; nohup podman system service --time=0 unix:///run/podman/podman.sock > /var/log/engine.log 2>&1 &' ;;
  *) echo "usage: $0 [docker|podman]" >&2; exit 2 ;;
esac

id=$($P create --image alpine --net nat --mem 2048)
trap '$P destroy "$id"' EXIT

$P exec --timeout 300 "$id" apk add --no-cache $packages

# Container networking and overlay storage need kernel modules that the
# initramfs does not carry. Give the image the full module tree, uncompressed
# so loading them at boot skips the decompression.
tar -cf - --include 'lib/modules/*' "@$apk" 2>/dev/null | $P exec -i "$id" tar -x -C /
$P exec --timeout 120 "$id" -- sh -c 'find /lib/modules -name "*.ko.gz" -exec gunzip {} + && depmod -a "$(ls /lib/modules)"'

$P exec -i "$id" -- sh -c 'mkdir -p /etc/portal /etc/containers /etc/docker && cat > /etc/portal/boot && chmod 755 /etc/portal/boot' <<HOOK
#!/bin/sh
# Runs once at boot, before the sandbox reports ready.
modprobe -a overlay bridge veth tun nf_tables ip_tables iptable_nat iptable_filter xt_MASQUERADE xt_conntrack xt_addrtype xt_comment xt_mark nf_nat br_netfilter 2>/dev/null
echo 1 > /proc/sys/net/ipv4/ip_forward
# cgroup v2: controllers can only be handed to child groups once no process
# lives in the root group.
mkdir -p /sys/fs/cgroup/init
xargs -rn1 < /sys/fs/cgroup/cgroup.procs > /sys/fs/cgroup/init/cgroup.procs 2>/dev/null
sed -e 's/ / +/g' -e 's/^/+/' < /sys/fs/cgroup/cgroup.controllers > /sys/fs/cgroup/cgroup.subtree_control 2>/dev/null
# A second disk, when attached, holds the engine's images and volumes and
# outlives this VM.
if [ -b /dev/vdb ]; then
  blkid /dev/vdb | grep -q ext4 || mkfs.ext4 -q -E lazy_itable_init=1,lazy_journal_init=1 /dev/vdb
  mkdir -p /var/lib/docker /var/lib/containers
  mount -o noatime /dev/vdb /var/lib/docker
fi
$start
HOOK

$P exec -i "$id" -- sh -c 'cat > /etc/containers/containers.conf' <<'CONF'
[engine]
cgroup_manager = "cgroupfs"
events_logger = "file"
CONF
# The engine is reached only through Portal's forwarded socket.
$P exec -i "$id" -- sh -c 'cat > /etc/docker/daemon.json' <<'CONF'
{
  "hosts": ["unix:///run/docker.sock"],
  "log-driver": "local",
  "features": { "containerd-snapshotter": true }
}
CONF

$P exec "$id" -- sync
$P rmi "$image" 2>/dev/null || true
$P snapshot "$id" "$image"
printf '{"description":"Alpine with the %s container engine; used by portal docker","kernel":"kernel-alpine"}\n' "$engine" > "${PORTAL_HOME:-$HOME/.portal}/images/$image/info.json"
echo "built image '$image'"
$P images
