#!/bin/zsh
# Compare container engines on this Mac with the same workload.
#
#   scripts/bench-engines.sh portal|portal-shared|colima|orbstack|apple [CPUS] [MEM_MB]
#
# portal is the default mode (one VM per container); portal-shared is
# `portal docker up --shared` (all containers in one engine VM).
#
# Each engine is shut down when its run ends (OrbStack's app is quit too),
# so nothing is left running. Run one engine at a time, with no other VM
# running, so the memory and CPU figures belong to the engine under test.
# Results are printed and saved to bench/<engine>.txt. Only DOCKER_HOST
# inside this script is changed; Docker contexts and engine settings are left
# alone. Colima and OrbStack run with whatever size their own profile says,
# so set those to match CPUS/MEM_MB.
zmodload zsh/datetime
cd "$(dirname "$0")/.."
engine=${1:?usage: bench-engines.sh portal|colima|orbstack|apple [CPUS] [MEM_MB]}
cpus=${2:-2} mem=${3:-4096}
P="$PWD/target/release/portal"
cli=docker
load=--load
img=docker.io/library/busybox:1.37
ready() { docker info }
extra=() build_extra=()
case $engine in portal|portal-shared|colima|orbstack|apple) ;; *) echo "unknown engine $engine"; exit 2 ;; esac

case $engine in
  portal)
    procs='/portal$|Virtualization.VirtualMachine'
    export PORTAL_POOL=0 # no warm sandbox pool: only containers are measured
    extra=(--cpus $cpus --memory ${mem}M) # each container is its own VM
    up() { eval "$($P docker up)" }
    down() { $P docker down; $P shutdown >/dev/null 2>&1 } ;;
  portal-shared)
    procs='/portal$|Virtualization.VirtualMachine'
    export PORTAL_POOL=0
    up() { eval "$($P docker up --shared --cpus $cpus --mem $mem)" }
    down() { $P docker down; $P shutdown >/dev/null 2>&1 } ;;
  colima)
    procs='limactl|colima|Virtualization.VirtualMachine|qemu-system'
    up() { colima start --activate=false >/dev/null 2>&1; export DOCKER_HOST="unix://$HOME/.colima/default/docker.sock" }
    down() { colima stop >/dev/null 2>&1 } ;;
  orbstack)
    procs='OrbStack'
    up() { orbctl start >/dev/null 2>&1; export DOCKER_HOST="unix://$HOME/.orbstack/run/docker.sock" }
    down() { orbctl stop >/dev/null 2>&1; osascript -e 'quit app "OrbStack"' >/dev/null 2>&1 } ;;
  apple)
    cli=container; load=
    ready() { container system status }
    extra=(--cpus $cpus --memory ${mem}M) # each container is its own VM
    build_extra=($extra)
    procs='container-|/container$|Virtualization.VirtualMachine'
    up() { container system start >/dev/null 2>&1 }
    down() { container system stop >/dev/null 2>&1 } ;;
  *) echo "unknown engine $engine"; exit 2 ;;
esac

mkdir -p bench
out="bench/$engine.txt"; : > $out
report() { printf '%-28s %s\n' "$1" "$2" | tee -a $out }
secs() { local t=$EPOCHREALTIME; "$@" >/dev/null 2>&1; printf '%.2f' $((EPOCHREALTIME - t)) }
# Median wall time in ms of N runs of a command.
median_ms() { local n=$1; shift; local i t; for i in {1..$n}; do t=$EPOCHREALTIME; "$@" >/dev/null 2>&1; echo $(( (EPOCHREALTIME - t) * 1000 )); done | sort -n | awk '{ a[NR] = $1 } END { printf "%.0f", a[int((NR + 1) / 2)] }' }
# Memory (MB) and CPU seconds used so far by the engine's processes. Memory is
# the physical footprint, as Activity Monitor shows it; resident size badly
# undercounts a VM, most of whose memory is compressed or not mapped.
usage() {
  local pids=($(ps -axo pid=,comm= | awk -v re="$procs" -v skip=" $others " '$0 ~ re && !index(skip, " " $1 " ") { print $1 }'))
  local mem=0 line
  for pid in $pids; do
    line=($(footprint -p $pid 2>/dev/null | grep -m1 phys_footprint:))
    case $line[3] in KB) (( mem += line[2] / 1024.0 )) ;; MB) (( mem += line[2] )) ;; GB) (( mem += line[2] * 1024.0 )) ;; esac
  done
  local cpu=$(ps -axo pid=,time=,comm= | awk -v re="$procs" -v skip=" $others " '$0 ~ re && !index(skip, " " $1 " ") { split($2, t, ":"); cpu += t[1] * 60 + t[2] } END { printf "%.2f", cpu }')
  printf '%.0f %s' $mem $cpu
}
idle() { # idle <label> <seconds>
  local a=($(usage)); sleep $2; local b=($(usage))
  report "$1 memory (MB)" $b[1]
  report "$1 CPU (% of one core)" $(printf '%.1f' $(( b[2] > a[2] ? (b[2] - a[2]) * 100.0 / $2 : 0 )))
}

down
# Matching processes still alive belong to something else (another engine's
# VM that is in use); leave them out of this engine's figures.
others=$(ps -axo pid=,comm= | awk -v re="$procs" '$0 ~ re { printf "%s ", $1 }')
[ -n "$others" ] && echo "note: other engines are running; timings will carry some noise"
report "engine" "$engine ($cpus cpus, $mem MB requested)"
t=$EPOCHREALTIME
up
until ready >/dev/null 2>&1 || (( EPOCHREALTIME - t > 120 )); do sleep 0.05; done
report "cold start (s)" $(printf '%.2f' $((EPOCHREALTIME - t)))
ready >/dev/null 2>&1 || { echo "engine did not come up"; exit 1 }

idle "fresh idle" 20
$cli pull $img >/dev/null 2>&1 || $cli image pull $img >/dev/null 2>&1
report "container run, median (ms)" $(median_ms 10 $cli run --rm $extra $img true)
report "sha256 of 1 GB (s)" $(secs $cli run --rm $extra $img sh -c 'dd if=/dev/zero bs=1M count=1024 2>/dev/null | sha256sum')

# Disk inside the container, then the same through a folder shared from the Mac.
work="$HOME/.portal-bench"; mkdir -p $work
big='dd if=/dev/zero of=$D/big bs=1M count=512 conv=fsync 2>/dev/null'
small='i=0; while [ $i -lt 3000 ]; do echo data > $D/f$i; i=$((i + 1)); done'
read='cat $D/f* > /dev/null; ls -l $D | wc -l'
report "container disk: write 512 MB (s)" $(secs $cli run --rm $extra -e D=/tmp $img sh -c "$big")
report "container disk: 3000 files (s)" $(secs $cli run --rm $extra -e D=/tmp $img sh -c "$small; $read")
report "shared folder: write 512 MB (s)" $(secs $cli run --rm $extra -e D=/w -v $work:/w $img sh -c "$big")
report "shared folder: write 3000 files (s)" $(secs $cli run --rm $extra -e D=/w -v $work:/w $img sh -c "$small")
report "shared folder: read 3000 files (s)" $(secs $cli run --rm $extra -e D=/w -v $work:/w $img sh -c "$read")
[ "$(ls $work | grep -c "^f")" = 3000 ] || report "shared folder" "WRONG: files did not reach the Mac"

# Build: a 3000-file context, a layer of work, no cache.
printf 'FROM %s\nCOPY . /ctx\nRUN dd if=/dev/urandom of=/blob bs=1M count=200 2>/dev/null && sha256sum /blob && ls /ctx | wc -l\n' $img > $work/Dockerfile
rm $work/big
report "build, no cache (s)" $(secs $cli build $build_extra $load --no-cache -t portal-bench $work)
$cli image inspect portal-bench >/dev/null 2>&1 || report "build" "FAILED"
$cli run --rm $extra -v $work:/w $img sh -c 'rm -f /w/f* /w/Dockerfile' >/dev/null 2>&1
rmdir $work 2>/dev/null
$cli rmi -f portal-bench >/dev/null 2>&1 || $cli image delete portal-bench >/dev/null 2>&1

idle "after-work idle" 20
idle "40 s after work:" 20
report "stop (s)" $(secs down)
echo "saved $out"
