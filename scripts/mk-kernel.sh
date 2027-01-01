#!/bin/sh
# Build Portal's own guest kernel: the Alpine `virt` configuration with the
# drivers a sandbox needs compiled in and every other module dropped, so
# boot does not spend time loading modules or probing hardware that a
# Portal VM never has; then made smaller, quieter when idle, and harder to
# attack (see the three groups of options below). Output: assets/kernel/Image and assets/kernel/config.
#
# The build runs inside a Portal sandbox (a native Linux arm64 machine):
#
#   scripts/mk-kernel.sh          (~10 min)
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

. scripts/alpine-machine.sh
alpine_machine --net nat --cpus 8 --mem 8192

$P exec --timeout 600 "$id" apk add --no-cache build-base bc flex bison perl bash openssl-dev elfutils-dev linux-headers xz findutils diffutils
$P exec --timeout 900 "$id" -- sh -c "mkdir -p /build && cd /build && wget -q https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$version.tar.xz && tar -xf linux-$version.tar.xz && rm linux-$version.tar.xz && mv linux-$version linux"

# Resetting a virtio device polls it with msleep(1), which at 250 ticks a
# second sleeps for 8 ms: 40 to 70 ms of every boot, one device after the
# other. Poll it finely instead.
$P exec "$id" -- sh -c '
f=/build/linux/drivers/virtio/virtio_pci_modern.c
[ "$(grep -c "msleep(1);" $f)" = 1 ] || { echo "mk-kernel: $f has changed; look at its reset loop" >&2; exit 1; }
sed -i "s/msleep(1);/usleep_range(50, 100);/" $f'

# Start from Alpine's configuration for this exact version.
tar -xzOf "$apk" "boot/config-$version-0-virt" 2>/dev/null | $P exec -i "$id" -- sh -c 'cat > /build/linux/.config'

# The modules a sandbox uses; `localyesconfig` compiles these in and turns
# every other module off. After the basics come the ones container
# networking needs (bridges, virtual links, packet filtering and address
# translation, overlay networks), so that a container can itself run
# containers: Kubernetes in a container (k3s, kind), or Docker in Docker.
# Last is 9P, which carries a volume from the VM that holds its disk to
# the other containers that mount it.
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
bridge 0 0
stp 0 0
llc 0 0
br_netfilter 0 0
veth 0 0
vxlan 0 0
udp_tunnel 0 0
ip6_udp_tunnel 0 0
dummy 0 0
nf_conntrack 0 0
nf_defrag_ipv4 0 0
nf_defrag_ipv6 0 0
nf_nat 0 0
nf_conntrack_netlink 0 0
nfnetlink 0 0
nf_log_syslog 0 0
nf_tables 0 0
nft_compat 0 0
nft_chain_nat 0 0
nft_ct 0 0
nft_masq 0 0
nft_nat 0 0
nft_redir 0 0
nft_reject 0 0
nft_reject_inet 0 0
nft_reject_ipv4 0 0
nft_reject_ipv6 0 0
nft_counter 0 0
nft_limit 0 0
nft_log 0 0
nft_fib 0 0
nft_fib_inet 0 0
nft_fib_ipv4 0 0
nft_fib_ipv6 0 0
nft_numgen 0 0
nft_hash 0 0
nf_reject_ipv4 0 0
nf_reject_ipv6 0 0
ip_tables 0 0
iptable_filter 0 0
iptable_nat 0 0
iptable_mangle 0 0
iptable_raw 0 0
ipt_REJECT 0 0
ip6_tables 0 0
ip6table_filter 0 0
ip6table_nat 0 0
ip6table_mangle 0 0
ip6table_raw 0 0
ip6t_REJECT 0 0
x_tables 0 0
xt_conntrack 0 0
xt_comment 0 0
xt_mark 0 0
xt_connmark 0 0
xt_MASQUERADE 0 0
xt_addrtype 0 0
xt_multiport 0 0
xt_statistic 0 0
xt_REDIRECT 0 0
xt_tcpudp 0 0
xt_nat 0 0
xt_physdev 0 0
xt_recent 0 0
xt_limit 0 0
xt_hashlimit 0 0
xt_set 0 0
xt_LOG 0 0
xt_NFLOG 0 0
xt_owner 0 0
xt_state 0 0
xt_CT 0 0
xt_TCPMSS 0 0
xt_nfacct 0 0
xt_bpf 0 0
ip_set 0 0
ip_set_hash_ip 0 0
ip_set_hash_net 0 0
ip_set_hash_ipport 0 0
ip_set_hash_ipportip 0 0
ip_set_hash_ipportnet 0 0
ip_set_bitmap_port 0 0
ip_vs 0 0
ip_vs_rr 0 0
ip_vs_wrr 0 0
ip_vs_sh 0 0
nf_conntrack_ftp 0 0
sch_htb 0 0
sch_fq_codel 0 0
cls_bpf 0 0
cls_cgroup 0 0
act_mirred 0 0
9pnet 0 0
9pnet_fd 0 0
9p 0 0
LSMOD

$P exec --timeout 600 "$id" -- sh -c '
set -e
cd /build/linux
yes "" | make LSMOD=/build/lsmod localyesconfig > /build/config.log 2>&1
# Not needed in a sandbox, slow to build or slow to boot.
for off in DEBUG_INFO DEBUG_INFO_BTF DEBUG_INFO_DWARF_TOOLCHAIN_DEFAULT KVM VIRTUALIZATION SOUND MD FTRACE \
           GCC_PLUGINS GCC_PLUGIN_LATENT_ENTROPY GCC_PLUGIN_STACKLEAK KALLSYMS_ALL INIT_ON_ALLOC_DEFAULT_ON PSI_DEFAULT_DISABLED MODULE_SIG SECURITY_LOCKDOWN_LSM \
           9P_FSCACHE NET_9P_VIRTIO; do
  scripts/config -d $off
done
scripts/config -e DEBUG_INFO_NONE
# Smaller: a Portal VM has a few CPUs on one memory node, boots from a
# device tree with no firmware tables, never sleeps, has no screen or
# keyboard, runs no 32-bit programs (Apple CPUs cannot) and loads no
# modules, since everything it needs is compiled in. Fewer CPUs to plan for
# shrinks the tables the kernel keeps by megabytes in every VM.
for off in NUMA MODULES HIBERNATION SUSPEND ACPI EFI VT INPUT HYPERV COMPAT KSM ZSWAP MPTCP KPROBES; do
  scripts/config -d $off
done
scripts/config --set-val NR_CPUS 64
# Quieter: an idle VM should cost the Mac next to nothing. Fewer timer
# ticks, none while idle; huge pages only for programs that ask.
scripts/config -d HZ_1000 -e HZ_250 --set-val HZ 250 -d NO_HZ_FULL -e NO_HZ_IDLE
scripts/config -d TRANSPARENT_HUGEPAGE_ALWAYS -e TRANSPARENT_HUGEPAGE_MADVISE
# Harder to attack from inside a container, which shares this kernel with
# the agent of Portal: the kernel sits at a random address (the VM is given a
# seed), copies are bounds-checked, the lists of the allocator are protected,
# and the ways to read or replace the running kernel are gone.
for on in RANDOMIZE_BASE FORTIFY_SOURCE SLAB_FREELIST_HARDENED; do
  scripts/config -e $on
done
for off in KEXEC KEXEC_FILE CRASH_DUMP DEVMEM MAGIC_SYSRQ DEBUG_FS; do
  scripts/config -d $off
done
make olddefconfig >> /build/config.log 2>&1
for on in BPF_SYSCALL CGROUP_BPF CGROUP_PIDS CGROUP_DEVICE CGROUP_FREEZER CPUSETS MEMCG CFS_BANDWIDTH BLK_CGROUP \
          NET_CLS_CGROUP CGROUP_NET_PRIO SECCOMP SECCOMP_FILTER USER_NS NETFILTER_ADVANCED BRIDGE_VLAN_FILTERING \
          NETFILTER_XT_MATCH_IPVS IP_VS_NFCT IP_VS_PROTO_TCP IP_VS_PROTO_UDP VLAN_8021Q BINFMT_MISC; do
  scripts/config -e $on
done
make olddefconfig >> /build/config.log 2>&1
for need in VIRTIO_BLK EXT4_FS VIRTIO_NET VSOCKETS VIRTIO_VSOCKETS PACKET FUSE_FS VIRTIO_FS HW_RANDOM_VIRTIO VIRTIO_BALLOON UNIX98_PTYS \
            OVERLAY_FS BRIDGE BRIDGE_NETFILTER VETH VXLAN NF_CONNTRACK NF_NAT NF_TABLES NFT_COMPAT IP_NF_IPTABLES IP_NF_NAT IP_NF_FILTER \
            IP6_NF_IPTABLES NETFILTER_XT_MATCH_CONNTRACK NETFILTER_XT_MATCH_ADDRTYPE NETFILTER_XT_MATCH_COMMENT NETFILTER_XT_MATCH_MULTIPORT \
            NETFILTER_XT_MATCH_STATISTIC NETFILTER_XT_TARGET_MASQUERADE NETFILTER_XT_MARK IP_SET IP_VS CGROUP_BPF CGROUP_PIDS MEMCG CPUSETS \
            NET_9P NET_9P_FD 9P_FS VLAN_8021Q BINFMT_MISC; do
  grep -q "^CONFIG_$need=y" .config || { echo "CONFIG_$need is not built in"; exit 1; }
done
for want in NR_CPUS=64 HZ=250 RANDOMIZE_BASE=y FORTIFY_SOURCE=y SLAB_FREELIST_HARDENED=y; do
  grep -q "^CONFIG_$want$" .config || { echo "CONFIG_$want did not take"; exit 1; }
done
for gone in NUMA MODULES ACPI EFI COMPAT KEXEC DEVMEM; do
  grep -q "^CONFIG_$gone=" .config && { echo "CONFIG_$gone is still on"; exit 1; }
done
echo "modules left: $(grep -c "=m$" .config), built in: $(grep -c "=y$" .config)"
'
$P exec --timeout 3000 "$id" -- sh -c 'cd /build/linux && make -j8 Image > /build/build.log 2>&1 || { tail -30 /build/build.log; exit 1; }; ls -la arch/arm64/boot/Image'

$P exec "$id" -- cat /build/linux/arch/arm64/boot/Image > "$out/Image.tmp"
$P exec "$id" -- cat /build/linux/.config > "$out/config"
mv "$out/Image.tmp" "$out/Image"
ls -la "$out"
