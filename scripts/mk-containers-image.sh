#!/bin/sh
# Build the `containers` image: Alpine + Podman + this kernel's modules, with
# a boot hook that starts Podman's Docker-compatible API service.
#
# Built with Portal's own primitives: start an Alpine sandbox with network,
# install into it, snapshot it as the new image.
#
#   scripts/mk-containers-image.sh     (needs: scripts/mk-image.sh alpine)
set -e
cd "$(dirname "$0")/.."
P=target/release/portal
apk="${1:-assets/apk/linux-virt-6.18.63-r0.apk}"

id=$($P create --image alpine --net nat --mem 2048)
trap '$P destroy "$id"' EXIT

$P exec --timeout 300 "$id" apk add --no-cache podman iptables

# Container networking and overlay storage need kernel modules that the
# initramfs does not carry; give the image the full module tree.
tar -cf - --include 'lib/modules/*' "@$apk" 2>/dev/null | $P exec -i "$id" tar -x -C /

$P exec -i "$id" -- sh -c 'mkdir -p /etc/portal /etc/containers && cat > /etc/portal/boot && chmod 755 /etc/portal/boot' <<'HOOK'
#!/bin/sh
# Runs once at boot, before the sandbox reports ready.
for m in overlay bridge veth tun nf_tables ip_tables iptable_nat iptable_filter xt_MASQUERADE xt_conntrack xt_addrtype xt_comment xt_mark nf_nat br_netfilter; do
  modprobe "$m" 2>/dev/null
done
sysctl -q -w net.ipv4.ip_forward=1
mkdir -p /run/podman
nohup podman system service --time=0 unix:///run/podman/podman.sock > /var/log/podman-service.log 2>&1 &
HOOK

$P exec -i "$id" -- sh -c 'cat > /etc/containers/containers.conf' <<'CONF'
[engine]
cgroup_manager = "cgroupfs"
events_logger = "file"
CONF

$P rmi containers 2>/dev/null || true
$P snapshot "$id" containers
echo "built image 'containers'"
$P images
