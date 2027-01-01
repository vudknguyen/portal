# Portal architecture

Portal runs Linux containers on a Mac, each in its own small VM, using
Apple's Virtualization.framework. It answers the Docker API itself, so
`docker`, `docker compose` and other tools that use that API work
unchanged. Kubernetes runs as k3s inside a Portal container. A small
SwiftUI app shows what is running.

This page is the map. Each module's own doc comment (`//!` at the top of the
file) is the detail, and is kept current with the code.

## Processes

```
 docker / compose / kubectl          Portal.app (SwiftUI)        portal CLI / portal mcp
          │                                │                            │
          └──────► ~/.portal/docker.sock ◄─┘                            │
                          │                                             │
                ┌─────────▼──────────────────────────────┐             │
                │ portal daemon (portald)                │◄─ portald.sock
                │   dockerapi  Docker API, containers    │
                │   switch     private networks (L2)     │
                │   rules      clean-up rules            │
                └──┬──────────────┬──────────────┬───────┘
                   │ spawns one per VM           │
            ┌──────▼─────┐  ┌─────▼──────┐  ┌────▼───────┐
            │ runner     │  │ runner     │  │ runner     │   portal runner: owns one VM
            │  VM: one   │  │  VM: a     │  │  VM: image │
            │  container │  │  Compose   │  │  engine    │
            │            │  │  stack     │  │  (dockerd) │
            └────────────┘  └────────────┘  └────────────┘
                 guest agent (PID 1) in every VM, reached over vsock
```

There is one binary, `target/release/portal`, with several roles
(`src/main.rs`):

| Role | Module | What it does |
|---|---|---|
| CLI | `main.rs`, `client.rs` | `portal create/exec/run/…`, `portal docker up/down` |
| daemon (portald) | `daemon.rs` | Creates and destroys VMs. Keeps a warm pool. Handles forwards and snapshots |
| Docker API | `dockerapi.rs`, `docker.rs` | Answers `docker.sock`: containers, networks, volumes, logs, exec, cp, events |
| runner | `runner.rs`, `vm.rs` | One process per VM. Builds the VM, then pipes vsock connections to it |
| MCP server | `mcp.rs` | `portal mcp`: the same sandboxes, for AI agents |

The guest side is a separate crate, `guest/`. It is built for
`aarch64-unknown-linux-musl` and packed into the initramfs by
`scripts/mk-guest-assets.sh`.

The binary must be signed with `portal.entitlements` after every build, or
it cannot start VMs.

## A container's life

1. **Image.** Pulls and builds go to the *image engine*: one VM running
   dockerd, started on demand. It stops after `PORTAL_ENGINE_IDLE` seconds
   (default 30) with nothing to do. Its images stay on
   `~/.portal/engine/data.img`.
2. **Bootable disk.** On first use, the image's filesystem is exported into
   an ext4 disk image, `~/.portal/oci/<image id>/`, once per image.
   Before the idle engine stops, Portal checks Docker's image and platform
   manifest IDs and every container's image ID, including stopped containers.
   It drops cached disks with no remaining reference and clears interrupted
   conversions. If the engine cannot list the manifests, Portal skips the sweep.
3. **Create.** The container gets `~/.portal/containers/<id>/` with
   `config.json` (what it is, and its state) and `log`. On its first start
   it also gets `rootfs.img`: an APFS clone of the image's disk. A clone is
   instant and takes no space until written.
4. **Start.** The daemon boots the `minimal` image (Portal's kernel and
   initramfs) with that disk attached. Sizes, mounts, volumes, networks and
   devices go to the runner as arguments. The runner puts them on the
   kernel command line as `portal.*` options.
5. **In the VM.** The guest agent (`guest/src/main.rs`) runs as `/init`.
   - It mounts the root disk and makes it `/` (switch root).
   - It mounts volumes, shared folders and tmpfs.
   - It gives the container Docker's `/dev`: `null`, `zero`, `random`,
     terminals and the like, plus any `--device`. A privileged container
     sees the VM's whole `/dev`.
   - It then waits for the host on vsock.
   The daemon asks the agent to run the container's command, with its user,
   environment, capabilities and limits.
6. **Running.** `docker exec`, `attach` and `logs -f` are sessions over the
   VM's socket (`run/<id>.sock`). Output goes to the container's `log` in
   chunks, which `logs --tail` reads from the end. Published ports are
   *forwards*: a listener on `127.0.0.1:<port>` on the Mac, tunnelled over
   vsock to the port inside the VM. For UDP each client has a tunnel of its
   own, a frame per datagram, until it has been quiet for a minute.
7. **Exit.** When the command ends the VM is destroyed, so its memory goes
   back to macOS at once. The root disk stays, so the next `docker start`
   has the same files. `docker cp` on a stopped container boots a short-lived
   VM from a clone of its disk (`Visit` in `dockerapi.rs`).

Containers, networks and logs outlive the daemon. A container that was
running when the daemon went away comes back as exited.

## Compose stacks: one VM, many cells

A container with the `com.docker.compose.project` label shares a VM with the
rest of its stack, unless it needs a VM of its own. These need their own
VM: privileged, `--network host` or `none`, `--device`, or capabilities
beyond the shareable set. `PORTAL_STACK_VM=0` turns sharing off.

Each container in a shared VM is a **cell** (`guest/src/cell.rs`). A cell has:
- its own root disk, an image file attached through a loop device;
- its own network, UTS and IPC namespaces;
- its own cgroup and a device filter;
- a minimal `/dev`.

A holder process keeps the namespaces alive, and the agent enters them to
run commands.

The stack's VM boots from the `docker` image. Its folder on the Mac
(`/run/portal-stack` in the VM) holds the cells' disk images, so a cell can
stop and start again without the rest of the stack.

## Networking

- **Outbound.** Each VM has Apple's NAT device, `eth0`. In a stack VM,
  each cell reaches it through a veth pair, routed and masqueraded.
- **Docker networks.** Apple's NAT keeps VMs apart, so Portal runs its own
  Ethernet switch in the daemon (`src/switch.rs`).
  - Each VM gets one more device, a **trunk**: a datagram socket pair to
    the switch.
  - Each Docker network the VM is on is a VLAN on that trunk. VLAN *n* is
    the *n*-th network.
  - The switch passes frames only between VMs on the same network.
  - In a single-container VM the agent makes `eth1.<n>` devices with an
    ioctl, because the container's own root may have no `ip`.
  - In a stack VM, each network is a bridge, and each cell joins it with a
    veth pair.
- **Joining while running.** `docker network connect` and `disconnect`
  work on a running container. The trunk takes on the next VLAN, and the
  agent adds or removes the interface. A VLAN that is left keeps its
  number, so the others keep theirs.
- **Names.** Containers find each other by name and alias through
  `/etc/hosts`. Portal rewrites that file for every container on a network
  whenever someone joins or leaves it.
- **Filtered sandboxes.** `net=filtered` sandboxes (not Docker containers)
  have no network device at all. An HTTP proxy in the agent hands each
  connection to the host. The host checks the destination against an
  allowlist before connecting (`src/egress.rs`).

## Storage

- **Root disks.** Each container's root disk is its own copy-on-write
  clone. `/tmp` is on that disk, as with Docker.
- **Named volumes.** A named volume is its own ext4 disk image, attached to
  the first VM that mounts it.
  - When a second VM mounts the same volume, the first one serves it over
    9P (`guest/src/ninep.rs`), and the host relays the bytes without
    reading them.
  - A read-only root (`--read-only`) cannot be remounted or written as a
    device: the guest write-protects the disk itself, and a device filter
    keeps unprivileged containers away from block devices.
- **Bind mounts.** These are Mac folders shared into the VM with virtiofs.
  A single file is bound through the stack's or container's own folder.

## What a start waits for

On an M2, `docker run --rm busybox true` takes about 250 ms, of which:

- About 100 ms is macOS starting the VM, and about 50 ms the time before
  the guest kernel's clock runs. Portal has no say in either.
- About 45 ms is the kernel and the agent. `scripts/mk-kernel.sh` patches
  the reset of virtio devices, which slept 8 ms for each one.
- The network costs next to nothing. A VM's MAC address is one of a small
  set, so macOS has usually leased it an address already: the daemon finds
  it in `/var/db/dhcpd_leases`, the VM uses it at once, and DHCP renews it
  on the side. If DHCP then says otherwise, the VM takes the new address.
  With no valid lease the VM waits for DHCP, some 150 ms, as it does with
  `PORTAL_DHCP=wait`.

An exit takes about 5 ms. The disk is frozen first, so that nothing left
running can write to it as the VM goes; the kernel runs with expedited RCU,
without which the freeze alone took 50 ms.

## The daemon's other jobs

- **Warm pool.** For sandboxes (`portal create`), the daemon keeps booted
  but paused VMs, so a create takes about a millisecond. Docker containers
  boot fresh.
- **Origin** (`src/origin.rs`). For each Docker API connection, the daemon
  works out which program connected and walks up its parent processes to
  find the coding agent, if any. Each container records who created it
  and who last started it.
- **Clean-up rules** (`src/rules.rs`). These stop or remove what an agent
  started and left behind. Defaults apply unless `~/.portal/rules.json`
  says otherwise. The label `dev.portal.keep=true` protects anything from
  every rule.
- **Docker context** (`src/context.rs`). `portal docker up` registers a
  `portal` context, and `--activate` makes it the current one. Other
  engines' contexts are left alone.

## The app

`gui/` is a SwiftUI app with a window and a menu-bar item. It talks to
`docker.sock` directly (`Docker.swift`) and stays current from the
`/events` stream instead of polling (`Store.swift`). Starting and stopping
Docker runs `portal docker up` or `portal docker down`.
`scripts/mk-app.sh` builds `target/Portal.app` with the signed `portal`
binary inside it.

## Files

`~/.portal`, or `$PORTAL_HOME` (`src/paths.rs`):

```
docker.sock, portald.sock     the two sockets
portald.log                   daemon and runner diagnostics
images/<name>/                kernel, initramfs, and rootfs.img for disk images
run/<id>.{sock,ctl,console.log,disk,json}   one VM's sockets, console, disk, state
containers/<id>/              config.json, log, rootfs.img
networks.json                 user-defined networks
volumes/<name>/               named volumes
oci/<image id>/               bootable disks made from images
engine/data.img               the image engine's images
```

## Building and testing

```
cargo build --release && codesign --force --sign - --entitlements portal.entitlements target/release/portal
sh scripts/mk-guest-assets.sh     # guest agent + initramfs, after changing guest/
sh scripts/mk-app.sh              # the app
```

The `scripts/smoke*.sh` suites drive the real thing end to end:
- `smoke-vm-docker.sh`: Docker API behaviour;
- `smoke-docker-compat.sh`: what scripts and tools count on: filters, `docker
  ps`, `--rm` with a restart, UDP and `-P` (half a minute);
- `smoke.sh`: sandboxes;
- `smoke-k8s.sh`: k3s;
- and others for disks, restarts and the context.

They run against a Portal home of their own, `~/.portal-test`
(`scripts/test-home.sh`), with its own daemon and Docker settings, so they
can run while Portal is in use: they never see or stop what is in
`~/.portal`. A daemon outside the usual home takes its VMs' MAC
addresses from a block of its own, so the two never clash on the Mac's
NAT network.

`scripts/bench-docker.py` times the same things Docker clients wait for, in
that same home. Measure a change that touches starting, stopping or
networking against the build before it:

```
cp target/release/portal /tmp/before              # before the change
scripts/bench-docker.py --against /tmp/before     # after it: both, in alternation
scripts/bench-docker.py --check bench/docker.json # or against the kept medians (an M2)
```

`--list` names the scenarios and `--only` picks some. A change to the guest
or its kernel needs both builds' images as well; see `--help`.
`scripts/bench-engines.sh` compares Portal with other engines.
