#!/bin/sh
# Build Portal's own guest kernel: the Alpine `virt` configuration with the
# drivers a sandbox needs compiled in and every other module dropped, so
# boot does not spend time loading modules or probing hardware that a
# Portal VM never has. Output: assets/kernel/Image and assets/kernel/config.
#
# The build runs inside a Portal sandbox (a native Linux arm64 machine):
#
#   scripts/mk-kernel.sh          (needs: scripts/mk-image.sh alpine; ~10 min)
#
# Then scripts/mk-guest-assets.sh installs it as the stock kernel. The
# container-engine images keep the full Alpine kernel, which has the
# networking modules an engine needs.
set -e
cd "$(dirname "$0")/.."
P=target/release/portal
apk="${1:-assets/apk/linux-virt-6.18.63-r0.apk}"
version=$(basename "$apk" | sed 's/linux-virt-\([0-9.]*\)-.*/\1/')
out=assets/kernel
mkdir -p "$out"

id=$($P create --image alpine --net nat --cpus 8 --mem 8192)
# KEEP=1 leaves the build sandbox running afterwards, for looking at failures.
[ -n "$KEEP" ] || trap '$P destroy "$id"' EXIT
echo "build sandbox: $id"

$P exec --timeout 600 "$id" apk add --no-cache build-base bc flex bison perl bash openssl-dev elfutils-dev linux-headers xz findutils diffutils
$P exec --timeout 900 "$id" -- sh -c "mkdir -p /build && cd /build && wget -q https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$version.tar.xz && tar -xf linux-$version.tar.xz && rm linux-$version.tar.xz && mv linux-$version linux"

# Start from Alpine's configuration for this exact version.
tar -xzOf "$apk" "boot/config-$version-0-virt" 2>/dev/null | $P exec -i "$id" -- sh -c 'cat > /build/linux/.config'

# The modules a sandbox uses; `localyesconfig` compiles these in and turns
# every other module off.
$P exec -i "$id" -- sh -c 'cat > /build/lsmod' <<'LSMOD'
Module                  Size  Used by
vmw_vsock_virtio_transport 0 0
vmw_vsock_virtio_transport_common 0 0
vsock 0 0
virtio_blk 0 0
ext4 0 0
jbd2 0 0
mbcache 0 0
crc16 0 0
virtio_net 0 0
net_failover 0 0
failover 0 0
af_packet 0 0
fuse 0 0
virtiofs 0 0
virtio_rng 0 0
rng_core 0 0
virtio_balloon 0 0
loop 0 0
tun 0 0
overlay 0 0
LSMOD

$P exec --timeout 600 "$id" -- sh -c '
set -e
cd /build/linux
yes "" | make LSMOD=/build/lsmod localyesconfig > /build/config.log 2>&1
# Not needed in a sandbox, slow to build or slow to boot.
for off in DEBUG_INFO DEBUG_INFO_BTF DEBUG_INFO_DWARF_TOOLCHAIN_DEFAULT KVM VIRTUALIZATION SOUND MD FTRACE \
           GCC_PLUGINS GCC_PLUGIN_LATENT_ENTROPY GCC_PLUGIN_STACKLEAK KALLSYMS_ALL INIT_ON_ALLOC_DEFAULT_ON PSI_DEFAULT_DISABLED MODULE_SIG SECURITY_LOCKDOWN_LSM; do
  scripts/config -d $off
done
scripts/config -e DEBUG_INFO_NONE
make olddefconfig >> /build/config.log 2>&1
for need in VIRTIO_BLK EXT4_FS VIRTIO_NET VSOCKETS VIRTIO_VSOCKETS PACKET FUSE_FS VIRTIO_FS HW_RANDOM_VIRTIO VIRTIO_BALLOON UNIX98_PTYS; do
  grep -q "^CONFIG_$need=y" .config || { echo "CONFIG_$need is not built in"; exit 1; }
done
echo "modules left: $(grep -c "=m$" .config), built in: $(grep -c "=y$" .config)"
'
$P exec --timeout 3000 "$id" -- sh -c 'cd /build/linux && make -j8 Image > /build/build.log 2>&1 || { tail -30 /build/build.log; exit 1; }; ls -la arch/arm64/boot/Image'

$P exec "$id" -- cat /build/linux/arch/arm64/boot/Image > "$out/Image.tmp"
$P exec "$id" -- cat /build/linux/.config > "$out/config"
mv "$out/Image.tmp" "$out/Image"
ls -la "$out"
