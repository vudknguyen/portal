//! Cells: the containers of one Compose stack, sharing a VM.
//!
//! A container on its own has a VM to itself and is the whole of it. The
//! containers of a stack share one VM instead, each in a cell: its own root
//! disk (an image file on the Mac, mounted through a loop device), its own
//! network namespace on the stack's networks, host name, IPC and cgroup.
//! A holder process keeps the namespaces alive; the agent enters them to
//! run a command or open a connection there.
//!
//! In the VM:
//!   /run/portal-stack          the Mac's folder for the stack: disk images, files
//!   /run/cells/<id>/root       the cell's root disk, as the VM sees it
//!   /run/cells/<id>/files      hosts, resolv.conf and hostname, bound over /etc
//!   /run/cells/<id>/holder     the holder's process id
//!   /sys/fs/cgroup/cells/<id>  its cgroup
//!
//! Networking. The VM's eth0 is Apple's NAT, which answers the VM's own
//! address only, so a cell gets out through the VM: a veth pair (eth0 at
//! 100.64.<index>.2 in the cell, .1 in the VM), routed and masqueraded onto
//! eth0. The VM forwards only to and from eth0, so cells cannot reach each
//! other that way. Each Docker network is a device on Portal's switch, as
//! for a VM of its own, bridged here; a cell joins it with a veth pair on
//! that bridge, at the address the host chose.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// One cell's setup or teardown at a time: veth pairs are created under
/// names the kernel picks and renamed straight after.
static SETUP: Mutex<bool> = Mutex::new(false);

pub fn valid(cell: &str) -> bool {
    !cell.is_empty() && cell.len() <= 64 && cell.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn dir(cell: &str) -> String {
    format!("/run/cells/{cell}")
}

pub fn root(cell: &str) -> String {
    format!("/run/cells/{cell}/root")
}

fn cgroup(cell: &str) -> String {
    format!("/sys/fs/cgroup/cells/{cell}")
}

fn os_err(what: &str) -> String {
    format!("{what}: {}", io::Error::last_os_error())
}

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap_or_default()
}

/// The holder's process id, while the cell is there.
fn holder(cell: &str) -> Result<i32, String> {
    let pid: i32 = std::fs::read_to_string(format!("{}/holder", dir(cell)))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .ok_or(format!("no such container in this VM: {cell}"))?;
    match std::path::Path::new(&format!("/proc/{pid}/ns/mnt")).exists() {
        true => Ok(pid),
        false => Err(format!("container {cell} has ended")),
    }
}

/// What a command needs to join a cell: opened before the fork, used after.
pub struct Entry {
    namespaces: Vec<OwnedFd>,
    /// The cell's process namespace: the agent's thread enters it just for
    /// the fork, so the command is born there (see `spawn_inside`).
    pub processes: OwnedFd,
    procs: OwnedFd,
    pid: i32,
}

pub fn entry(cell: &str) -> Result<Entry, String> {
    let pid = holder(cell)?;
    let open = |path: String, flags: libc::c_int| -> Result<OwnedFd, String> {
        let fd = unsafe { libc::open(cstr(&path).as_ptr(), flags | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(os_err(&path));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    };
    // The mount namespace last: the others are found through /proc, which
    // is the cell's own once it is joined.
    let namespaces = ["ipc", "uts", "net", "mnt"]
        .iter()
        .map(|ns| open(format!("/proc/{pid}/ns/{ns}"), libc::O_RDONLY))
        .collect::<Result<Vec<_>, _>>()?;
    let procs = open(format!("{}/cgroup.procs", cgroup(cell)), libc::O_WRONLY)?;
    let processes = open(format!("/proc/{pid}/ns/pid"), libc::O_RDONLY)?;
    Ok(Entry { namespaces, processes, procs, pid })
}

impl Entry {
    /// Between fork and exec: move into the cell's cgroup and namespaces,
    /// then to `cwd` in its root. Only system calls, no allocation.
    pub unsafe fn join(&self, cwd: &CString) -> io::Result<()> {
        if libc::write(self.procs.as_raw_fd(), b"0".as_ptr().cast(), 1) < 0 {
            return Err(io::Error::last_os_error());
        }
        for ns in &self.namespaces {
            if libc::setns(ns.as_raw_fd(), 0) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        if libc::chdir(cwd.as_ptr()) != 0 && libc::chdir(c"/".as_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// A new terminal from the cell's own terminal devices, so that the
    /// command finds it under /dev/pts: (the agent's side, the command's).
    pub fn terminal(&self) -> io::Result<(File, File)> {
        const TIOCSPTLCK: libc::c_ulong = 0x4004_5431;
        const TIOCGPTPEER: libc::c_ulong = 0x5441;
        let path = cstr(&format!("/proc/{}/root/dev/pts/ptmx", self.pid));
        let master = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if master < 0 {
            return Err(io::Error::last_os_error());
        }
        let master = unsafe { File::from_raw_fd(master) };
        let unlock: libc::c_int = 0;
        if unsafe { libc::ioctl(master.as_raw_fd(), TIOCSPTLCK as _, &unlock) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let slave = unsafe {
            libc::ioctl(master.as_raw_fd(), TIOCGPTPEER as _, libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC)
        };
        if slave < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((master, unsafe { File::from_raw_fd(slave) }))
    }
}

/// Fork with this thread's new processes going into a cell's process
/// namespace (`processes` of its `Entry`), then back to the VM's own.
pub fn spawn_inside<T>(processes: &OwnedFd, spawn: impl FnOnce() -> T) -> Result<T, String> {
    let own = File::open("/proc/thread-self/ns/pid").map_err(|e| format!("process namespace: {e}"))?;
    if unsafe { libc::setns(processes.as_raw_fd(), libc::CLONE_NEWPID) } != 0 {
        return Err(os_err("enter the container's processes"));
    }
    let spawned = spawn();
    unsafe { libc::setns(own.as_raw_fd(), libc::CLONE_NEWPID) };
    Ok(spawned)
}

/// Move this thread (only) into the cell's network, for a connection there.
pub fn enter_network(cell: &str) -> Result<(), String> {
    let pid = holder(cell)?;
    let ns = File::open(format!("/proc/{pid}/ns/net")).map_err(|e| format!("{cell}: {e}"))?;
    match unsafe { libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNET) } {
        0 => Ok(()),
        _ => Err(os_err("enter the container's network")),
    }
}

/// A mount in a cell, as the host's plan has it.
enum Mount {
    /// A volume mounted in the VM; an empty one first gets what the image
    /// has at the target, as Docker does.
    Volume {
        source: String,
        target: String,
        read_only: bool,
    },
    /// A shared folder or file from the Mac.
    Bind {
        source: String,
        target: String,
        read_only: bool,
    },
    Tmpfs {
        target: String,
    },
}

/// How to set a cell up: lines of tab-separated words.
///   cell-start <id>             first line
///   disk <image file in the VM>
///   index <1..250>              picks its address out of the VM
///   hostname <name>
///   net <VM device> <address>   one per Docker network, in order
///   volume|bind <source> <target> ro|rw
///   tmpfs <target>
///   readonly
///   memory <bytes>              limits, when the container has them
///   cpus <thousandths>
#[derive(Default)]
struct Plan {
    cell: String,
    disk: String,
    index: u32,
    hostname: String,
    nets: Vec<(String, String)>,
    mounts: Vec<Mount>,
    readonly: bool,
    memory: Option<u64>,
    cpus: Option<u64>,
    /// /dev/shm's size in bytes; None leaves it to whatever is mounted there.
    shm: Option<u64>,
}

impl Plan {
    fn parse(text: &str) -> Result<Plan, String> {
        let mut plan = Plan::default();
        for line in text.lines() {
            let words: Vec<&str> = line.split('\t').collect();
            let mode = |word: Option<&&str>| word == Some(&"ro");
            let path = |word: Option<&&str>| -> Result<String, String> {
                let p = word.copied().unwrap_or("");
                if !p.starts_with('/') || p.split('/').any(|part| part == "..") {
                    return Err(format!("bad path in plan: '{p}'"));
                }
                Ok(p.to_string())
            };
            match words[0] {
                "cell-start" => plan.cell = words.get(1).copied().unwrap_or("").to_string(),
                "disk" => plan.disk = path(words.get(1))?,
                "index" => {
                    plan.index = words
                        .get(1)
                        .and_then(|w| w.parse().ok())
                        .filter(|n| (1..=250).contains(n))
                        .ok_or("bad index")?
                }
                "hostname" => plan.hostname = words.get(1).copied().unwrap_or("").to_string(),
                "net" => match (words.get(1), words.get(2)) {
                    (Some(device), Some(address))
                        if device.starts_with("eth") && address.parse::<std::net::Ipv4Addr>().is_ok() =>
                    {
                        plan.nets.push((device.to_string(), address.to_string()))
                    }
                    _ => return Err(format!("bad network in plan: {line}")),
                },
                "volume" => plan.mounts.push(Mount::Volume {
                    source: path(words.get(1))?,
                    target: path(words.get(2))?,
                    read_only: mode(words.get(3)),
                }),
                "bind" => plan.mounts.push(Mount::Bind {
                    source: path(words.get(1))?,
                    target: path(words.get(2))?,
                    read_only: mode(words.get(3)),
                }),
                "tmpfs" => plan.mounts.push(Mount::Tmpfs { target: path(words.get(1))? }),
                "readonly" => plan.readonly = true,
                "memory" => plan.memory = words.get(1).and_then(|w| w.parse().ok()),
                "shm" => plan.shm = words.get(1).and_then(|w| w.parse().ok()),
                "cpus" => plan.cpus = words.get(1).and_then(|w| w.parse().ok()),
                "" => {}
                other => return Err(format!("unknown plan line: {other}")),
            }
        }
        if !valid(&plan.cell) || plan.disk.is_empty() || plan.index == 0 {
            return Err("a plan needs a cell, a disk and an index".into());
        }
        Ok(plan)
    }
}

fn busybox(args: &[&str]) -> Result<(), String> {
    let out =
        Command::new("/bin/busybox").args(args).stdin(Stdio::null()).output().map_err(|e| format!("busybox: {e}"))?;
    match out.status.success() {
        true => Ok(()),
        false => Err(format!("{}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim())),
    }
}

/// `ip` in the VM, or in a cell's network.
fn ip(args: &[&str]) -> Result<(), String> {
    busybox(&[&["ip"], args].concat())
}

fn ip_in(pid: i32, args: &[&str]) -> Result<(), String> {
    let pid = pid.to_string();
    busybox(&[&["nsenter", "-t", pid.as_str(), "-n", "/bin/busybox", "ip"], args].concat())
}

fn ifindex(name: &str) -> Option<u32> {
    std::fs::read_to_string(format!("/sys/class/net/{name}/ifindex")).ok()?.trim().parse().ok()
}

/// The name of the other end of a veth pair just made.
fn peer_of(name: &str) -> Result<String, String> {
    let peer = std::fs::read_to_string(format!("/sys/class/net/{name}/iflink"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    std::fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|other| other != name && ifindex(other) == peer)
        .ok_or(format!("{name}: no peer"))
}

/// A veth pair with `outside` in the VM and the other end in the cell as
/// `within`, up, with an address.
fn veth(pid: i32, outside: &str, within: &str, address: &str) -> Result<(), String> {
    let _ = ip(&["link", "del", outside]);
    ip(&["link", "add", outside, "type", "veth"])?;
    let peer = peer_of(outside)?;
    ip(&["link", "set", &peer, "netns", &pid.to_string()])?;
    ip(&["link", "set", outside, "up"])?;
    ip_in(pid, &["link", "set", &peer, "name", within])?;
    ip_in(pid, &["addr", "add", address, "dev", within])?;
    ip_in(pid, &["link", "set", within, "up"])
}

/// A stack boots from the initramfs without a root disk, so the Alpine
/// guest hasn't loaded the disk drivers. A volume can arrive before the
/// first cell. Both paths need the drivers, but only once per VM.
fn load_stack_modules() {
    static MODULES: std::sync::Once = std::sync::Once::new();
    MODULES.call_once(|| {
        crate::load_group("disk");
        crate::load_group("stack");
    });
}

/// Once per VM: forwarding for the cells, out through eth0 only.
fn prepare_vm(done: &mut bool) -> Result<(), String> {
    if *done {
        return Ok(());
    }
    load_stack_modules();
    std::fs::write("/proc/sys/net/ipv4/ip_forward", "1").map_err(|e| format!("ip_forward: {e}"))?;
    // Bridged frames must not meet the forwarding rules below, which are for
    // routed traffic: two cells on one Docker network talk over its bridge.
    for name in ["iptables", "ip6tables", "arptables"] {
        let _ = std::fs::write(format!("/proc/sys/net/bridge/bridge-nf-call-{name}"), "0");
    }
    let eth0 = ifindex("eth0").ok_or("the VM has no eth0")?;
    nft::route_out(eth0)?;
    let _ = std::fs::create_dir_all("/run/cells");
    // Controllers for the cells' limits and usage.
    let _ = std::fs::write("/sys/fs/cgroup/cgroup.subtree_control", "+memory +pids +cpu");
    let _ = std::fs::create_dir_all("/sys/fs/cgroup/cells");
    let _ = std::fs::write("/sys/fs/cgroup/cells/cgroup.subtree_control", "+memory +pids +cpu");
    *done = true;
    Ok(())
}

/// The bridge for one of the VM's Docker networks: a device, or a VLAN on
/// one (`eth1.3`), which the host's switch tells apart by their tags.
fn bridge(device: &str) -> Result<String, String> {
    let name = format!("br-{device}");
    if let Some((trunk, vlan)) = device.split_once('.') {
        if ifindex(device).is_none() {
            ip(&["link", "set", trunk, "up"])?;
            ip(&["link", "add", "link", trunk, "name", device, "type", "vlan", "id", vlan])?;
        }
    }
    if ifindex(&name).is_none() {
        ip(&["link", "add", &name, "type", "bridge"])?;
        ip(&["link", "set", device, "master", &name])?;
        ip(&["link", "set", device, "up"])?;
        ip(&["link", "set", &name, "up"])?;
    }
    Ok(name)
}

/// Attach an image file to a free loop device: its path, and the device
/// open. It lets go by itself once nothing has it open or mounted, so it
/// must stay open until it is mounted.
fn loop_attach(file: &str) -> Result<(String, File), String> {
    const LOOP_SET_FD: libc::c_ulong = 0x4C00;
    const LOOP_SET_STATUS64: libc::c_ulong = 0x4C04;
    const LOOP_SET_DIRECT_IO: libc::c_ulong = 0x4C08;
    const LOOP_CTL_GET_FREE: libc::c_ulong = 0x4C82;
    const LO_FLAGS_AUTOCLEAR: u32 = 4;
    // The same disk, attached again soon after its last user let it go (a
    // container of the stack restarted): the Mac refuses to open it for
    // writing ("Permission denied") until it has heard that the old handle
    // closed, which the shared folder tells it in its own time. Wait that
    // out, for up to three seconds.
    let open = || File::options().read(true).write(true).open(file);
    let mut backing = open();
    for _ in 0..300 {
        match &backing {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                std::thread::sleep(std::time::Duration::from_millis(10));
                backing = open();
            }
            _ => break,
        }
    }
    let backing = backing.map_err(|e| format!("{file}: {e}"))?;
    let control =
        File::options().read(true).write(true).open("/dev/loop-control").map_err(|e| format!("loop-control: {e}"))?;
    for _ in 0..16 {
        let n = unsafe { libc::ioctl(control.as_raw_fd(), LOOP_CTL_GET_FREE as _) };
        if n < 0 {
            return Err(os_err("free loop device"));
        }
        let path = format!("/dev/loop{n}");
        let device = (0..200).find_map(|_| {
            File::options().read(true).write(true).open(&path).ok().or_else(|| {
                std::thread::sleep(std::time::Duration::from_millis(1));
                None
            })
        });
        let Some(device) = device else { return Err(format!("{path} did not appear")) };
        if unsafe { libc::ioctl(device.as_raw_fd(), LOOP_SET_FD as _, backing.as_raw_fd()) } != 0 {
            // Taken by someone else meanwhile: ask again.
            continue;
        }
        // struct loop_info64: lo_flags is at byte 52.
        let mut info = [0u8; 232];
        info[52..56].copy_from_slice(&LO_FLAGS_AUTOCLEAR.to_ne_bytes());
        unsafe {
            libc::ioctl(device.as_raw_fd(), LOOP_SET_STATUS64 as _, info.as_ptr());
            // Straight to the Mac's file: otherwise what the disk holds is
            // cached twice in the VM, by the shared folder and by the
            // filesystem on the disk.
            if libc::ioctl(device.as_raw_fd(), LOOP_SET_DIRECT_IO as _, 1 as libc::c_ulong) != 0 {
                crate::log(&os_err(&format!("{path}: direct I/O")));
            }
        }
        return Ok((path, device));
    }
    Err("no free loop device".into())
}

fn mount_disk(device: &str, at: &str) -> Result<(), String> {
    let _ = std::fs::create_dir_all(at);
    match unsafe {
        libc::mount(cstr(device).as_ptr(), cstr(at).as_ptr(), c"ext4".as_ptr(), libc::MS_NOATIME, std::ptr::null())
    } {
        0 => Ok(()),
        _ => {
            let why = os_err(&format!("mount {at}"));
            crate::report_kernel(&["EXT4", "loop", "I/O", "virtiofs", "fuse"]);
            Err(why)
        }
    }
}

/// `volume-attach\n<image file>\n<path>`: mount a volume's disk in the VM,
/// for its cells and for VMs it is passed on to (see `crate::volume`).
pub fn attach_volume(file: &str, path: &str) -> Result<(), String> {
    if !path.starts_with("/run/portal-vol/") || path.contains("..") {
        return Err(format!("bad volume path: {path}"));
    }
    load_stack_modules();
    let (device, _open) = loop_attach(file)?;
    mount_disk(&device, path)?;
    // A freshly formatted disk has this one folder, which programs that
    // insist on an empty data folder (Postgres) trip over.
    let _ = std::fs::remove_dir(format!("{path}/lost+found"));
    let held = unsafe { libc::open(cstr(path).as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if held < 0 {
        return Err(os_err(path));
    }
    crate::VOLUMES.lock().unwrap().push((path.to_string(), unsafe { OwnedFd::from_raw_fd(held) }));
    Ok(())
}

/// `cell-start` (see `Plan`): the cell's disk, cgroup, holder and networks.
pub fn start(text: &str) -> Result<Vec<u8>, String> {
    let plan = Plan::parse(text)?;
    let mut done = SETUP.lock().unwrap();
    prepare_vm(&mut done)?;
    let cell = plan.cell.as_str();
    if holder(cell).is_ok() {
        return Err(format!("container {cell} is already running"));
    }
    // Whatever an earlier run of it left behind (not volumes the host has
    // mounted for this one: those are in place before it starts).
    if std::path::Path::new(&format!("{}/loop", dir(cell))).exists() {
        stop_locked(cell);
    }
    let outcome = start_locked(&plan, text);
    if outcome.is_err() {
        stop_locked(cell);
    }
    outcome.map(|()| Vec::new())
}

fn start_locked(plan: &Plan, text: &str) -> Result<(), String> {
    let cell = plan.cell.as_str();
    let (dir, root) = (dir(cell), root(cell));
    std::fs::create_dir_all(format!("{dir}/files")).map_err(|e| format!("{dir}: {e}"))?;
    let (device, _open) = loop_attach(&plan.disk)?;
    std::fs::write(format!("{dir}/loop"), &device).map_err(|e| e.to_string())?;
    mount_disk(&device, &root)?;
    let resolv = std::fs::read("/etc/resolv.conf").unwrap_or_default();
    for (name, content) in [
        ("hosts", b"127.0.0.1 localhost\n::1 localhost\n".to_vec()),
        ("resolv.conf", resolv),
        ("hostname", format!("{}\n", plan.hostname).into_bytes()),
    ] {
        std::fs::write(format!("{dir}/files/{name}"), content).map_err(|e| e.to_string())?;
    }

    let group = cgroup(cell);
    std::fs::create_dir_all(&group).map_err(|e| format!("{group}: {e}"))?;
    if let Some(bytes) = plan.memory {
        std::fs::write(format!("{group}/memory.max"), bytes.to_string()).map_err(|e| format!("memory limit: {e}"))?;
    }
    if let Some(thousandths) = plan.cpus {
        let _ = std::fs::write(format!("{group}/cpu.max"), format!("{} 100000", (thousandths * 100).max(1000)));
    }
    // The cell's programs may use the devices its /dev has, and no others.
    crate::cell_devices(&group)?;

    let mut child = Command::new("/proc/self/exe")
        .args(["cell", cell])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cell holder: {e}"))?;
    child.stdin.take().unwrap().write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    // The holder answers with the process id of the cell's first process,
    // then that process with "ok" once the cell is built (see `holder_main`).
    let mut answer = String::new();
    let _ = child.stdout.take().unwrap().read_to_string(&mut answer);
    let mut lines = answer.lines();
    let pid = lines.next().and_then(|l| l.trim().parse::<i32>().ok());
    let status = lines.collect::<Vec<_>>().join(" ");
    let Some(pid) = pid.filter(|_| status.trim() == "ok") else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("container {cell}: {}", answer.trim()));
    };
    std::thread::spawn(move || child.wait());
    std::fs::write(format!("{dir}/holder"), pid.to_string()).map_err(|e| e.to_string())?;

    // Out to the world, through the VM.
    let n = plan.index;
    let outside = format!("c{n}");
    let mut links = vec![outside.clone()];
    links.extend((0..plan.nets.len()).map(|k| format!("c{n}n{k}")));
    std::fs::write(format!("{dir}/links"), links.join("\n")).map_err(|e| e.to_string())?;
    veth(pid, &outside, "eth0", &format!("100.64.{n}.2/24"))?;
    ip(&["addr", "add", &format!("100.64.{n}.1/24"), "dev", &outside])?;
    ip_in(pid, &["route", "add", "default", "via", &format!("100.64.{n}.1")])?;
    // And on each Docker network, over its bridge.
    for (k, (device, address)) in plan.nets.iter().enumerate() {
        let bridge = bridge(device)?;
        let outside = format!("c{n}n{k}");
        veth(pid, &outside, &format!("eth{}", k + 1), &format!("{address}/24"))?;
        ip(&["link", "set", &outside, "master", &bridge])?;
    }
    Ok(())
}

/// `net-add <VM device> <address>`: a running cell joins one more Docker
/// network, the way `start` joins it to its first ones: over that
/// network's bridge, as the next free `eth<k>` in the cell.
pub fn net_add(cell: &str, device: &str, address: &str) -> Result<Vec<u8>, String> {
    let _done = SETUP.lock().unwrap();
    if device.is_empty() || device.len() > 12 || !device.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.') {
        return Err(format!("bad device: {device}"));
    }
    address.parse::<std::net::Ipv4Addr>().map_err(|_| format!("bad address: {address}"))?;
    let pid = holder(cell)?;
    let file = format!("{}/links", dir(cell));
    let mut links: Vec<String> = std::fs::read_to_string(&file).unwrap_or_default().lines().map(String::from).collect();
    let Some(outside) = links.first().cloned() else { return Err(format!("container {cell} has no network")) };
    let k = (0..).find(|k| !links.contains(&format!("{outside}n{k}"))).unwrap_or(0);
    let bridge = bridge(device)?;
    let ours = format!("{outside}n{k}");
    veth(pid, &ours, &format!("eth{}", k + 1), &format!("{address}/24"))?;
    ip(&["link", "set", &ours, "master", &bridge])?;
    links.push(ours);
    std::fs::write(&file, links.join("\n")).map_err(|e| e.to_string())?;
    Ok(Vec::new())
}

/// `net-del <VM device>`: a running cell leaves the Docker network that
/// VM device carries; the pair of links into the cell goes with it.
pub fn net_del(cell: &str, device: &str) -> Result<Vec<u8>, String> {
    let _done = SETUP.lock().unwrap();
    let file = format!("{}/links", dir(cell));
    let mut links: Vec<String> = std::fs::read_to_string(&file).unwrap_or_default().lines().map(String::from).collect();
    let bridge = format!("br-{device}");
    let on_it = |link: &String| {
        std::fs::read_link(format!("/sys/class/net/{link}/master"))
            .is_ok_and(|master| master.file_name().is_some_and(|name| name.to_string_lossy() == bridge))
    };
    for link in links.iter().skip(1).filter(|link| on_it(link)) {
        ip(&["link", "del", link])?;
    }
    // What is left: its way out (always first), and the links still there.
    let out = links.first().cloned();
    links.retain(|link| Some(link) == out.as_ref() || std::path::Path::new(&format!("/sys/class/net/{link}")).exists());
    std::fs::write(&file, links.join("\n")).map_err(|e| e.to_string())?;
    Ok(Vec::new())
}

/// `cell-stop <id>`: end everything in the cell and let go of its disk.
pub fn stop(cell: &str) -> Result<Vec<u8>, String> {
    let _done = SETUP.lock().unwrap();
    stop_locked(cell);
    Ok(Vec::new())
}

fn stop_locked(cell: &str) {
    let (dir, group) = (dir(cell), cgroup(cell));
    let wait = |done: &dyn Fn() -> bool| {
        for _ in 0..300 {
            if done() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    let _ = std::fs::write(format!("{group}/cgroup.freeze"), "0");
    let _ = std::fs::write(format!("{group}/cgroup.kill"), "1");
    wait(&|| std::fs::read_to_string(format!("{group}/cgroup.procs")).map_or(true, |procs| procs.trim().is_empty()));
    if let Ok(pid) = holder(cell) {
        unsafe { libc::kill(pid, libc::SIGKILL) };
        wait(&|| !std::path::Path::new(&format!("/proc/{pid}/ns")).exists());
    }
    let _ = std::fs::remove_dir(&group);
    // Its veth pairs went with its network; these are in case they did not.
    for name in std::fs::read_to_string(format!("{dir}/links")).unwrap_or_default().lines() {
        if ifindex(name).is_some() {
            let _ = ip(&["link", "del", name]);
        }
    }
    // Every mount under the cell's folder, deepest first. Unmounting the
    // root disk writes out what it holds and frees its loop device.
    let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    let mut points: Vec<&str> =
        mounts.lines().filter_map(|l| l.split(' ').nth(1)).filter(|p| p.starts_with(&format!("{dir}/"))).collect();
    points.sort_by_key(|p| std::cmp::Reverse(p.len()));
    for point in points {
        let at = cstr(point);
        if unsafe { libc::umount2(at.as_ptr(), 0) } != 0 {
            crate::log(&os_err(&format!("unmount {point}")));
            unsafe { libc::umount2(at.as_ptr(), libc::MNT_DETACH) };
        }
    }
    // Only what is certain to be ours: nothing is mounted here any more.
    for name in ["hosts", "resolv.conf", "hostname"] {
        let _ = std::fs::remove_file(format!("{dir}/files/{name}"));
    }
    for name in ["holder", "loop", "links"] {
        let _ = std::fs::remove_file(format!("{dir}/{name}"));
    }
    for sub in std::fs::read_dir(format!("{dir}/vol")).into_iter().flatten().flatten() {
        let _ = std::fs::remove_dir(sub.path());
    }
    for sub in ["files", "vol", "root", ""] {
        let _ = std::fs::remove_dir(format!("{dir}/{sub}"));
    }
}

/// The holder: `init cell <id>`, with the plan on standard input. It makes
/// the cell's namespaces, process namespace included, and starts the cell's
/// first process, whose process id (in the VM) it prints. That process
/// builds the cell's file tree, says "ok", and from then on holds the
/// namespaces and reaps what is left to it, as init does. Killing it ends
/// every process in the cell.
pub fn holder_main(cell: &str) -> ! {
    let mut text = String::new();
    let _ = io::stdin().read_to_string(&mut text);
    let mut out = io::stdout();
    let fail = |out: &mut io::Stdout, e: String| -> ! {
        let _ = writeln!(out, "{e}");
        let _ = out.flush();
        std::process::exit(1)
    };
    let plan = match Plan::parse(&text) {
        Ok(plan) if plan.cell == cell => plan,
        Ok(_) => fail(&mut out, "\nthe plan is for another container".into()),
        Err(e) => fail(&mut out, format!("\n{e}")),
    };
    let flags = libc::CLONE_NEWNS | libc::CLONE_NEWUTS | libc::CLONE_NEWIPC | libc::CLONE_NEWNET | libc::CLONE_NEWPID;
    if unsafe { libc::unshare(flags) } != 0 {
        fail(&mut out, format!("\n{}", os_err("unshare")));
    }
    // The first process waits until its id is out, so that comes first.
    let mut turn = [0; 2];
    if unsafe { libc::pipe(turn.as_mut_ptr()) } != 0 {
        fail(&mut out, format!("\n{}", os_err("pipe")));
    }
    let first = unsafe { libc::fork() };
    if first < 0 {
        fail(&mut out, format!("\n{}", os_err("fork")));
    }
    let quiet = || unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        for fd in 0..3 {
            libc::dup2(null, fd);
        }
    };
    if first > 0 {
        let _ = writeln!(out, "{first}");
        let _ = out.flush();
        unsafe { libc::close(turn[1]) };
        quiet();
        let mut status = 0;
        unsafe { libc::waitpid(first, &mut status, 0) };
        std::process::exit(0);
    }
    unsafe {
        libc::close(turn[1]);
        let mut byte = 0u8;
        libc::read(turn[0], (&mut byte as *mut u8).cast(), 1);
        libc::close(turn[0]);
    }
    if let Err(e) = build(&plan) {
        fail(&mut out, e);
    }
    let _ = out.write_all(b"ok\n");
    let _ = out.flush();
    quiet();
    unsafe {
        libc::setsid();
        // Init of the cell's processes: orphans come here to be reaped.
        extern "C" fn nothing(_: libc::c_int) {}
        libc::signal(libc::SIGCHLD, nothing as *const () as libc::sighandler_t);
        loop {
            let mut status = 0;
            while libc::waitpid(-1, &mut status, libc::WNOHANG) > 0 {}
            libc::pause();
        }
    }
}

fn mount(source: &str, target: &str, fstype: &str, flags: libc::c_ulong, data: &str) -> Result<(), String> {
    let (source, target_c, fstype, data) = (cstr(source), cstr(target), cstr(fstype), cstr(data));
    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            target_c.as_ptr(),
            if fstype.is_empty() { std::ptr::null() } else { fstype.as_ptr() },
            flags,
            if data.is_empty() { std::ptr::null() } else { data.as_ptr().cast() },
        )
    };
    match rc {
        0 => Ok(()),
        _ => Err(os_err(&format!("mount {}", target))),
    }
}

fn remount_read_only(target: &str) -> Result<(), String> {
    let flags = libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV;
    match unsafe { libc::mount(std::ptr::null(), cstr(target).as_ptr(), std::ptr::null(), flags, std::ptr::null()) } {
        0 => Ok(()),
        _ => Err(os_err(&format!("read-only {target}"))),
    }
}

/// A file or folder at `path` to mount over, like the source.
fn mount_point(path: &str, folder: bool) -> Result<(), String> {
    let at = std::path::Path::new(path);
    if folder {
        return std::fs::create_dir_all(at).map_err(|e| format!("{path}: {e}"));
    }
    if !at.exists() {
        if let Some(parent) = at.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{path}: {e}"))?;
        }
        File::create(at).map_err(|e| format!("{path}: {e}"))?;
    }
    Ok(())
}

/// A handle on a path, for use once the path is out of reach.
fn hold(path: &str) -> Result<OwnedFd, String> {
    let fd = unsafe { libc::open(cstr(path).as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(os_err(path));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// What a held path is called from inside the cell (its /proc is mounted).
fn via(fd: &OwnedFd) -> String {
    format!("/proc/self/fd/{}", fd.as_raw_fd())
}

/// In the cell's first process, in its new namespaces: make the root disk
/// the root, then build the file tree on it.
///
/// Every path in the image is followed only once the disk is the root, so
/// that a link in the image cannot lead a mount, or a copy, elsewhere in
/// the VM. What is mounted from outside (volumes, Mac folders, the files
/// Portal keeps) is held open beforehand and reached through /proc.
fn build(plan: &Plan) -> Result<(), String> {
    use std::os::unix::fs::{chown, symlink, MetadataExt};
    mount("", "/", "", libc::MS_REC | libc::MS_PRIVATE, "")?;
    let name = plan.hostname.as_bytes();
    if unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) } != 0 {
        return Err(os_err("hostname"));
    }
    crate::loopback_up();
    let (dir, root) = (dir(&plan.cell), root(&plan.cell));
    let sources = plan
        .mounts
        .iter()
        .map(|m| match m {
            Mount::Volume { source, .. } | Mount::Bind { source, .. } => hold(source).map(Some),
            Mount::Tmpfs { .. } => Ok(None),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let kept = ["hosts", "resolv.conf", "hostname"].map(|name| (name, hold(&format!("{dir}/files/{name}"))));

    // The root disk moves over the VM's `/` in this namespace and becomes
    // the root. (pivot_root refuses: the VM's root is its initramfs.) What
    // was under it stays covered: `..` from the top of a mount leads to
    // where it is mounted, and from there back up into it. Commands that
    // join later get it as their root too, as the topmost mount on `/`.
    let root_c = cstr(&root);
    unsafe {
        if libc::chdir(root_c.as_ptr()) != 0
            || libc::mount(c".".as_ptr(), c"/".as_ptr(), std::ptr::null(), libc::MS_MOVE, std::ptr::null()) != 0
            || libc::chroot(c".".as_ptr()) != 0
            || libc::chdir(c"/".as_ptr()) != 0
        {
            return Err(os_err("enter the root"));
        }
    }

    // The kernel's interfaces, with what a container must not change
    // read-only, as Docker has them. /proc first: it shows this cell's
    // processes only, and the held paths are reached through it.
    let quiet = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    for sub in ["/proc", "/sys", "/dev", "/etc"] {
        let _ = std::fs::create_dir_all(sub);
    }
    mount("proc", "/proc", "proc", quiet, "")?;

    for (m, source) in plan.mounts.iter().zip(&sources) {
        match (m, source) {
            (Mount::Volume { target, read_only, .. }, Some(source)) => {
                let source = via(source);
                let empty = std::fs::read_dir(&source).is_ok_and(|mut entries| entries.next().is_none());
                if let (true, Ok(meta)) = (empty, std::fs::metadata(target)) {
                    if meta.is_dir() {
                        crate::copy_tree(std::path::Path::new(target), std::path::Path::new(&source));
                        let _ = chown(&source, Some(meta.uid()), Some(meta.gid()));
                        let _ = std::fs::set_permissions(&source, meta.permissions());
                    }
                }
                mount_point(target, true)?;
                mount(&source, target, "", libc::MS_BIND, "")?;
                if *read_only {
                    remount_read_only(target)?;
                }
            }
            (Mount::Bind { target, read_only, .. }, Some(source)) => {
                let source = via(source);
                mount_point(target, std::path::Path::new(&source).is_dir())?;
                mount(&source, target, "", libc::MS_BIND | libc::MS_REC, "")?;
                if *read_only {
                    remount_read_only(target)?;
                }
            }
            (Mount::Tmpfs { target }, _) => {
                mount_point(target, true)?;
                mount("tmpfs", target, "tmpfs", libc::MS_NOSUID | libc::MS_NODEV, "mode=1777")?;
            }
            _ => {}
        }
    }

    for path in ["/proc/sys", "/proc/sysrq-trigger", "/proc/irq", "/proc/bus"] {
        if std::path::Path::new(path).exists() {
            mount(path, path, "", libc::MS_BIND, "")?;
            remount_read_only(path)?;
        }
    }
    mount("sysfs", "/sys", "sysfs", quiet | libc::MS_RDONLY, "")?;
    if std::path::Path::new("/sys/fs/cgroup").is_dir() {
        mount("cgroup2", "/sys/fs/cgroup", "cgroup2", quiet | libc::MS_RDONLY, "")?;
    }
    mount("tmpfs", "/dev", "tmpfs", libc::MS_NOSUID | libc::MS_NOEXEC, "mode=755,size=65536k")?;
    for (name, major, minor) in
        [("null", 1, 3), ("zero", 1, 5), ("full", 1, 7), ("random", 1, 8), ("urandom", 1, 9), ("tty", 5, 0)]
    {
        let path = cstr(&format!("/dev/{name}"));
        if unsafe { libc::mknod(path.as_ptr(), libc::S_IFCHR | 0o666, libc::makedev(major, minor)) } != 0 {
            return Err(os_err(&format!("/dev/{name}")));
        }
        unsafe { libc::chmod(path.as_ptr(), 0o666) };
    }
    for sub in ["/dev/pts", "/dev/shm", "/dev/mqueue"] {
        let _ = std::fs::create_dir_all(sub);
    }
    mount(
        "devpts",
        "/dev/pts",
        "devpts",
        libc::MS_NOSUID | libc::MS_NOEXEC,
        "newinstance,ptmxmode=0666,mode=0620,gid=5",
    )?;
    // Docker's: --shm-size, else 64 MB.
    let shm = plan.shm.unwrap_or(64 << 20);
    mount("shm", "/dev/shm", "tmpfs", quiet, &format!("mode=1777,size={shm}"))?;
    let _ = mount("mqueue", "/dev/mqueue", "mqueue", quiet, "");
    for (link, target) in [
        ("ptmx", "pts/ptmx"),
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        let _ = symlink(target, format!("/dev/{link}"));
    }
    // The files Portal keeps current, from outside the root: they stay
    // writable for Portal when the root is not.
    for (name, held) in kept {
        let held = held?;
        let target = format!("/etc/{name}");
        if std::fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_symlink()) {
            let _ = std::fs::remove_file(&target);
        }
        mount_point(&target, false)?;
        mount(&via(&held), &target, "", libc::MS_BIND, "")?;
    }
    if plan.readonly {
        remount_read_only("/")?;
    }
    Ok(())
}

/// Open a path in a cell as the cell sees it: its mounts, and links that
/// resolve inside its root, never out of it.
pub fn open_in(cell: &str, path: &str, flags: libc::c_int) -> Result<File, String> {
    const SYS_OPENAT2: libc::c_long = 437;
    const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
    const RESOLVE_IN_ROOT: u64 = 0x10;
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let root = File::open(format!("/proc/{}/root", holder(cell)?)).map_err(|e| format!("{cell}: {e}"))?;
    let how =
        OpenHow { flags: (flags | libc::O_CLOEXEC) as u64, mode: 0, resolve: RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS };
    let path_c = cstr(if path.trim_start_matches('/').is_empty() { "." } else { path.trim_start_matches('/') });
    let fd = unsafe {
        libc::syscall(
            SYS_OPENAT2,
            root.as_raw_fd(),
            path_c.as_ptr(),
            &how as *const OpenHow,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        return Err(os_err(path));
    }
    Ok(unsafe { File::from_raw_fd(fd as libc::c_int) })
}

/// A text file in a cell (see `open_in`), empty if it cannot be read.
pub fn read_in(cell: &str, path: &str) -> String {
    let mut text = String::new();
    if let Ok(mut file) = open_in(cell, path, libc::O_RDONLY) {
        let _ = file.read_to_string(&mut text);
    }
    text
}

/// `stat` (see `crate::control`) of a path in a cell, the path itself not
/// followed if it is a link.
pub fn stat_in(cell: &str, path: &str) -> Vec<u8> {
    let trimmed = path.trim_end_matches('/');
    let (parent, name) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
    let Ok(dir) = open_in(cell, if parent.is_empty() { "/" } else { parent }, libc::O_PATH | libc::O_DIRECTORY) else {
        return Vec::new();
    };
    let name_c = cstr(if name.is_empty() { "." } else { name });
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir.as_raw_fd(), name_c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Vec::new();
    }
    let mut target = String::new();
    if st.st_mode & libc::S_IFMT == libc::S_IFLNK {
        let mut buf = [0u8; 4096];
        let n = unsafe { libc::readlinkat(dir.as_raw_fd(), name_c.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            target = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
        }
    }
    format!("{} {:o} {} {target}", st.st_size, st.st_mode, st.st_mtime).into_bytes()
}

/// The cell's processes.
pub fn pids(cell: &str) -> Vec<u32> {
    let procs = std::fs::read_to_string(format!("{}/cgroup.procs", cgroup(cell))).unwrap_or_default();
    procs.lines().filter_map(|l| l.trim().parse().ok()).collect()
}

/// `pause` / `unpause`: the cell stands still, or goes on.
pub fn freeze(cell: &str, on: bool) -> Result<Vec<u8>, String> {
    holder(cell)?;
    let group = cgroup(cell);
    std::fs::write(format!("{group}/cgroup.freeze"), if on { "1" } else { "0" }).map_err(|e| format!("freeze: {e}"))?;
    // Frozen once every process in it is.
    for _ in 0..300 {
        let events = std::fs::read_to_string(format!("{group}/cgroup.events")).unwrap_or_default();
        if events.lines().any(|l| l == if on { "frozen 1" } else { "frozen 0" }) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(Vec::new())
}

/// Write out what the cell's root disk holds in memory.
pub fn flush(cell: &str) -> Result<Vec<u8>, String> {
    let root = File::open(root(cell)).map_err(|e| e.to_string())?;
    unsafe { libc::syncfs(root.as_raw_fd()) };
    Ok(Vec::new())
}

/// What the cell uses, in the form of `crate::usage`.
pub fn usage(cell: &str) -> Result<String, String> {
    let pid = holder(cell)?;
    let group = cgroup(cell);
    let read = |path: String| std::fs::read_to_string(path).unwrap_or_default();
    let field = |text: &str, name: &str| {
        text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.trim().parse::<u64>().ok()).unwrap_or(0)
    };
    let mut out = String::new();
    let cpu = read(format!("{group}/cpu.stat"));
    let (all, cpus) = crate::cpu_time();
    out += &format!(
        "cpu {} {all} {} {} {cpus}\n",
        field(&cpu, "usage_usec") * 1000,
        field(&cpu, "user_usec") * 1000,
        field(&cpu, "system_usec") * 1000
    );
    let memory = read(format!("{group}/memory.stat"));
    let current = read(format!("{group}/memory.current")).trim().parse::<u64>().unwrap_or(0);
    let limit = read(format!("{group}/memory.max")).trim().parse::<u64>().unwrap_or_else(|_| crate::memory_total());
    out += &format!(
        "mem {limit} {} {}\n",
        current.saturating_sub(field(&memory, "inactive_file")),
        field(&memory, "file")
    );
    out += &format!("pids {}\n", read(format!("{group}/pids.current")).trim());
    // Its processes any OOM killer took: its own limit's, or the VM's.
    out += &format!("oom {}\n", field(&read(format!("{group}/memory.events")), "oom_kill"));
    for line in read(format!("/proc/{pid}/net/dev")).lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else { continue };
        let n: Vec<u64> = rest.split_whitespace().map(|f| f.parse().unwrap_or(0)).collect();
        if name.trim() != "lo" && n.len() >= 12 {
            out += &format!(
                "net {} {} {} {} {} {} {} {} {}\n",
                name.trim(),
                n[0],
                n[1],
                n[2],
                n[3],
                n[8],
                n[9],
                n[10],
                n[11]
            );
        }
    }
    let device = read(format!("{}/loop", dir(cell)));
    if let Some(name) = device.trim().strip_prefix("/dev/") {
        let numbers = read(format!("/sys/block/{name}/dev"));
        let stat: Vec<u64> =
            read(format!("/sys/block/{name}/stat")).split_whitespace().map(|f| f.parse().unwrap_or(0)).collect();
        if let (Some((major, minor)), true) = (numbers.trim().split_once(':'), stat.len() >= 7) {
            out += &format!("disk {major} {minor} {} {}\n", stat[2] * 512, stat[6] * 512);
        }
    }
    Ok(out)
}

/// nftables, spoken directly: the VM has no `nft` program.
mod nft {
    const NLA_F_NESTED: u16 = 0x8000;
    const NFNL_SUBSYS_NFTABLES: u16 = 10;
    const NFT_MSG_NEWTABLE: u16 = 0;
    const NFT_MSG_NEWCHAIN: u16 = 3;
    const NFT_MSG_NEWRULE: u16 = 6;
    const NFPROTO_IPV4: u8 = 2;
    const NF_INET_FORWARD: u32 = 2;
    const NF_INET_POST_ROUTING: u32 = 4;
    const NFT_META_IIF: u32 = 4;
    const NFT_META_OIF: u32 = 5;
    const TABLE: &str = "portal";

    fn attr(buf: &mut Vec<u8>, kind: u16, data: &[u8]) {
        buf.extend_from_slice(&((4 + data.len()) as u16).to_ne_bytes());
        buf.extend_from_slice(&kind.to_ne_bytes());
        buf.extend_from_slice(data);
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
    }

    fn nested(buf: &mut Vec<u8>, kind: u16, inner: impl FnOnce(&mut Vec<u8>)) {
        let start = buf.len();
        buf.extend_from_slice(&[0; 4]);
        inner(buf);
        let len = (buf.len() - start) as u16;
        buf[start..start + 2].copy_from_slice(&len.to_ne_bytes());
        buf[start + 2..start + 4].copy_from_slice(&(kind | NLA_F_NESTED).to_ne_bytes());
    }

    fn text(s: &str) -> Vec<u8> {
        [s.as_bytes(), &[0]].concat()
    }

    fn be32(v: u32) -> [u8; 4] {
        v.to_be_bytes()
    }

    fn message(out: &mut Vec<u8>, kind: u16, flags: u16, seq: u32, family: u8, res_id: u16, body: &[u8]) {
        out.extend_from_slice(&((16 + 4 + body.len()) as u32).to_ne_bytes());
        out.extend_from_slice(&kind.to_ne_bytes());
        out.extend_from_slice(&flags.to_ne_bytes());
        out.extend_from_slice(&seq.to_ne_bytes());
        out.extend_from_slice(&0u32.to_ne_bytes());
        out.extend_from_slice(&[family, 0]);
        out.extend_from_slice(&res_id.to_be_bytes());
        out.extend_from_slice(body);
    }

    type Fill<'a> = dyn Fn(&mut Vec<u8>) + 'a;
    fn expr(buf: &mut Vec<u8>, name: &str, data: Option<&Fill<'_>>) {
        nested(buf, 1, |b| {
            attr(b, 1, &text(name));
            if let Some(data) = data {
                nested(b, 2, |b| data(b));
            }
        });
    }

    /// meta <key> == <interface index>
    fn interface_is(buf: &mut Vec<u8>, key: u32, index: u32) {
        expr(
            buf,
            "meta",
            Some(&|b: &mut Vec<u8>| {
                attr(b, 2, &be32(key));
                attr(b, 1, &be32(1));
            }),
        );
        expr(
            buf,
            "cmp",
            Some(&|b: &mut Vec<u8>| {
                attr(b, 1, &be32(1));
                attr(b, 2, &be32(0));
                nested(b, 3, |b| attr(b, 1, &index.to_ne_bytes()));
            }),
        );
    }

    /// ct state established,related: replies to connections from inside,
    /// not new ones from outside.
    fn answers_only(buf: &mut Vec<u8>) {
        const NFT_CT_STATE: u32 = 0;
        // NF_CT_STATE_BIT: 1 << (state + 1); established is 0, related 1.
        const ESTABLISHED_OR_RELATED: u32 = 1 << 1 | 1 << 2;
        expr(
            buf,
            "ct",
            Some(&|b: &mut Vec<u8>| {
                attr(b, 1, &be32(1)); // into register 1
                attr(b, 2, &be32(NFT_CT_STATE));
            }),
        );
        expr(
            buf,
            "bitwise",
            Some(&|b: &mut Vec<u8>| {
                attr(b, 1, &be32(1));
                attr(b, 2, &be32(1));
                attr(b, 3, &be32(4));
                nested(b, 4, |b| attr(b, 1, &ESTABLISHED_OR_RELATED.to_ne_bytes()));
                nested(b, 5, |b| attr(b, 1, &0u32.to_ne_bytes()));
            }),
        );
        expr(
            buf,
            "cmp",
            Some(&|b: &mut Vec<u8>| {
                attr(b, 1, &be32(1));
                attr(b, 2, &be32(1)); // !=
                nested(b, 3, |b| attr(b, 1, &0u32.to_ne_bytes()));
            }),
        );
    }

    fn accept(buf: &mut Vec<u8>) {
        expr(
            buf,
            "immediate",
            Some(&|b: &mut Vec<u8>| {
                attr(b, 1, &be32(0));
                nested(b, 2, |b| nested(b, 2, |b| attr(b, 1, &be32(1))));
            }),
        );
    }

    fn chain(name: &str, hook: u32, priority: i32, kind: &str, accept_by_default: bool) -> Vec<u8> {
        let mut b = Vec::new();
        attr(&mut b, 1, &text(TABLE));
        attr(&mut b, 3, &text(name));
        nested(&mut b, 4, |b| {
            attr(b, 1, &be32(hook));
            attr(b, 2, &(priority as u32).to_be_bytes());
        });
        attr(&mut b, 5, &be32(u32::from(accept_by_default)));
        attr(&mut b, 7, &text(kind));
        b
    }

    fn rule(chain: &str, exprs: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut b = Vec::new();
        attr(&mut b, 1, &text(TABLE));
        attr(&mut b, 2, &text(chain));
        nested(&mut b, 4, exprs);
        b
    }

    /// Cells get out through `eth0` (its interface index), under the VM's
    /// address; anything else the VM would route between them is dropped.
    pub fn route_out(eth0: u32) -> Result<(), String> {
        const REQUEST: u16 = 1;
        const ACK: u16 = 4;
        const CREATE: u16 = 0x400;
        const APPEND: u16 = 0x800;
        let kind = |msg: u16| NFNL_SUBSYS_NFTABLES << 8 | msg;
        let mut table = Vec::new();
        attr(&mut table, 1, &text(TABLE));
        let parts: Vec<(u16, u16, Vec<u8>)> = vec![
            (kind(NFT_MSG_NEWTABLE), CREATE, table),
            (kind(NFT_MSG_NEWCHAIN), CREATE, chain("out", NF_INET_POST_ROUTING, 100, "nat", true)),
            (kind(NFT_MSG_NEWCHAIN), CREATE, chain("forward", NF_INET_FORWARD, 0, "filter", false)),
            (
                kind(NFT_MSG_NEWRULE),
                CREATE | APPEND,
                rule("out", |b| {
                    interface_is(b, NFT_META_OIF, eth0);
                    expr(b, "masq", None);
                }),
            ),
            (
                kind(NFT_MSG_NEWRULE),
                CREATE | APPEND,
                rule("forward", |b| {
                    interface_is(b, NFT_META_OIF, eth0);
                    accept(b);
                }),
            ),
            // From outside, only what answers a cell: nothing on the Mac's
            // network can open a connection to one that way.
            (
                kind(NFT_MSG_NEWRULE),
                CREATE | APPEND,
                rule("forward", |b| {
                    interface_is(b, NFT_META_IIF, eth0);
                    answers_only(b);
                    accept(b);
                }),
            ),
        ];
        let mut batch = Vec::new();
        message(&mut batch, 0x10, REQUEST, 0, 0, NFNL_SUBSYS_NFTABLES, &[]);
        for (seq, (kind, flags, body)) in parts.iter().enumerate() {
            message(&mut batch, *kind, REQUEST | ACK | flags, seq as u32 + 1, NFPROTO_IPV4, 0, body);
        }
        message(&mut batch, 0x11, REQUEST, parts.len() as u32 + 1, 0, NFNL_SUBSYS_NFTABLES, &[]);

        let fd =
            unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_NETFILTER) };
        if fd < 0 {
            return Err(super::os_err("nftables"));
        }
        let socket = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
        let timeout = libc::timeval { tv_sec: 2, tv_usec: 0 };
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                &timeout as *const _ as *const _,
                std::mem::size_of::<libc::timeval>() as _,
            );
            let mut kernel: libc::sockaddr_nl = std::mem::zeroed();
            kernel.nl_family = libc::AF_NETLINK as _;
            if libc::sendto(
                fd,
                batch.as_ptr().cast(),
                batch.len(),
                0,
                &kernel as *const _ as *const _,
                std::mem::size_of::<libc::sockaddr_nl>() as _,
            ) < 0
            {
                return Err(super::os_err("nftables"));
            }
        }
        // One acknowledgement per message, each an error code (0: done).
        let mut acknowledged = 0;
        let mut buf = vec![0u8; 65536];
        while acknowledged < parts.len() {
            let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n <= 0 {
                return Err(super::os_err("nftables: no answer"));
            }
            let mut at = 0;
            while at + 20 <= n as usize {
                let len = u32::from_ne_bytes(buf[at..at + 4].try_into().unwrap()) as usize;
                let kind = u16::from_ne_bytes(buf[at + 4..at + 6].try_into().unwrap());
                if kind == 2 {
                    let code = i32::from_ne_bytes(buf[at + 16..at + 20].try_into().unwrap());
                    if code != 0 {
                        return Err(format!("nftables: {}", std::io::Error::from_raw_os_error(-code)));
                    }
                    acknowledged += 1;
                }
                if len < 16 {
                    break;
                }
                at += (len + 3) & !3;
            }
        }
        drop(socket);
        Ok(())
    }
}
