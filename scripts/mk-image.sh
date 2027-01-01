#!/bin/sh
# Build a disk-based image from a root filesystem tarball ("bring your own
# image"), using a Portal sandbox as the build machine so the host needs no
# Linux filesystem tools.
#
#   scripts/mk-image.sh NAME ROOTFS.tar.gz [SIZE_MB]
#   scripts/mk-image.sh NAME alpine [SIZE_MB]   # from the Alpine minirootfs
#
# The result is $PORTAL_HOME/images/NAME/rootfs.img, booted with the stock
# kernel and agent. The disk is sparse: SIZE_MB (default 8192) is its limit,
# not its cost.
set -e
cd "$(dirname "$0")/.."
P=target/release/portal
name="$1"; rootfs="$2"; size="${3:-8192}"
[ -n "$name" ] || { sed -n '2,10p' "$0"; exit 2; }
home="${PORTAL_HOME:-$HOME/.portal}"
repo=https://dl-cdn.alpinelinux.org/alpine/v3.23
fetch() { [ -f "$2" ] || curl -sfL -o "$2" "$1" || { echo "download failed: $1" >&2; exit 1; }; }

alpine=
if [ "$rootfs" = alpine ]; then
  alpine=1
  rootfs=assets/alpine/alpine-minirootfs-3.23.8-aarch64.tar.gz
  mkdir -p assets/alpine
  fetch "$repo/releases/aarch64/$(basename "$rootfs")" "$rootfs"
fi
[ -f "$rootfs" ] || { echo "no such rootfs tarball: $rootfs" >&2; exit 1; }

# mke2fs and the libraries it needs, run in the build sandbox from /tmp.
tools=target/guest/mkfs-tools
if [ ! -f "$tools.tar" ] || [ "$0" -nt "$tools.tar" ]; then
  mkdir -p "$tools" assets/apk
  for pkg in e2fsprogs-1.47.3-r0 e2fsprogs-libs-1.47.3-r0 libblkid-2.41.6-r1 \
             libcom_err-1.47.3-r0 libuuid-2.41.6-r1 musl-1.2.5-r24 libeconf-0.8.3-r0; do
    fetch "$repo/main/aarch64/$pkg.apk" "assets/apk/$pkg.apk"
    tar -xzf "assets/apk/$pkg.apk" -C "$tools" 2>/dev/null
  done
  tar -cf "$tools.tar" -C "$tools" sbin/mke2fs lib usr/lib
fi

img="$home/images/$name"
[ -e "$img" ] && { echo "image '$name' already exists at $img" >&2; exit 1; }
mkdir -p "$img"
dd if=/dev/zero of="$img/rootfs.img" bs=1m count=0 seek="$size" 2>/dev/null

id=$($P create --mem 1024 --raw-disk "$img/rootfs.img")
built=0
trap '$P destroy "$id"; [ "$built" = 1 ] || { rm -r "$img"; echo "build failed; removed $img" >&2; }' EXIT
$P exec -i "$id" -- sh -c 'mkdir -p /tmp/tools /mnt && tar -x -C /tmp/tools' < "$tools.tar"
# No journal: sandbox disks are disposable and snapshots are taken frozen.
$P exec -e LD_LIBRARY_PATH=/tmp/tools/lib:/tmp/tools/usr/lib "$id" -- \
  /tmp/tools/lib/ld-musl-aarch64.so.1 /tmp/tools/sbin/mke2fs -q -t ext4 -O ^has_journal -m 0 /dev/vda
$P exec "$id" mount -t ext4 /dev/vda /mnt
case "$rootfs" in
  *.gz|*.tgz) $P exec -i "$id" tar -xz -C /mnt < "$rootfs" ;;
  *)          $P exec -i "$id" tar -x -C /mnt < "$rootfs" ;;
esac
$P exec "$id" -- sh -c 'sync && umount /mnt'
if [ -n "$alpine" ]; then
  echo '{"description":"Alpine Linux 3.23, busybox userland, apk package manager","package_hosts":["dl-cdn.alpinelinux.org"]}' > "$img/info.json"
fi
built=1
echo "built image '$name': $(du -h "$img/rootfs.img" | cut -f1) used of ${size} MB"
