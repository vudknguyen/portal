#!/bin/sh
# Build the "minimal" guest image from Alpine packages:
#   target/guest/Image          raw arm64 kernel (unpacked from EFI zboot)
#   target/guest/initramfs.cpio /init = portal-guest, vsock modules, busybox
# and install them as $PORTAL_HOME/images/kernel-alpine/{kernel,initramfs}.
# $PORTAL_HOME/images/minimal gets Portal's own kernel when assets/kernel/Image
# exists (scripts/mk-kernel.sh), else the same Alpine kernel.
set -e
cd "$(dirname "$0")/.."
apk="${1:-assets/apk/linux-virt-6.18.63-r0.apk}"
out=target/guest
stage=$out/stage
bb="${2:-assets/apk/busybox-static-1.37.0-r30.apk}"
rm -rf "$stage"; mkdir -p "$stage/modules" "$stage/dev" "$stage/bin" "$stage/root" "$stage/etc"

# Userland: one static busybox, applets as symlinks (list is fixed at build
# time so the guest does not pay for `busybox --install` on every boot).
tar -xzOf "$bb" bin/busybox.static 2>/dev/null > "$stage/bin/busybox"
chmod 755 "$stage/bin/busybox"
for a in $(cat scripts/busybox-applets.txt); do ln -s busybox "$stage/bin/$a"; done
echo 'root:x:0:0:root:/root:/bin/sh' > "$stage/etc/passwd"
cat > "$stage/etc/udhcpc.script" <<'SCRIPT'
#!/bin/busybox sh
# udhcpc lease handler for sandboxes created with network access.
case "$1" in
  bound|renew)
    # The address of a lease that is already in use stays as it is: taking
    # it away, even for a moment, would break the connections on it.
    if [ "$ip" != "$PORTAL_LEASE" ]; then
      /bin/busybox ip addr flush dev "$interface"
      /bin/busybox ip addr add "$ip/${mask:-24}" dev "$interface"
      [ -n "$router" ] && /bin/busybox ip route add default via "${router%% *}"
    fi
    # The agent reads the DNS servers from our output.
    for d in $dns; do echo "nameserver $d"; done
    echo "address $ip"
    ;;
esac
SCRIPT
chmod 755 "$stage/etc/udhcpc.script"

# Kernel: EFI zboot header holds payload offset (LE32 @8) and size (LE32 @12).
tar -xzOf "$apk" boot/vmlinuz-virt 2>/dev/null > "$out/vmlinuz"
perl -e 'open F,"<",$ARGV[0] or die; binmode F; read F,$h,16;
         ($o,$s)=unpack("x8 V V",$h); seek F,$o,0; read F,$d,$s; binmode STDOUT; print $d' \
     "$out/vmlinuz" | gunzip > "$out/Image"

# Kernel modules, uncompressed so the agent can finit_module() them directly.
# /modules/order lists "<group> <module>" in dependency order; the agent
# always loads `core` and loads the other groups only when a VM needs them.
kver=$(tar -tzf "$apk" 2>/dev/null | sed -n 's|^lib/modules/\([^/]*\)/modules.dep$|\1|p')
tar -xzOf "$apk" "lib/modules/$kver/modules.dep" 2>/dev/null > "$out/modules.dep"
add_module() { # add_module <group> <name>: dependencies first, each module once
  path=$(sed -n "s|^\(.*/$2\.ko[^:]*\):.*|\1|p" "$out/modules.dep")
  [ -n "$path" ] || { echo "module $2 not found" >&2; exit 1; }
  [ -f "$stage/modules/$2.ko" ] && return
  for dep in $(sed -n "s|^$path: *||p" "$out/modules.dep"); do
    add_module "$1" "$(basename "$dep" | sed 's/\.ko.*//')"
  done
  # sh has no locals: the recursion above overwrote $path, so look it up again.
  path=$(sed -n "s|^\(.*/$2\.ko[^:]*\):.*|\1|p" "$out/modules.dep")
  case "$path" in
    *.gz) tar -xzOf "$apk" "lib/modules/$kver/$path" 2>/dev/null | gunzip > "$stage/modules/$2.ko" ;;
    *)    tar -xzOf "$apk" "lib/modules/$kver/$path" 2>/dev/null > "$stage/modules/$2.ko" ;;
  esac
  echo "$1 $2" >> "$stage/modules/order"
}
add_module core vmw_vsock_virtio_transport
# Without the entropy driver the kernel takes ~2 s to seed its random pool,
# and anything that asks for random bytes at start (Go programs) waits for it.
add_module core virtio-rng
add_module core virtio_balloon
add_module disk virtio_blk
add_module disk ext4
add_module net virtio_net
add_module net af_packet
# Docker networks share a VLAN trunk, including in single-container VMs.
add_module net 8021q
# Compose cells mount disk images and route their traffic through the VM.
add_module stack loop
add_module stack veth
add_module stack bridge
add_module stack nft_chain_nat
add_module stack nft_ct
add_module stack nft_masq
add_module share virtiofs
# Running x86-64 programs with Rosetta (see `rosetta` in the agent).
add_module rosetta binfmt_misc
# For a volume whose disk is in another container's VM. It is mounted after
# boot, when the modules are out of reach, so they load with the disk ones.
add_module disk 9pnet_fd
add_module disk 9p

cargo build -q --release -p portal-guest --target aarch64-unknown-linux-musl
cp target/aarch64-unknown-linux-musl/release/portal-guest "$stage/init"
chmod 755 "$stage/init"

(cd "$stage" && find . | cpio -o -H newc 2>/dev/null) > "$out/initramfs.cpio"
images="${PORTAL_HOME:-$HOME/.portal}/images"

# The Alpine kernel with its modules: what the container-engine images boot.
img="$images/kernel-alpine"
mkdir -p "$img"
cp "$out/Image" "$img/kernel"
cp "$out/initramfs.cpio" "$img/initramfs"
echo '{"description":"The full Alpine kernel; images name it when they need its modules"}' > "$img/info.json"

# The stock image: Portal's own kernel if it has been built
# (scripts/mk-kernel.sh), with its drivers compiled in and so no modules in
# the initramfs. Otherwise the Alpine kernel.
img="$images/minimal"
mkdir -p "$img"
if [ -f assets/kernel/Image ]; then
  mv "$stage/modules" "$out/modules.unused"
  (cd "$stage" && find . | cpio -o -H newc 2>/dev/null) > "$out/initramfs-lean.cpio"
  rm -rf "$stage/modules"; mv "$out/modules.unused" "$stage/modules"
  cp assets/kernel/Image "$img/kernel"
  cp "$out/initramfs-lean.cpio" "$img/initramfs"
else
  cp "$out/Image" "$img/kernel"
  cp "$out/initramfs.cpio" "$img/initramfs"
fi
ls -l "$images/minimal/kernel" "$images/minimal/initramfs" "$images/kernel-alpine/kernel" "$stage/init"
