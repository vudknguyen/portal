//! Portal guest agent. Runs as /init from the initramfs.
//!
//! PID 1 sets the system up, forks the agent, then only reaps orphans; when
//! the agent exits the VM powers off. The agent listens on vsock for
//! sessions (see portal-proto) and holds one "ready" connection to the host.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use portal_proto as proto;

mod cell;
mod ninep;

const HOST_CID: u32 = 2;
const FIFREEZE: libc::c_ulong = 0xC004_5877;
const FITHAW: libc::c_ulong = 0xC004_5878;

/// FITRIM, with the range it takes: `_IOWR('X', 121, struct fstrim_range)`.
const FITRIM: libc::c_ulong = 0xC018_5879;
#[repr(C)]
struct TrimRange {
    start: u64,
    len: u64,
    minlen: u64,
}

/// Trim every filesystem on a disk this VM writes to: its own disks and the
/// loop-mounted ones (containers' roots in a stack's VM, volumes). A deleted
/// file's blocks stay taken in the disk's file on the Mac until then. The
/// total trimmed; filesystems that cannot be trimmed are passed over.
fn discard() -> u64 {
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let mut seen: Vec<&str> = Vec::new();
    let mut total = 0;
    for line in mounts.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let [source, target, _, options, ..] = fields[..] else { continue };
        let disk = source.starts_with("/dev/vd") || source.starts_with("/dev/loop");
        // Paths with spaces are escaped (\040) here; none of ours have them.
        if !disk || target.contains('\\') || !options.split(',').any(|o| o == "rw") || seen.contains(&source) {
            continue;
        }
        seen.push(source);
        let Ok(dir) = File::open(target) else { continue };
        // Blocks a delete freed are not trimmed while the journal still
        // holds that delete: commit it first.
        unsafe { libc::syncfs(dir.as_raw_fd()) };
        let mut range = TrimRange { start: 0, len: u64::MAX, minlen: 0 };
        if unsafe { libc::ioctl(dir.as_raw_fd(), FITRIM as _, &mut range) } == 0 {
            total += range.len;
        }
    }
    total
}

fn log(msg: &str) {
    if let Ok(mut c) = File::options().write(true).open(dev("console")) {
        let _ = writeln!(c, "[guest] {msg}");
    }
}

fn mount(src: &std::ffi::CStr, dir: &std::ffi::CStr, fstype: &std::ffi::CStr) {
    unsafe {
        libc::mkdir(dir.as_ptr(), 0o755);
        libc::mount(src.as_ptr(), dir.as_ptr(), fstype.as_ptr(), 0, std::ptr::null());
    }
}

fn load_module(name: &str) {
    let path = format!("/modules/{name}.ko");
    match File::open(&path) {
        Ok(f) => {
            let rc = unsafe { libc::syscall(libc::SYS_finit_module, f.as_raw_fd(), c"".as_ptr(), 0) };
            if rc != 0 {
                log(&format!("finit_module {name}: {}", std::io::Error::last_os_error()));
            }
        }
        Err(e) => log(&format!("{path}: {e}")),
    }
}

/// /modules/order lists "<group> <module>" in load order. Groups other than
/// `core` are loaded only when the VM was configured to need them.
fn load_group(group: &str) {
    let order = std::fs::read_to_string("/modules/order").unwrap_or_default();
    for line in order.lines() {
        if let Some((g, name)) = line.split_once(' ') {
            if g == group {
                load_module(name);
            }
        }
    }
}

/// Every value of `key=` on the kernel command line.
fn boot_options(key: &str) -> Vec<String> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    cmdline.split_whitespace().filter_map(|w| w.strip_prefix(key)?.strip_prefix('=').map(String::from)).collect()
}

/// Mount host folders shared into this VM. Each option is `tag:ro|rw:/path`.
/// Runs after the root switch so paths land in the image; the driver must
/// already be loaded, since the modules live in the initramfs.
fn mount_shares() {
    let shares = boot_options("portal.mount");
    for share in shares {
        let mut parts = share.splitn(3, ':');
        let (Some(tag), Some(mode), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            log(&format!("bad portal.mount option: {share}"));
            continue;
        };
        let _ = std::fs::create_dir_all(path);
        let flags = if mode == "ro" { libc::MS_RDONLY } else { 0 };
        let rc = unsafe {
            libc::mount(cstr(tag).as_ptr(), cstr(path).as_ptr(), c"virtiofs".as_ptr(), flags, std::ptr::null())
        };
        if rc != 0 {
            log(&format!("mount {path}: {}", std::io::Error::last_os_error()));
        }
    }
}

/// Have x86-64 programs run by Rosetta, which the host shares as `rosetta`.
/// The kernel opens the translator once, here (flag F), and keeps it: so it
/// serves every root and cell in this VM, and neither mount stays behind
/// for the container to see. Flag C runs set-user-ID programs as such.
/// The registration lives as long as the binfmt_misc filesystem, so the
/// agent keeps a handle on it after taking it out of sight.
fn register_rosetta() -> Result<(), String> {
    const AT: &std::ffi::CStr = c"/run/.portal-rosetta";
    const MISC: &std::ffi::CStr = c"/proc/sys/fs/binfmt_misc";
    // An x86-64 ELF executable or shared object: class 64, little-endian,
    // version 1, type 2 or 3, machine 0x3e.
    const RULE: &str = ":rosetta:M::\\x7fELF\\x02\\x01\\x01\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x02\\x00\\x3e\\x00:\\xff\\xff\\xff\\xff\\xff\\xfe\\xfe\\x00\\xff\\xff\\xff\\xff\\xff\\xff\\xff\\xff\\xfe\\xff\\xff\\xff:/run/.portal-rosetta/rosetta:CF";
    let err = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
    let _ = std::fs::create_dir_all("/run/.portal-rosetta");
    unsafe {
        if libc::mount(c"rosetta".as_ptr(), AT.as_ptr(), c"virtiofs".as_ptr(), libc::MS_RDONLY, std::ptr::null()) != 0 {
            return Err(err("mount the Rosetta share"));
        }
        let misc_mounted =
            libc::mount(c"binfmt_misc".as_ptr(), MISC.as_ptr(), c"binfmt_misc".as_ptr(), 0, std::ptr::null()) == 0;
        let registered =
            std::fs::write("/proc/sys/fs/binfmt_misc/register", RULE).map_err(|e| format!("register: {e}"));
        if misc_mounted {
            let held = libc::open(MISC.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC);
            if held >= 0 {
                libc::umount2(MISC.as_ptr(), libc::MNT_DETACH);
            }
        }
        libc::umount2(AT.as_ptr(), libc::MNT_DETACH);
        let _ = std::fs::remove_dir("/run/.portal-rosetta");
        registered
    }
}

/// Copy a directory's contents, keeping owners, modes and symbolic links.
/// Anything else (devices, sockets) is left out.
fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    use std::os::unix::fs::{chown, lchown, symlink, MetadataExt};
    for entry in std::fs::read_dir(from).into_iter().flatten().flatten() {
        let (source, dest) = (entry.path(), to.join(entry.file_name()));
        let Ok(meta) = std::fs::symlink_metadata(&source) else { continue };
        let kind = meta.file_type();
        if kind.is_symlink() {
            if let Ok(link) = std::fs::read_link(&source) {
                let _ = symlink(link, &dest);
                let _ = lchown(&dest, Some(meta.uid()), Some(meta.gid()));
            }
        } else if kind.is_dir() {
            let _ = std::fs::create_dir(&dest);
            copy_tree(&source, &dest);
            let _ = chown(&dest, Some(meta.uid()), Some(meta.gid()));
            let _ = std::fs::set_permissions(&dest, meta.permissions());
        } else if kind.is_file() {
            let _ = std::fs::copy(&source, &dest);
            let _ = chown(&dest, Some(meta.uid()), Some(meta.gid()));
            let _ = std::fs::set_permissions(&dest, meta.permissions());
        }
    }
}

/// Put a mounted volume, which is at `stage`, where the container expects
/// it. As Docker does, a volume that is still empty first receives what the
/// image has at that path, with the directory's owner and mode, so that a
/// program which expects its own files there finds them.
///
/// The stage then leaves the file tree. What is returned still reaches the
/// volume, writable whatever `read_only` says, past anything mounted inside
/// it at `path`; nothing the container runs can.
fn place_volume(stage: &str, path: &str, read_only: bool) -> Result<std::os::fd::OwnedFd, String> {
    use std::os::unix::fs::{chown, MetadataExt};
    let os_err = |what: &str| format!("{what} {path}: {}", std::io::Error::last_os_error());
    let target = std::path::Path::new(path);
    let empty = std::fs::read_dir(stage).is_ok_and(|mut entries| entries.next().is_none());
    if let (true, Ok(meta)) = (empty, std::fs::metadata(target)) {
        if meta.is_dir() {
            copy_tree(target, std::path::Path::new(stage));
            let _ = chown(stage, Some(meta.uid()), Some(meta.gid()));
            let _ = std::fs::set_permissions(stage, meta.permissions());
        }
    }
    let _ = std::fs::create_dir_all(target);
    let (stage_c, path_c) = (cstr(stage), cstr(path));
    if unsafe { libc::mount(stage_c.as_ptr(), path_c.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null()) } != 0
    {
        return Err(os_err("mount volume at"));
    }
    let flags = libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOATIME | libc::MS_NODEV;
    if read_only
        && unsafe { libc::mount(std::ptr::null(), path_c.as_ptr(), std::ptr::null(), flags, std::ptr::null()) } != 0
    {
        return Err(os_err("make read-only the volume at"));
    }
    let root =
        unsafe { libc::open(stage_c.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if root < 0 {
        return Err(os_err("open volume at"));
    }
    unsafe { libc::umount2(stage_c.as_ptr(), libc::MNT_DETACH) };
    let _ = std::fs::remove_dir(stage);
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(root) })
}

/// The volumes whose disks this VM has, by the path each is mounted at
/// (see `place_volume`). Other containers are served from these.
static VOLUMES: Mutex<Vec<(String, std::os::fd::OwnedFd)>> = Mutex::new(Vec::new());

/// A volume of this VM's, for use apart from the container's own mount.
fn volume(path: &str) -> Result<std::os::fd::OwnedFd, String> {
    let volumes = VOLUMES.lock().unwrap();
    let held = volumes.iter().find(|(at, _)| at == path).ok_or(format!("no volume at {path}"))?;
    held.1.try_clone().map_err(|e| e.to_string())
}

/// Mount volume disks. Each option is `device:ro|rw:/path`.
fn mount_volumes() {
    for (n, option) in boot_options("portal.volume").iter().enumerate() {
        let mut parts = option.splitn(3, ':');
        let (Some(device), Some(mode), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            log(&format!("bad portal.volume option: {option}"));
            continue;
        };
        let stage = format!("/run/portal-volume-{n}");
        let _ = std::fs::create_dir_all(&stage);
        let (device, stage_c) = (cstr(&format!("/dev/{device}")), cstr(&stage));
        // The device shows up shortly after its driver loads.
        let mounted = (0..4000).any(|_| {
            let rc = unsafe {
                libc::mount(
                    device.as_ptr(),
                    stage_c.as_ptr(),
                    c"ext4".as_ptr(),
                    libc::MS_NOATIME | libc::MS_NODEV,
                    std::ptr::null(),
                )
            };
            if rc != 0 {
                std::thread::sleep(std::time::Duration::from_micros(250));
            }
            rc == 0
        });
        if !mounted {
            log(&format!("volume for {path}: {}", std::io::Error::last_os_error()));
            continue;
        }
        // A freshly formatted disk has this one folder, which programs that
        // insist on an empty data folder (Postgres) trip over.
        let _ = std::fs::remove_dir(format!("{stage}/lost+found"));
        // Device files on a volume open nothing, here or in a container the
        // volume is passed on to: one container must not hand another a way
        // to its disks.
        match place_volume(&stage, path, mode == "ro") {
            Ok(root) => VOLUMES.lock().unwrap().push((path.to_string(), root)),
            Err(e) => log(&e),
        }
    }
}

/// How each volume from another VM fared, by the path it was to appear at.
static REMOTE: Mutex<Vec<(String, Result<(), String>)>> = Mutex::new(Vec::new());

/// Mount a volume whose disk is in another container's VM. `conn` reaches
/// that VM's file server (see `ninep`), and from here on belongs to the
/// kernel's 9P client. The outcome is kept for the `mounted` control
/// command, as the connection can no longer carry a reply.
fn mount_remote(conn: File, read_only: bool, path: &str) {
    static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let stage = format!("/run/portal-remote-{}", COUNT.fetch_add(1, Ordering::Relaxed));
    let _ = std::fs::create_dir_all(&stage);
    let fd = conn.as_raw_fd();
    // No copy of the contents is kept here beyond what a writable memory
    // map needs: the other containers must see every write. A program
    // waiting for a file lock asks again every second.
    let options =
        cstr(&format!("trans=fd,rfdno={fd},wfdno={fd},version=9p2000.L,cache=mmap,msize=1048576,locktimeout=1"));
    let rc = unsafe {
        libc::mount(
            c"portal".as_ptr(),
            cstr(&stage).as_ptr(),
            c"9p".as_ptr(),
            libc::MS_NOATIME | libc::MS_NODEV,
            options.as_ptr().cast(),
        )
    };
    let outcome = match rc {
        0 => place_volume(&stage, path, read_only).map(drop),
        _ => Err(format!("mount volume at {path}: {}", std::io::Error::last_os_error())),
    };
    if let Err(e) = &outcome {
        log(e);
    }
    REMOTE.lock().unwrap().push((path.to_string(), outcome));
}

/// Memory-backed folders. Each `portal.tmpfs` option is a path.
fn mount_tmpfs() {
    for path in boot_options("portal.tmpfs") {
        let _ = std::fs::create_dir_all(&path);
        let rc = unsafe {
            libc::mount(c"tmpfs".as_ptr(), cstr(&path).as_ptr(), c"tmpfs".as_ptr(), 0, c"mode=1777".as_ptr().cast())
        };
        if rc != 0 {
            log(&format!("tmpfs at {path}: {}", std::io::Error::last_os_error()));
        }
    }
}

/// Make single files appear at other paths. Each option is
/// `ro|rw:/source:/path`, the source being a file in a shared folder: a
/// host folder can only be shared whole, so a single file is shared through
/// a folder that holds nothing else and bound into place here.
fn mount_binds() {
    for option in boot_options("portal.bind") {
        let mut parts = option.splitn(3, ':');
        let (Some(mode), Some(source), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            log(&format!("bad portal.bind option: {option}"));
            continue;
        };
        let target = std::path::Path::new(path);
        if !target.exists() {
            let _ = target.parent().map(std::fs::create_dir_all);
            let _ = File::create(target);
        }
        let (source, path_c) = (cstr(source), cstr(path));
        let mut rc =
            unsafe { libc::mount(source.as_ptr(), path_c.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null()) };
        if rc == 0 && mode == "ro" {
            let flags = libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY;
            rc = unsafe { libc::mount(std::ptr::null(), path_c.as_ptr(), std::ptr::null(), flags, std::ptr::null()) };
        }
        if rc != 0 {
            log(&format!("bind {path}: {}", std::io::Error::last_os_error()));
        }
    }
}

/// The default route's gateway: on a NAT network, the Mac.
fn gateway() -> Option<String> {
    let routes = std::fs::read_to_string("/proc/net/route").ok()?;
    routes.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 3 || fields[1] != "00000000" {
            return None;
        }
        let raw = u32::from_str_radix(fields[2], 16).ok()?;
        Some(std::net::Ipv4Addr::from(raw.to_le_bytes()).to_string())
    })
}

/// Value of `key=` on the kernel command line.
fn boot_option(key: &str) -> Option<String> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    cmdline.split_whitespace().find_map(|w| w.strip_prefix(key)?.strip_prefix('=').map(String::from))
}

/// The VM's own /dev, once a container's clean one has replaced it (see
/// `clean_dev`): a descriptor only the agent holds.
static VM_DEV: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// A path to the VM's device `name` (as under /dev), wherever /dev is.
fn dev(name: &str) -> String {
    match VM_DEV.load(std::sync::atomic::Ordering::Relaxed) {
        -1 => format!("/dev/{name}"),
        fd => format!("/proc/self/fd/{fd}/{name}"),
    }
}

/// Give the container the /dev Docker gives one: a small memory-backed
/// folder with null, zero, full, random, urandom, tty and ptmx, its
/// terminals, shared memory and message queues, and the devices it asked
/// for (`portal.device=VM_PATH:PATH`). The VM's own /dev, with its disks,
/// consoles and vsock, goes out of sight; the agent keeps a way to it.
fn clean_dev() -> Result<(), String> {
    let os_err = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
    let call = |rc: libc::c_int, what: &str| if rc == 0 { Ok(()) } else { Err(os_err(what)) };
    let new = "/run/.portal-dev";
    let at = |name: &str| cstr(&format!("{new}/{name}"));
    unsafe {
        let fd = libc::open(c"/dev".as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC);
        if fd < 0 {
            return Err(os_err("open /dev"));
        }
        libc::mkdir(cstr(new).as_ptr(), 0o755);
        let flags = libc::MS_NOSUID | libc::MS_NOEXEC;
        call(
            libc::mount(
                c"tmpfs".as_ptr(),
                cstr(new).as_ptr(),
                c"tmpfs".as_ptr(),
                flags,
                c"mode=755,size=65536k".as_ptr().cast(),
            ),
            "mount",
        )?;
        for (name, major, minor) in [
            ("null", 1, 3),
            ("zero", 1, 5),
            ("full", 1, 7),
            ("random", 1, 8),
            ("urandom", 1, 9),
            ("tty", 5, 0),
            ("ptmx", 5, 2),
        ] {
            call(libc::mknod(at(name).as_ptr(), libc::S_IFCHR | 0o666, libc::makedev(major, minor)), name)?;
            libc::chmod(at(name).as_ptr(), 0o666);
        }
        for (link, target) in [
            ("fd", "/proc/self/fd"),
            ("stdin", "/proc/self/fd/0"),
            ("stdout", "/proc/self/fd/1"),
            ("stderr", "/proc/self/fd/2"),
            ("core", "/proc/kcore"),
        ] {
            libc::symlink(cstr(target).as_ptr(), at(link).as_ptr());
        }
        // The terminals and shared memory the boot set up come along, with
        // whatever is in them and any size a container asked for.
        for name in ["pts", "shm"] {
            libc::mkdir(at(name).as_ptr(), 0o755);
            call(
                libc::mount(
                    cstr(&format!("/dev/{name}")).as_ptr(),
                    at(name).as_ptr(),
                    std::ptr::null(),
                    libc::MS_MOVE,
                    std::ptr::null(),
                ),
                name,
            )?;
        }
        libc::mkdir(at("mqueue").as_ptr(), 0o755);
        libc::mount(
            c"mqueue".as_ptr(),
            at("mqueue").as_ptr(),
            c"mqueue".as_ptr(),
            flags | libc::MS_NODEV,
            std::ptr::null(),
        );
        // --device: the same device, at the path asked for.
        for option in boot_options("portal.device") {
            let Some((vm, root)) = option.split_once(':') else { continue };
            let from = format!("/proc/self/fd/{fd}/{}", vm.trim_start_matches("/dev/"));
            let Ok(meta) = std::fs::metadata(&from) else {
                log(&format!("--device {vm}: no such device in the VM"));
                continue;
            };
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            if !meta.file_type().is_char_device() && !meta.file_type().is_block_device() {
                log(&format!("--device {vm}: not a device"));
                continue;
            }
            // A path under /dev lands in the new one; anywhere else, on the root disk.
            let to = match root.strip_prefix("/dev/") {
                Some(rest) => format!("{new}/{rest}"),
                None => root.to_string(),
            };
            if let Some(parent) = std::path::Path::new(&to).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let kind = meta.mode() & libc::S_IFMT;
            if libc::mknod(cstr(&to).as_ptr(), kind | (meta.mode() & 0o777), meta.rdev()) != 0 {
                log(&os_err(&format!("--device {vm}")));
            }
        }
        call(libc::umount2(c"/dev".as_ptr(), libc::MNT_DETACH), "hide the VM's /dev")?;
        call(
            libc::mount(cstr(new).as_ptr(), c"/dev".as_ptr(), std::ptr::null(), libc::MS_MOVE, std::ptr::null()),
            "move /dev",
        )?;
        libc::rmdir(cstr(new).as_ptr());
        VM_DEV.store(fd, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

fn cstr(s: &str) -> std::ffi::CString {
    std::ffi::CString::new(s).unwrap()
}

/// Mount the root disk and make it `/`, carrying the API mounts across.
/// The agent keeps running from memory, so the image needs no Portal files.
fn switch_root(dev: &str) -> Result<(), String> {
    let dev = cstr(&format!("/dev/{dev}"));
    let os_err = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
    unsafe {
        libc::mkdir(c"/newroot".as_ptr(), 0o755);
        // The block device shows up shortly after its driver loads.
        let mut mounted = false;
        for _ in 0..4000 {
            let flags = libc::MS_NOATIME;
            if libc::mount(dev.as_ptr(), c"/newroot".as_ptr(), c"ext4".as_ptr(), flags, std::ptr::null()) == 0 {
                mounted = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_micros(250));
        }
        if !mounted {
            return Err(os_err("mount root disk"));
        }
        for dir in ["dev", "proc", "sys", "run"] {
            let (from, to) = (cstr(&format!("/{dir}")), cstr(&format!("/newroot/{dir}")));
            libc::mkdir(to.as_ptr(), 0o755);
            if libc::mount(from.as_ptr(), to.as_ptr(), std::ptr::null(), libc::MS_MOVE, std::ptr::null()) != 0 {
                return Err(os_err(&format!("move /{dir}")));
            }
        }
        // /tmp is the root disk's own, as with Docker: what a program
        // leaves there is still there after a stop and a start. The
        // memory-backed one the boot used goes; a disk without a /tmp gets
        // one anyone can write to (sticky, as usual).
        libc::umount2(c"/tmp".as_ptr(), libc::MNT_DETACH);
        if libc::mkdir(c"/newroot/tmp".as_ptr(), 0o1777) == 0 {
            libc::chmod(c"/newroot/tmp".as_ptr(), 0o1777);
        }
        if libc::chdir(c"/newroot".as_ptr()) != 0
            || libc::mount(c".".as_ptr(), c"/".as_ptr(), std::ptr::null(), libc::MS_MOVE, std::ptr::null()) != 0
            || libc::chroot(c".".as_ptr()) != 0
            || libc::chdir(c"/".as_ptr()) != 0
        {
            return Err(os_err("switch root"));
        }
        libc::mkdir(c"/root".as_ptr(), 0o700);
    }
    Ok(())
}

/// Bring the loopback interface up. Every sandbox gets this, network or not:
/// programs expect 127.0.0.1 to work, and port forwards connect to it.
fn loopback_up() {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return;
        }
        let mut req: libc::ifreq = std::mem::zeroed();
        req.ifr_name[0] = b'l' as _;
        req.ifr_name[1] = b'o' as _;
        if libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut req) == 0 {
            req.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
            if libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &req) != 0 {
                log(&format!("loopback up: {}", std::io::Error::last_os_error()));
            }
        }
        libc::close(fd);
    }
}

/// Set an interface's IPv4 address and netmask and bring it up.
fn interface_address(name: &str, ip: &str, mask: &str) -> Result<(), String> {
    let parse = |s: &str| s.parse::<std::net::Ipv4Addr>().map_err(|_| format!("bad address: {s}"));
    let (ip, mask) = (parse(ip)?, parse(mask)?);
    if name.is_empty() || name.len() >= libc::IFNAMSIZ {
        return Err(format!("bad interface name: {name}"));
    }
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let mut req: libc::ifreq = std::mem::zeroed();
        for (i, b) in name.bytes().enumerate() {
            req.ifr_name[i] = b as _;
        }
        let set = |req: &mut libc::ifreq, request: libc::c_ulong, addr: std::net::Ipv4Addr| {
            let sin = &mut req.ifr_ifru.ifru_addr as *mut libc::sockaddr as *mut libc::sockaddr_in;
            (*sin).sin_family = libc::AF_INET as _;
            (*sin).sin_addr.s_addr = u32::from_ne_bytes(addr.octets());
            libc::ioctl(fd, request as _, req as *mut libc::ifreq)
        };
        let mut ok =
            set(&mut req, libc::SIOCSIFADDR as _, ip) == 0 && set(&mut req, libc::SIOCSIFNETMASK as _, mask) == 0;
        if ok {
            ok = libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut req) == 0;
            req.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
            ok = ok && libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &req) == 0;
        }
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        if ok {
            Ok(())
        } else {
            Err(format!("ifaddr {name}: {err}"))
        }
    }
}

/// Bring an interface up, without an address (a VLAN trunk).
fn link_up(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() >= libc::IFNAMSIZ {
        return Err(format!("bad interface name: {name}"));
    }
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let mut req: libc::ifreq = std::mem::zeroed();
        for (i, b) in name.bytes().enumerate() {
            req.ifr_name[i] = b as _;
        }
        let mut ok = libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut req) == 0;
        req.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
        ok = ok && libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &req) == 0;
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        if ok {
            Ok(())
        } else {
            Err(format!("{name} up: {err}"))
        }
    }
}

/// Add (cmd 0) VLAN `id` on `device`, named `<device>.<id>`, or delete
/// (cmd 1) the VLAN interface `device`. The ioctl, not `ip`: the root the
/// guest runs on is the container's, which may not have it.
fn vlan_ioctl(cmd: i32, device: &str, id: i32) -> Result<(), String> {
    #[repr(C)]
    struct VlanArgs {
        cmd: i32,
        device1: [u8; 24],
        vid: i32,
        rest: [u8; 20],
        qos: i16,
    }
    const SIOCSIFVLAN: libc::c_ulong = 0x8983;
    if device.is_empty() || device.len() >= 24 {
        return Err(format!("bad interface name: {device}"));
    }
    let mut args = VlanArgs { cmd, device1: [0; 24], vid: id, rest: [0; 20], qos: 0 };
    args.device1[..device.len()].copy_from_slice(device.as_bytes());
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let ok = libc::ioctl(fd, SIOCSIFVLAN as _, &mut args) == 0;
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        if ok {
            Ok(())
        } else {
            Err(format!("vlan {device}: {err}"))
        }
    }
}

/// Add the default route through `gateway`.
fn default_route(gateway: std::net::Ipv4Addr) -> Result<(), String> {
    let address = |ip: std::net::Ipv4Addr| -> libc::sockaddr {
        let mut plain: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        plain.sin_family = libc::AF_INET as _;
        plain.sin_addr.s_addr = u32::from_ne_bytes(ip.octets());
        unsafe { std::mem::transmute(plain) }
    };
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let mut route: libc::rtentry = std::mem::zeroed();
        route.rt_dst = address(std::net::Ipv4Addr::UNSPECIFIED);
        route.rt_genmask = address(std::net::Ipv4Addr::UNSPECIFIED);
        route.rt_gateway = address(gateway);
        route.rt_flags = libc::RTF_UP | libc::RTF_GATEWAY;
        let ok = libc::ioctl(fd, libc::SIOCADDRT as _, &route) == 0;
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        if ok {
            Ok(())
        } else {
            Err(format!("default route: {err}"))
        }
    }
}

/// Take the address the host set aside for this VM (`portal.fallback=
/// ADDRESS:GATEWAY`) when DHCP gave none. The Mac's DHCP server for VMs can
/// be unreachable for minutes at a time (security software on the Mac has
/// been seen dropping every request to it), while the network itself works.
fn network_fallback() {
    let Some(option) = boot_option("portal.fallback") else { return };
    match network_static(&option) {
        Ok(()) => {
            network_names(&option);
            log(&format!("network: no DHCP answer; using {option}"));
        }
        Err(e) => log(&format!("network: no DHCP answer, and the fallback address failed: {e}")),
    }
}

/// Give eth0 an `ADDRESS:GATEWAY`, and the default route through the latter.
fn network_static(option: &str) -> Result<(), String> {
    let (address, gateway) = option.split_once(':').ok_or("bad address option")?;
    let gateway = gateway.parse().map_err(|_| format!("bad gateway: {gateway}"))?;
    interface_address("eth0", address, "255.255.255.0")?;
    default_route(gateway)
}

/// Record an `ADDRESS:GATEWAY` given to eth0, and the gateway as the DNS
/// server, which on this network it is.
fn network_names(option: &str) {
    let Some((address, gateway)) = option.split_once(':') else { return };
    let _ = std::fs::create_dir_all("/etc");
    let _ = std::fs::write("/etc/resolv.conf", format!("nameserver {gateway}\n"));
    let _ = std::fs::write("/run/portal-address", address);
}

/// The address the Mac has already leased to this VM's MAC, if the host
/// found one that is still good (`portal.lease=ADDRESS:GATEWAY`).
fn network_lease() -> Option<String> {
    boot_option("portal.lease").filter(|_| boot_option("portal.dhcp").is_none())
}

/// The renewal of a lease already in use, on the side. The answer is the
/// same address in all but odd cases (the Mac's VM network was renumbered);
/// the lease script then put the new one on eth0, and what recorded the old
/// one follows. No answer changes nothing: the lease had time left.
fn network_renewed(dhcp: std::process::Child, lease: &str) {
    let mut text = String::new();
    // Not `wait`: this is PID 1, whose main loop reaps every process.
    let _ = dhcp.stdout.map(|mut out| out.read_to_string(&mut text));
    let value = |key: &str| text.lines().find_map(|l| l.strip_prefix(key));
    if let (Some(address), Some(server)) = (value("address "), value("nameserver ")) {
        if lease.split_once(':').is_some_and(|(leased, _)| leased != address) {
            network_names(&format!("{address}:{server}"));
            log(&format!("network: leased {address} in place of {lease}"));
        }
    }
}

/// Start DHCP on eth0 using the initramfs busybox, without waiting for the
/// lease: the DHCP exchange takes several hundred milliseconds, and the rest
/// of boot can run meanwhile. The lease script prints the DNS servers.
fn network_start() -> Option<std::process::Child> {
    load_group("net");
    // With a fallback address at hand, a few seconds without an answer is
    // enough; without one, DHCP is the only way to a network.
    let tries = if boot_option("portal.fallback").is_some() { "3" } else { "20" };
    let lease = network_lease();
    if let Err(e) = lease.as_deref().map_or_else(|| link_up("eth0"), network_static) {
        log(&format!("network: {e}"));
    }
    if boot_option("portal.dhcp").as_deref() == Some("off") {
        return None;
    }
    let mut cmd = Command::new("/bin/busybox");
    cmd.args(["udhcpc", "-i", "eth0", "-f", "-q", "-n", "-t", tries, "-T", "1", "-s", "/etc/udhcpc.script"]);
    if let Some((address, _)) = lease.as_deref().and_then(|lease| lease.split_once(':')) {
        // The script leaves eth0 alone if this is what it gets.
        cmd.args(["-r", address]).env("PORTAL_LEASE", address);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).spawn().map_err(|e| log(&format!("network: udhcpc: {e}"))).ok()
}

/// Wait for the lease and record the DNS servers it came with.
fn network_finish(dhcp: Option<std::process::Child>) {
    let Some(dhcp) = dhcp else { return network_fallback() };
    match dhcp.wait_with_output() {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let servers: String =
                text.lines().filter(|l| l.starts_with("nameserver ")).map(|l| format!("{l}\n")).collect();
            let _ = std::fs::create_dir_all("/etc");
            let _ = std::fs::write("/etc/resolv.conf", servers);
            // Kept for the `address` control command.
            if let Some(address) = text.lines().find_map(|l| l.strip_prefix("address ")) {
                let _ = std::fs::write("/run/portal-address", address);
            }
        }
        other => {
            log(&format!("network: no DHCP lease: {:?}", other.map(|o| o.status)));
            network_fallback();
        }
    }
}

fn copy(mut from: impl Read, mut to: impl Write) {
    let mut buf = vec![0u8; proto::CHUNK];
    while let Ok(n) = from.read(&mut buf) {
        if n == 0 || to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
}

/// CONNECT: join the session to a socket inside the guest as a raw tunnel.
fn tunnel(conn: File, target: &str) -> Result<(), String> {
    if let Some(addr) = target.strip_prefix("udp:") {
        return tunnel_udp(conn, addr).map_err(|e| format!("{target}: {e}"));
    }
    let far_w: File = if let Some(path) = target.strip_prefix("unix:") {
        let s = std::os::unix::net::UnixStream::connect(path).map_err(|e| format!("{target}: {e}"))?;
        File::from(std::os::fd::OwnedFd::from(s))
    } else if let Some(addr) = target.strip_prefix("tcp:") {
        let s = std::net::TcpStream::connect(addr).map_err(|e| format!("{target}: {e}"))?;
        File::from(std::os::fd::OwnedFd::from(s))
    } else {
        return Err(format!("unsupported target: {target}"));
    };
    let far_r = far_w.try_clone().map_err(|e| e.to_string())?;
    let mut near_w = conn.try_clone().map_err(|e| e.to_string())?;
    proto::write_frame(&mut near_w, proto::EXIT, &0i32.to_le_bytes()).map_err(|e| e.to_string())?;
    let up = std::thread::spawn(move || {
        copy(&conn, &far_w);
        unsafe { libc::shutdown(far_w.as_raw_fd(), libc::SHUT_WR) };
    });
    copy(&far_r, &near_w);
    unsafe { libc::shutdown(near_w.as_raw_fd(), libc::SHUT_RDWR) };
    let _ = up.join();
    Ok(())
}

/// The same for a UDP port: one client's datagrams, a frame each.
fn tunnel_udp(mut conn: File, addr: &str) -> io::Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let far = std::net::UdpSocket::bind("127.0.0.1:0")?;
    far.connect(addr)?;
    let mut near = conn.try_clone()?;
    proto::write_frame(&mut near, proto::EXIT, &0i32.to_le_bytes())?;
    let (out, done) = (far.try_clone()?, std::sync::Arc::new(AtomicBool::new(false)));
    let ended = done.clone();
    let up = std::thread::spawn(move || {
        let mut datagram = Vec::new();
        while proto::read_frame(&mut conn, &mut datagram).is_ok() {
            // Nobody listening (yet) is no reason to end: it is UDP.
            let _ = out.send(&datagram);
        }
        ended.store(true, Ordering::SeqCst);
        unsafe { libc::shutdown(out.as_raw_fd(), libc::SHUT_RDWR) };
    });
    let mut buf = vec![0u8; 65536];
    loop {
        let got = far.recv(&mut buf);
        if done.load(Ordering::SeqCst) {
            break;
        }
        // An error here is an earlier datagram's: refused, for one.
        let Ok(n) = got else { continue };
        if proto::write_frame(&mut near, proto::STDOUT, &buf[..n]).is_err() {
            break;
        }
    }
    unsafe { libc::shutdown(near.as_raw_fd(), libc::SHUT_RDWR) };
    let _ = up.join();
    Ok(())
}

/// Agent-level commands (see portal-proto CONTROL). The agent does these
/// itself, so they work in images that contain no shell or tools at all.
fn control(command: &str) -> Result<Vec<u8>, String> {
    // The containers of a stack (see `cell`).
    if command.starts_with("cell-start\t") {
        return cell::start(command);
    }
    if let Some(name) = command.strip_prefix("cell-stop ") {
        return match cell::valid(name) {
            true => cell::stop(name),
            false => Err("bad container name".into()),
        };
    }
    if let Some((file, path)) = command.strip_prefix("volume-attach\n").and_then(|rest| rest.split_once('\n')) {
        return cell::attach_volume(file, path).map(|()| Vec::new());
    }
    // hosts\n<file content>: replace /etc/hosts.
    if let Some(content) = command.strip_prefix("hosts\n") {
        let _ = std::fs::create_dir_all("/etc");
        return std::fs::write("/etc/hosts", content).map(|()| Vec::new()).map_err(|e| format!("hosts: {e}"));
    }
    // stat\n<path>: what is at a path, for `docker cp`: "<size> <mode,
    // octal> <modified, seconds> <link target>", or nothing if it is absent.
    if let Some(path) = command.strip_prefix("stat\n") {
        use std::os::unix::fs::MetadataExt;
        return Ok(match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                let target = std::fs::read_link(path).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
                format!("{} {:o} {} {target}", meta.size(), meta.mode(), meta.mtime()).into_bytes()
            }
            Err(_) => Vec::new(),
        });
    }
    // mounted\n<path>: wait for a volume from another VM (see `mount_remote`).
    if let Some(path) = command.strip_prefix("mounted\n") {
        for _ in 0..3000 {
            if let Some((_, outcome)) = REMOTE.lock().unwrap().iter().rev().find(|(at, _)| at == path) {
                return outcome.clone().map(|()| Vec::new());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        return Err(format!("mount volume at {path}: no answer from the VM that holds it"));
    }
    // flush\n<path>: write out what the filesystem at a path still holds in memory.
    if let Some(path) = command.strip_prefix("flush\n") {
        let held = volume(path)?;
        let dir = unsafe {
            libc::openat(held.as_raw_fd(), c".".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
        };
        if dir < 0 {
            return Err(format!("flush {path}: {}", std::io::Error::last_os_error()));
        }
        let dir = unsafe { File::from_raw_fd(dir) };
        return match unsafe { libc::syncfs(dir.as_raw_fd()) } {
            0 => Ok(Vec::new()),
            _ => Err(format!("flush {path}: {}", std::io::Error::last_os_error())),
        };
    }
    let mut words = command.split_whitespace();
    match words.next() {
        // Make the root filesystem read-only. The files Portal keeps
        // current for the container move to memory first and are bound
        // back into place, so they stay writable.
        Some("readonly") => {
            let _ = std::fs::create_dir_all("/run/portal-etc");
            for name in ["hosts", "resolv.conf"] {
                let (file, kept) = (format!("/etc/{name}"), format!("/run/portal-etc/{name}"));
                let _ = std::fs::write(&kept, std::fs::read(&file).unwrap_or_default());
                if !std::path::Path::new(&file).exists() {
                    let _ = File::create(&file);
                }
                unsafe {
                    libc::mount(
                        cstr(&kept).as_ptr(),
                        cstr(&file).as_ptr(),
                        std::ptr::null(),
                        libc::MS_BIND,
                        std::ptr::null(),
                    )
                };
            }
            let flags = libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOATIME;
            if unsafe { libc::mount(std::ptr::null(), c"/".as_ptr(), std::ptr::null(), flags, std::ptr::null()) } != 0 {
                return Err(format!("readonly: {}", std::io::Error::last_os_error()));
            }
            // The disk itself refuses writes from here on, so the root can
            // be neither remounted writable nor written to as a device.
            const BLKROSET: libc::c_ulong = 0x125d;
            let on: libc::c_int = 1;
            let protected = boot_option("portal.root")
                .and_then(|name| File::open(dev(&name)).ok())
                .is_some_and(|disk| unsafe { libc::ioctl(disk.as_raw_fd(), BLKROSET as _, &on) } == 0);
            if protected {
                Ok(Vec::new())
            } else {
                Err("readonly: cannot write-protect the root disk".into())
            }
        }
        // What a container without privileges must not change: kernel
        // settings and devices' controls become read-only for everyone in
        // the VM. Undoing it takes a capability such a container lacks.
        Some("confine") => {
            let ro = libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY;
            for (path, bind) in
                [(c"/proc/sys", true), (c"/proc/sysrq-trigger", true), (c"/sys/fs/cgroup", false), (c"/sys", false)]
            {
                // A kernel built without a control has nothing to protect there.
                if !std::path::Path::new(&*path.to_string_lossy()).exists() {
                    continue;
                }
                let ok = unsafe {
                    (!bind
                        || libc::mount(
                            path.as_ptr(),
                            path.as_ptr(),
                            std::ptr::null(),
                            libc::MS_BIND | libc::MS_REC,
                            std::ptr::null(),
                        ) == 0)
                        && libc::mount(std::ptr::null(), path.as_ptr(), std::ptr::null(), ro, std::ptr::null()) == 0
                };
                if !ok {
                    return Err(format!("confine {}: {}", path.to_string_lossy(), std::io::Error::last_os_error()));
                }
            }
            deny_disks("/sys/fs/cgroup").map(|()| Vec::new())
        }
        Some("stats") => Ok(usage().into_bytes()),
        Some("top") => Ok(processes().into_iter().map(|p| p.line()).collect::<String>().into_bytes()),
        Some("address") => Ok(std::fs::read("/run/portal-address").unwrap_or_default()),
        Some("gateway") => Ok(gateway().unwrap_or_default().into_bytes()),
        // ifaddr <interface> <ipv4> <netmask>: give an interface a static address.
        Some("ifaddr") => {
            let (Some(name), Some(ip), Some(mask)) = (words.next(), words.next(), words.next()) else {
                return Err("ifaddr <interface> <address> <netmask>".into());
            };
            interface_address(name, ip, mask).map(|()| Vec::new())
        }
        // A Docker network joined over the trunk (see the host's `switch`),
        // at boot or while the container runs, and left again.
        Some("vlan") => {
            let (Some(trunk), Some(id), Some(ip), Some(mask)) =
                (words.next(), words.next().and_then(|v| v.parse::<i32>().ok()), words.next(), words.next())
            else {
                return Err("vlan <trunk> <id> <address> <netmask>".into());
            };
            link_up(trunk)?;
            let name = format!("{trunk}.{id}");
            if !std::path::Path::new(&format!("/sys/class/net/{name}")).exists() {
                vlan_ioctl(0, trunk, id)?;
            }
            interface_address(&name, ip, mask).map(|()| Vec::new())
        }
        Some("unvlan") => {
            let name = words.next().unwrap_or("");
            match std::path::Path::new(&format!("/sys/class/net/{name}")).exists() {
                true => vlan_ioctl(1, name, 0).map(|()| Vec::new()),
                false => Ok(Vec::new()),
            }
        }
        // /dev/shm at the size Docker gives it (--shm-size, else 64 MB).
        Some("shm") => {
            let size: u64 = words.next().and_then(|w| w.parse().ok()).ok_or("shm <bytes>")?;
            let flags = libc::MS_REMOUNT | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
            let data = cstr(&format!("mode=1777,size={size}"));
            match unsafe {
                libc::mount(std::ptr::null(), c"/dev/shm".as_ptr(), std::ptr::null(), flags, data.as_ptr().cast())
            } {
                0 => Ok(Vec::new()),
                _ => Err(format!("shm: {}", std::io::Error::last_os_error())),
            }
        }
        Some("hostname") => {
            let name = words.next().unwrap_or("");
            match unsafe { libc::sethostname(name.as_ptr() as *const _, name.len()) } {
                0 => Ok(Vec::new()),
                _ => Err(format!("hostname: {}", std::io::Error::last_os_error())),
            }
        }
        Some(op @ ("freeze" | "thaw")) => {
            let root = File::open("/").map_err(|e| e.to_string())?;
            unsafe { libc::sync() };
            let request = if op == "freeze" { FIFREEZE } else { FITHAW };
            if unsafe { libc::ioctl(root.as_raw_fd(), request as _, 0) } != 0 {
                let err = std::io::Error::last_os_error();
                // A memory-backed root has nothing to freeze.
                if !matches!(err.raw_os_error(), Some(libc::EOPNOTSUPP | libc::ENOTTY)) {
                    return Err(format!("{op}: {err}"));
                }
            }
            Ok(Vec::new())
        }
        // trim: give the Mac back what is not in use (before a sleep): the
        // caches go, and the memory manager asks for no more than is used.
        // discard: tell the disks which of their blocks are free; the Mac
        // takes the space back. Answers the bytes the filesystems let go of.
        Some("discard") => Ok(discard().to_string().into_bytes()),
        Some("trim") => {
            discard();
            unsafe { libc::sync() };
            let _ = std::fs::write("/proc/sys/vm/drop_caches", "3");
            let _ = std::fs::write("/proc/sys/vm/compact_memory", "1");
            TRIM.store(true, Ordering::SeqCst);
            Ok(Vec::new())
        }
        Some("settime") => {
            let mut next = || words.next().and_then(|w| w.parse::<i64>().ok());
            let (Some(secs), Some(nanos)) = (next(), next()) else {
                return Err("settime <secs> <nanos>".into());
            };
            let ts = libc::timespec { tv_sec: secs as _, tv_nsec: nanos as _ };
            match unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } {
                0 => Ok(Vec::new()),
                _ => Err(format!("settime: {}", std::io::Error::last_os_error())),
            }
        }
        _ => Err(format!("unknown control command: {command}")),
    }
}

/// CONTROL in a cell: the commands a container's own VM takes, for the cell.
fn cell_control(name: &str, command: &str) -> Result<Vec<u8>, String> {
    if let Some(content) = command.strip_prefix("hosts\n") {
        let path = format!("/run/cells/{name}/files/hosts");
        return std::fs::write(&path, content).map(|()| Vec::new()).map_err(|e| format!("hosts: {e}"));
    }
    if let Some(path) = command.strip_prefix("stat\n") {
        return Ok(cell::stat_in(name, path));
    }
    let mut words = command.split_whitespace();
    match words.next() {
        Some("stats") => cell::usage(name).map(String::into_bytes),
        Some("top") => {
            let pids = cell::pids(name);
            let passwd = cell::read_in(name, "/etc/passwd");
            Ok(processes_of(Some(&pids), &passwd).into_iter().map(|p| p.line()).collect::<String>().into_bytes())
        }
        Some(op @ ("pause" | "unpause")) => cell::freeze(name, op == "pause"),
        Some("freeze") => cell::flush(name),
        Some("net-add") => match (words.next(), words.next()) {
            (Some(device), Some(address)) => cell::net_add(name, device, address),
            _ => Err("net-add <VM device> <address>".into()),
        },
        Some("net-del") => cell::net_del(name, words.next().unwrap_or("")),
        Some("thaw") => Ok(Vec::new()),
        Some("gateway" | "address" | "settime") => control(command),
        _ => Err(format!("unknown control command for a container: {command}")),
    }
}

/// A process as `docker top` lists it.
struct Process {
    user: String,
    pid: u32,
    parent: u32,
    /// Share of one CPU used over its life, in percent.
    cpu: u64,
    /// When it started, in seconds since 1970.
    started: u64,
    /// The terminal's device number, 0 for none.
    terminal: u64,
    cpu_secs: u64,
    command: String,
}

impl Process {
    fn line(&self) -> String {
        let Process { user, pid, parent, cpu, started, terminal, cpu_secs, command } = self;
        format!("{user}\t{pid}\t{parent}\t{cpu}\t{started}\t{terminal}\t{cpu_secs}\t{command}\n")
    }
}

/// The container's processes: every one in the VM but the kernel's own
/// threads and this agent.
fn processes() -> Vec<Process> {
    processes_of(None, &std::fs::read_to_string("/etc/passwd").unwrap_or_default())
}

/// The same, of only `only` when given, with users named from `passwd`
/// (its text).
fn processes_of(only: Option<&[u32]>, passwd: &str) -> Vec<Process> {
    use std::os::unix::fs::MetadataExt;
    const KERNEL_THREAD: u64 = 0x0020_0000;
    const TICKS: u64 = 100;
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let booted =
        read("/proc/stat").lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse::<u64>().ok()).unwrap_or(0);
    let up = read("/proc/uptime").split('.').next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let agent = std::fs::metadata("/proc/self/exe").ok();
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else { continue };
        if only.is_some_and(|only| !only.contains(&pid)) {
            continue;
        }
        // The agent, and its copies that serve one request each.
        if std::fs::metadata(format!("/proc/{pid}/exe"))
            .is_ok_and(|exe| agent.as_ref().is_some_and(|a| (a.dev(), a.ino()) == (exe.dev(), exe.ino())))
        {
            continue;
        }
        // "pid (name) state parent ...": the name may hold anything, so the
        // numbers are counted from the last bracket.
        let stat = read(&format!("/proc/{pid}/stat"));
        let Some((head, rest)) = stat.rsplit_once(") ") else { continue };
        let fields: Vec<u64> = rest.split(' ').skip(1).map(|f| f.trim().parse().unwrap_or(0)).collect();
        if fields.len() < 19 || fields[5] & KERNEL_THREAD != 0 {
            continue;
        }
        let (ticks, since_boot) = (fields[10] + fields[11], fields[18] / TICKS);
        let uid = entry.metadata().map(|m| m.uid()).unwrap_or(0);
        let user = passwd
            .lines()
            .map(|l| l.split(':').collect::<Vec<_>>())
            .find(|f| f.len() >= 3 && f[2].parse() == Ok(uid))
            .map_or(uid.to_string(), |f| f[0].to_string());
        let words = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let mut command: String = String::from_utf8_lossy(&words)
            .trim_end_matches('\0')
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if command.is_empty() {
            command = format!("[{}]", head.split_once('(').map_or("", |(_, name)| name));
        }
        found.push(Process {
            user,
            pid,
            parent: fields[0] as u32,
            cpu: ticks / up.saturating_sub(since_boot).max(1),
            started: booted + since_boot,
            terminal: fields[3],
            cpu_secs: ticks / TICKS,
            command,
        });
    }
    found.sort_by_key(|p| p.pid);
    found
}

/// What the VM is using, for `docker stats`, a line per kind:
///   cpu <busy> <all> <user> <kernel> <cpus>     times in nanoseconds
///   mem <total> <in use> <file cache>           bytes
///   pids <count>
///   net <interface> <received: bytes packets errors dropped> <sent: the same>
///   disk <major> <minor> <bytes read> <bytes written>
/// All CPU time the VM has had, busy or not, in nanoseconds, and its CPUs.
fn cpu_time() -> (u64, usize) {
    let stat = std::fs::read_to_string("/proc/stat").unwrap_or_default();
    let ticks: u64 = stat
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(|f| f.parse::<u64>().unwrap_or(0))
        .sum();
    let cpus =
        stat.lines().filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(u8::is_ascii_digit)).count();
    (ticks * 10_000_000, cpus)
}

/// The VM's memory, in bytes.
fn memory_total() -> u64 {
    let memory = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    memory
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0)
        << 10
}

fn usage() -> String {
    const TICK_NANOS: u64 = 10_000_000;
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let numbers = |text: &str| text.split_whitespace().map(|f| f.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let mut out = String::new();
    let stat = read("/proc/stat");
    if let Some(line) = stat.lines().next() {
        let mut t = numbers(line.trim_start_matches("cpu"));
        t.resize(8, 0);
        // user, nice, system, idle, waiting, interrupts (two kinds), stolen.
        let (user, kernel) = (t[0] + t[1], t[2] + t[5] + t[6]);
        let busy = user + kernel + t[7];
        let cpus = stat
            .lines()
            .filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(u8::is_ascii_digit))
            .count();
        out += &format!(
            "cpu {} {} {} {} {cpus}\n",
            busy * TICK_NANOS,
            (busy + t[3] + t[4]) * TICK_NANOS,
            user * TICK_NANOS,
            kernel * TICK_NANOS
        );
    }
    let memory = read("/proc/meminfo");
    let kb = |name: &str| {
        memory
            .lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':')?.split_whitespace().next()?.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let total = kb("MemTotal");
    // Memory handed back to the Mac (the balloon) is neither free nor in use.
    let used = total.saturating_sub(kb("MemAvailable") + kb("Balloon"));
    out += &format!("mem {} {} {}\n", total << 10, used << 10, kb("Cached") << 10);
    out += &format!("pids {}\n", processes().len());
    let vmstat = read("/proc/vmstat");
    let kills = vmstat.lines().find_map(|l| l.strip_prefix("oom_kill ")?.trim().parse::<u64>().ok()).unwrap_or(0);
    out += &format!("oom {kills}\n");
    // What it asked the Mac for (see `memory_manager`), when it asks.
    let held = HELD_MB.load(Ordering::SeqCst);
    if held > 0 {
        out += &format!("held {}\n", held << 20);
    }
    for line in read("/proc/net/dev").lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else { continue };
        let n = numbers(rest);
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
    for line in read("/proc/diskstats").lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        // Whole virtual disks: vda, not vda1.
        if f.len() >= 10 && f[2].starts_with("vd") && !f[2].ends_with(|c: char| c.is_ascii_digit()) {
            let sectors = |i: usize| f[i].parse::<u64>().unwrap_or(0) * 512;
            out += &format!("disk {} {} {} {}\n", f[0], f[1], sectors(5), sectors(9));
        }
    }
    out
}

/// From here on no program in the VM can open a disk, whatever its user:
/// a container must not write to its read-only root or volume as a device.
/// Device files can still be made (as Docker allows); those for disks open
/// nothing. Lifting this takes a capability containers are not given.
///
/// It is a filter on device access for every process, which the kernel
/// takes as a small program: allow unless a block device is being opened.
// struct bpf_insn: code, registers (source in the high half), offset, value.
const fn insn(code: u8, dst: u8, src: u8, off: i16, imm: i32) -> [u8; 8] {
    let (o, i) = (off.to_le_bytes(), imm.to_le_bytes());
    [code, src << 4 | dst, o[0], o[1], i[0], i[1], i[2], i[3]]
}

/// A container in a stack's VM shares the kernel with the others: it may
/// use only the devices its /dev has (null, zero, full, random, urandom,
/// tty, ptmx and its terminals), and no other, made with mknod or not.
pub fn cell_devices(group: &str) -> Result<(), String> {
    // struct bpf_cgroup_dev_ctx: access_type (access << 16 | type), major, minor.
    let program = [
        insn(0x61, 2, 1, 0, 0),      // 0: r2 = access_type
        insn(0x57, 2, 0, 0, 0xffff), // 1: r2 = device type
        insn(0x55, 2, 0, 12, 2),     // 2: not a character device: deny
        insn(0x61, 4, 1, 4, 0),      // 3: r4 = major
        insn(0x61, 5, 1, 8, 0),      // 4: r5 = minor
        insn(0x15, 4, 0, 11, 136),   // 5: a terminal (pts): allow
        insn(0x55, 4, 0, 5, 1),      // 6: not major 1: on to 12
        insn(0x15, 5, 0, 9, 3),      // 7: null
        insn(0x15, 5, 0, 8, 5),      // 8: zero
        insn(0x15, 5, 0, 7, 7),      // 9: full
        insn(0x15, 5, 0, 6, 8),      // 10: random
        insn(0x15, 5, 0, 5, 9),      // 11: urandom
        insn(0x55, 4, 0, 2, 5),      // 12: not major 5: deny
        insn(0x15, 5, 0, 3, 0),      // 13: tty
        insn(0x15, 5, 0, 2, 2),      // 14: ptmx
        insn(0xb7, 0, 0, 0, 0),      // 15: deny
        insn(0x95, 0, 0, 0, 0),
        insn(0xb7, 0, 0, 0, 1), // 17: allow
        insn(0x95, 0, 0, 0, 0),
    ];
    attach_device_filter(group, &program)
}

fn deny_disks(group: &str) -> Result<(), String> {
    let program = [
        insn(0x61, 2, 1, 0, 0),      // r2 = access_type: access << 16 | device type
        insn(0xbf, 3, 2, 0, 0),      // r3 = r2
        insn(0x57, 3, 0, 0, 0xffff), // r3 = device type
        insn(0x55, 3, 0, 5, 1),      // not a block device: allow
        insn(0x77, 2, 0, 0, 16),     // r2 = access
        insn(0x57, 2, 0, 0, 2 | 4),  // reading or writing?
        insn(0x15, 2, 0, 2, 0),      // neither (making the file): allow
        insn(0xb7, 0, 0, 0, 0),      // deny
        insn(0x95, 0, 0, 0, 0),
        insn(0xb7, 0, 0, 0, 1), // allow
        insn(0x95, 0, 0, 0, 0),
    ];
    attach_device_filter(group, &program)
}

fn attach_device_filter(group: &str, program: &[[u8; 8]]) -> Result<(), String> {
    const BPF_PROG_LOAD: libc::c_long = 5;
    const BPF_PROG_ATTACH: libc::c_long = 8;
    const BPF_PROG_TYPE_CGROUP_DEVICE: u32 = 15;
    const BPF_CGROUP_DEVICE: u32 = 6;
    let os_err = |what: &str| format!("confine: {what}: {}", std::io::Error::last_os_error());
    // union bpf_attr, as far as each command reads it.
    let mut attr = [0u8; 128];
    attr[0..4].copy_from_slice(&BPF_PROG_TYPE_CGROUP_DEVICE.to_le_bytes());
    attr[4..8].copy_from_slice(&(program.len() as u32).to_le_bytes());
    attr[8..16].copy_from_slice(&(program.as_ptr() as u64).to_le_bytes());
    attr[16..24].copy_from_slice(&(c"GPL".as_ptr() as u64).to_le_bytes());
    attr[68..72].copy_from_slice(&BPF_CGROUP_DEVICE.to_le_bytes());
    let loaded = unsafe { libc::syscall(libc::SYS_bpf, BPF_PROG_LOAD, attr.as_ptr(), attr.len()) };
    if loaded < 0 {
        return Err(os_err("device filter"));
    }
    let loaded = unsafe { File::from_raw_fd(loaded as RawFd) };
    let everyone = File::open(group).map_err(|e| format!("confine: {e}"))?;
    let mut attr = [0u8; 16];
    attr[0..4].copy_from_slice(&(everyone.as_raw_fd() as u32).to_le_bytes());
    attr[4..8].copy_from_slice(&(loaded.as_raw_fd() as u32).to_le_bytes());
    attr[8..12].copy_from_slice(&BPF_CGROUP_DEVICE.to_le_bytes());
    match unsafe { libc::syscall(libc::SYS_bpf, BPF_PROG_ATTACH, attr.as_ptr(), attr.len()) } {
        0 => Ok(()),
        _ => Err(os_err("attach device filter")),
    }
}

fn vsock_addr(cid: u32, port: u32) -> libc::sockaddr_vm {
    let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    addr.svm_family = libc::AF_VSOCK as _;
    addr.svm_cid = cid;
    addr.svm_port = port;
    addr
}

const ADDR_LEN: libc::socklen_t = std::mem::size_of::<libc::sockaddr_vm>() as _;

/// Listening socket for sessions. Retries while the transport probes.
fn listen_sessions() -> RawFd {
    let addr = vsock_addr(libc::VMADDR_CID_ANY, proto::SESSION_PORT);
    for _ in 0..4000 {
        let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if fd >= 0 {
            let ok = unsafe {
                libc::bind(fd, &addr as *const _ as *const libc::sockaddr, ADDR_LEN) == 0 && libc::listen(fd, 128) == 0
            };
            if ok {
                return fd;
            }
            unsafe { libc::close(fd) };
        }
        std::thread::sleep(std::time::Duration::from_micros(250));
    }
    log(&format!("vsock listen failed: {}", std::io::Error::last_os_error()));
    std::process::exit(1);
}

fn connect_host(port: u32) -> Option<File> {
    let addr = vsock_addr(HOST_CID, port);
    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return None;
    }
    if unsafe { libc::connect(fd, &addr as *const _ as *const libc::sockaddr, ADDR_LEN) } == 0 {
        return Some(unsafe { File::from_raw_fd(fd) });
    }
    unsafe { libc::close(fd) };
    None
}

/// Hold the ready connection. EOF (e.g. after a snapshot restore) means
/// reconnect; any byte from the host means shut down.
fn ready_link() -> ! {
    loop {
        match connect_host(proto::READY_PORT) {
            Some(mut host) => {
                let mut b = [0u8; 1];
                if matches!(host.read(&mut b), Ok(1)) {
                    std::process::exit(0);
                }
            }
            None => std::thread::sleep(std::time::Duration::from_micros(500)),
        }
    }
}

/// One /proc/meminfo field, in megabytes.
fn meminfo(field: &str) -> u64 {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    text.lines()
        .find_map(|l| l.strip_prefix(field)?.strip_prefix(':')?.trim().strip_suffix("kB")?.trim().parse::<u64>().ok())
        .unwrap_or(0)
        / 1024
}

/// Elastic memory: keep the VM from touching more memory than it needs.
///
/// macOS never takes back a page a VM has written to, so the only way to stay
/// small is not to spread out in the first place. The guest gets what its
/// programs hold plus headroom; the rest sits in the memory balloon, untouched
/// and costing the Mac nothing. The size grows when programs hold more, and
/// never shrinks, since shrinking would give nothing back.
///
/// File cache does not count as need. The disk is already cached by macOS,
/// which can drop that cache when the Mac is short; a second copy in here
/// could never be returned. Writes are flushed early so they flow straight
/// through instead of piling up in the little cache there is.
/// Set by `trim`: the next report asks for just what is in use, even
/// though that is less than before.
static TRIM: AtomicBool = AtomicBool::new(false);
/// The memory, in MB, that `memory_manager` last asked the Mac for.
static HELD_MB: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn memory_manager(max_mb: u64) {
    const HEADROOM_MB: u64 = 512;
    let _ = std::fs::write("/proc/sys/vm/dirty_background_bytes", (16u64 << 20).to_string());
    let _ = std::fs::write("/proc/sys/vm/dirty_bytes", (128u64 << 20).to_string());
    let Some(mut host) = (0..200).find_map(|_| {
        connect_host(proto::MEMORY_PORT).or_else(|| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            None
        })
    }) else {
        return;
    };
    let mut target = 0;
    loop {
        let stat = std::fs::read_to_string("/proc/vmstat").unwrap_or_default();
        // The balloon's own pages count as used memory, so take them out.
        let balloon = stat.lines().find_map(|l| l.strip_prefix("nr_balloon_pages ")?.parse::<u64>().ok()).unwrap_or(0);
        let used =
            meminfo("MemTotal").saturating_sub(meminfo("MemAvailable")).saturating_sub(balloon * 4096 / (1 << 20));
        let trim = TRIM.swap(false, Ordering::SeqCst);
        let want = match trim {
            true => ((used + used / 8 + 64) / 64 + 1) * 64,
            false => ((used + used / 4 + HEADROOM_MB) / 64 + 1) * 64,
        }
        .min(max_mb);
        if want > target || trim {
            if writeln!(host, "{want}").is_err() {
                return;
            }
            target = want;
            HELD_MB.store(want, Ordering::SeqCst);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

/// A user as Docker names one, resolved against this guest's own files.
#[derive(Clone)]
struct Identity {
    uid: u32,
    gid: u32,
    groups: Vec<u32>,
    home: String,
}

fn identity(spec: &str, passwd: &str, groups: &str) -> Result<Identity, String> {
    let (user, group) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    let entry = passwd
        .lines()
        .map(|l| l.split(':').collect::<Vec<_>>())
        .find(|f| f.len() >= 6 && (f[0] == user || user.parse::<u32>().is_ok_and(|uid| f[2].parse() == Ok(uid))));
    let (name, uid, mut gid, home) = match (&entry, user.parse::<u32>()) {
        (Some(f), _) => {
            let number = |s: &str| s.parse::<u32>().map_err(|_| format!("bad /etc/passwd entry for {user}"));
            (f[0], number(f[2])?, number(f[3])?, f[5].to_string())
        }
        (None, Ok(uid)) => ("", uid, 0, "/".to_string()),
        (None, Err(_)) => return Err(format!("unable to find user {user}: no matching entries in passwd file")),
    };
    let group_lines = || groups.lines().map(|l| l.split(':').collect::<Vec<_>>()).filter(|f| f.len() >= 4);
    let mut extra = Vec::new();
    match group {
        Some(g) => {
            gid = match (group_lines().find(|f| f[0] == g), g.parse::<u32>()) {
                (_, Ok(gid)) => gid,
                (Some(f), _) => f[2].parse().map_err(|_| format!("bad /etc/group entry for {g}"))?,
                _ => return Err(format!("unable to find group {g}: no matching entries in group file")),
            };
        }
        // No group named: the user's other groups come along, as at login.
        None if !name.is_empty() => {
            extra = group_lines()
                .filter(|f| f[3].split(',').any(|m| m == name))
                .filter_map(|f| f[2].parse().ok())
                .collect();
        }
        None => {}
    }
    extra.retain(|&g| g != gid);
    extra.insert(0, gid);
    Ok(Identity { uid, gid, groups: extra, home })
}

fn set_window(fd: RawFd, rows: u16, cols: u16) {
    let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as _, &size) };
}

/// `mkdir -p` in system calls alone, for between fork and exec: each
/// folder on the way is made, and one that exists is left as it is.
unsafe fn make_dirs(path: &std::ffi::CStr) {
    let bytes = path.to_bytes();
    let mut buf = [0u8; 4096];
    if bytes.is_empty() || bytes.len() >= buf.len() {
        return;
    }
    buf[..bytes.len()].copy_from_slice(bytes);
    for i in 1..=bytes.len() {
        if i == bytes.len() || bytes[i] == b'/' {
            let saved = buf[i];
            buf[i] = 0;
            libc::mkdir(buf.as_ptr().cast(), 0o755);
            buf[i] = saved;
        }
    }
}

/// A new terminal: the side the agent keeps, and the side the command gets.
fn open_terminal(rows: u16, cols: u16) -> io::Result<(File, File)> {
    let (mut master, mut slave) = (0, 0);
    if unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    for fd in [master, slave] {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    if rows > 0 && cols > 0 {
        set_window(master, rows, cols);
    }
    Ok(unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) })
}

fn session(conn: File) {
    let mut reader = match conn.try_clone() {
        Ok(r) => r,
        Err(_) => return,
    };
    let writer = Arc::new(Mutex::new(conn));
    let send =
        |w: &Arc<Mutex<File>>, kind: u8, data: &[u8]| proto::write_frame(&mut *w.lock().unwrap(), kind, data).is_ok();

    let mut payload = Vec::new();
    let mut kind = proto::read_frame(&mut reader, &mut payload);
    // The rest of the session may be for one of the VM's cells.
    let mut cell: Option<String> = None;
    if let Ok(proto::CELL) = kind {
        let name = String::from_utf8_lossy(&payload).into_owned();
        if !cell::valid(&name) {
            send(&writer, proto::ERROR, b"bad container name");
            return;
        }
        cell = Some(name);
        kind = proto::read_frame(&mut reader, &mut payload);
    }
    let req = match kind {
        Ok(proto::EXEC) => proto::ExecRequest::decode(&payload),
        Ok(proto::CONNECT) => {
            let mut target = String::from_utf8_lossy(&payload).into_owned();
            drop(writer);
            let Ok(mut errors) = reader.try_clone() else { return };
            // @<cell>/<target>: a connection in that cell's network.
            if let Some((name, rest)) = target.strip_prefix('@').and_then(|t| t.split_once('/')) {
                if !cell::valid(name) {
                    let _ = proto::write_frame(&mut errors, proto::ERROR, b"bad container name");
                    return;
                }
                (cell, target) = (Some(name.to_string()), rest.to_string());
            }
            if let Some(cell) = &cell {
                if let Err(e) = cell::enter_network(cell) {
                    let _ = proto::write_frame(&mut errors, proto::ERROR, e.as_bytes());
                    return;
                }
            }
            // volume:/path: serve that folder to another VM.
            if let (None, Some(path)) = (&cell, target.strip_prefix("volume:")) {
                match volume(path).and_then(ninep::Server::new) {
                    Ok(mut server) => {
                        if proto::write_frame(&mut errors, proto::EXIT, &0i32.to_le_bytes()).is_ok() {
                            drop(errors);
                            server.run(reader);
                        }
                    }
                    Err(e) => drop(proto::write_frame(&mut errors, proto::ERROR, e.as_bytes())),
                }
                return;
            }
            // mount:ro|rw:/path: the connection is to such a server.
            if let (None, Some((mode, path))) =
                (&cell, target.strip_prefix("mount:").and_then(|rest| rest.split_once(':')))
            {
                if proto::write_frame(&mut errors, proto::EXIT, &0i32.to_le_bytes()).is_ok() {
                    drop(errors);
                    mount_remote(reader, mode == "ro", path);
                }
                return;
            }
            if let Err(e) = tunnel(reader, &target) {
                let _ = proto::write_frame(&mut errors, proto::ERROR, e.as_bytes());
            }
            return;
        }
        Ok(proto::ATTACH) => {
            drop(writer);
            return attach(reader, cell.unwrap_or_default());
        }
        Ok(proto::CONTROL) => {
            let command = String::from_utf8_lossy(&payload);
            let outcome = match &cell {
                Some(cell) => cell_control(cell, &command),
                None => control(&command),
            };
            match outcome {
                Ok(reply) => send(&writer, proto::EXIT, &[&0i32.to_le_bytes()[..], &reply].concat()),
                Err(e) => send(&writer, proto::ERROR, e.as_bytes()),
            };
            return;
        }
        _ => None,
    };
    let Some(req) = req else {
        send(&writer, proto::ERROR, b"expected a valid EXEC frame");
        return;
    };

    // In a cell: its namespaces, entered between fork and exec.
    let entry = match cell.as_deref().map(cell::entry) {
        Some(Ok(entry)) => Some(entry),
        Some(Err(e)) => {
            send(&writer, proto::ERROR, e.as_bytes());
            return;
        }
        None => None,
    };
    // The user database it is run from: the cell's, read as the cell sees it.
    let (passwd, groups) = match cell.as_deref() {
        Some(cell) => (cell::read_in(cell, "/etc/passwd"), cell::read_in(cell, "/etc/group")),
        None => (
            std::fs::read_to_string("/etc/passwd").unwrap_or_default(),
            std::fs::read_to_string("/etc/group").unwrap_or_default(),
        ),
    };
    let processes = match &entry {
        Some(entry) => match entry.processes.try_clone() {
            Ok(fd) => Some(fd),
            Err(e) => {
                send(&writer, proto::ERROR, e.to_string().as_bytes());
                return;
            }
        },
        None => None,
    };

    // Who runs it, and on what.
    let identity = match req.user.as_deref().map(|user| identity(user, &passwd, &groups)) {
        Some(Ok(identity)) => Some(identity),
        Some(Err(e)) => {
            send(&writer, proto::ERROR, e.as_bytes());
            return;
        }
        None => None,
    };
    let terminal = match req.tty.map(|(rows, cols)| match &entry {
        Some(entry) => entry.terminal().inspect(|(master, _)| set_window(master.as_raw_fd(), rows, cols)),
        None => open_terminal(rows, cols),
    }) {
        Some(Ok(pair)) => Some(pair),
        Some(Err(e)) => {
            send(&writer, proto::ERROR, format!("cannot open a terminal: {e}").as_bytes());
            return;
        }
        None => None,
    };

    let mut cmd = Command::new(&req.argv[0]);
    cmd.args(&req.argv[1..]);
    if let Some(who) = &identity {
        if !req.env.iter().any(|(k, _)| k == "HOME") {
            cmd.env("HOME", &who.home);
        }
    }
    cmd.envs(req.env.iter().map(|(k, v)| (k, v)));
    match &terminal {
        Some((_, slave)) => {
            if let Some(who) = &identity {
                unsafe { libc::fchown(slave.as_raw_fd(), who.uid, u32::MAX) };
            }
            let end = || slave.try_clone().map(Stdio::from);
            match (end(), end(), end()) {
                (Ok(i), Ok(o), Ok(e)) => cmd.stdin(i).stdout(o).stderr(e),
                _ => return,
            };
        }
        None => {
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        }
    }
    // In a cell the folder is the cell's, so it is entered after the cell.
    // A container's own folder is made if missing, as Docker does; a
    // command run in it later (`docker exec -w`) needs one that exists.
    let make = req.keep && req.cwd.is_some();
    let cwd = std::ffi::CString::new(req.cwd.clone().unwrap_or_else(|| "/".into())).unwrap_or_default();
    if let (Some(dir), None, false) = (&req.cwd, &entry, make) {
        if !std::path::Path::new(dir).is_dir() {
            send(&writer, proto::ERROR, format!("cannot enter {dir}: No such file or directory").as_bytes());
            return;
        }
    }
    let enter = req.cwd.is_some() && entry.is_none();
    let on_terminal = terminal.is_some();
    let who = identity.clone();
    let caps = req.caps;
    let no_new_privileges = req.no_new_privileges;
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(move || {
            if let Some(entry) = &entry {
                entry.join(&cwd)?;
            }
            // Still as root, so the folder is root's, as with Docker.
            if make {
                make_dirs(&cwd);
            }
            if (make || enter) && libc::chdir(cwd.as_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            // The agent is exempt from out-of-memory kills; what it runs is not.
            let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
            if fd >= 0 {
                libc::write(fd, c"0".as_ptr() as *const _, 1);
                libc::close(fd);
            }
            if on_terminal {
                // Its own session, with the terminal in control: Ctrl-C and
                // window changes then reach it the usual way.
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            }
            if no_new_privileges && libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1u64, 0u64, 0u64, 0u64) != 0 {
                return Err(io::Error::last_os_error());
            }
            // Capabilities outside the allowed set leave the bounding set, so
            // neither the command nor anything it starts can get them back.
            // As root it keeps exactly what remains; as anyone else, none.
            if let Some(keep) = caps {
                for cap in (0..64).filter(|cap| keep >> cap & 1 == 0) {
                    let dropped = libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) == 0;
                    // Numbers past the kernel's last capability are refused.
                    if !dropped && io::Error::last_os_error().raw_os_error() != Some(libc::EINVAL) {
                        return Err(io::Error::last_os_error());
                    }
                }
            }
            if let Some(who) = &who {
                if libc::setgroups(who.groups.len(), who.groups.as_ptr()) != 0
                    || libc::setgid(who.gid) != 0
                    || libc::setuid(who.uid) != 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    // In a cell it is born in the cell's process namespace.
    let spawned = match &processes {
        Some(processes) => cell::spawn_inside(processes, || cmd.spawn()).unwrap_or_else(|e| Err(io::Error::other(e))),
        None => cmd.spawn(),
    };
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            send(&writer, proto::ERROR, format!("{}: {e}", req.argv[0]).as_bytes());
            return;
        }
    };
    drop(cmd); // closes this side's copies of the terminal
    let master = terminal.map(|(master, _)| master);
    let Ok(conn) = reader.try_clone() else { return };
    drop(writer);
    let run = Arc::new(Run {
        pid: child.id() as libc::pid_t,
        on_terminal,
        keep: req.keep,
        done: AtomicBool::new(false),
        stdin: Mutex::new(None),
        out: Mutex::new(Out { conn: Some(conn), turn: 0, held: Default::default(), held_bytes: 0, exit: None }),
    });
    if run.keep {
        let key = cell.clone().unwrap_or_default();
        let mut kept = KEPT.lock().unwrap();
        kept.retain(|(other, _)| *other != key);
        kept.push((key, run.clone()));
    }

    // Each pump reports when its source reaches the end.
    let (pumped, pumps) = std::sync::mpsc::channel::<()>();
    let pump = |mut src: Box<dyn Read + Send>, kind: u8| {
        let (run, pumped) = (run.clone(), pumped.clone());
        std::thread::spawn(move || {
            let mut buf = vec![0u8; proto::CHUNK];
            while let Ok(n) = src.read(&mut buf) {
                if n == 0 || !run.emit(kind, &buf[..n]) {
                    break;
                }
            }
            let _ = pumped.send(());
        });
    };
    let sources = match &master {
        Some(master) => {
            let (Ok(output), Ok(input)) = (master.try_clone(), master.try_clone()) else { return };
            pump(Box::new(output), proto::STDOUT);
            *run.stdin.lock().unwrap() = Some(input);
            1
        }
        None => {
            pump(Box::new(child.stdout.take().unwrap()), proto::STDOUT);
            pump(Box::new(child.stderr.take().unwrap()), proto::STDERR);
            *run.stdin.lock().unwrap() = child.stdin.take().map(|s| File::from(std::os::fd::OwnedFd::from(s)));
            2
        }
    };
    let input = run.clone();
    std::thread::spawn(move || input.take_input(reader, 0));

    let code = match child.wait() {
        Ok(status) => {
            use std::os::unix::process::ExitStatusExt;
            status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
        }
        Err(_) => -1,
    };
    run.done.store(true, Ordering::SeqCst);
    // Drain remaining output. A background process the command left behind
    // can hold the pipes open indefinitely, so do not wait for it for long.
    let grace = std::time::Instant::now() + std::time::Duration::from_millis(100);
    for _ in 0..sources {
        let left = grace.saturating_duration_since(std::time::Instant::now());
        if pumps.recv_timeout(left).is_err() {
            break;
        }
    }
    let mut out = run.out.lock().unwrap();
    out.exit = Some(code);
    out.report_exit();
}

/// A command the agent runs, and the session its output goes to.
struct Run {
    pid: libc::pid_t,
    on_terminal: bool,
    /// It outlives its session: output is held back until one attaches.
    keep: bool,
    done: AtomicBool,
    stdin: Mutex<Option<File>>,
    out: Mutex<Out>,
}

struct Out {
    conn: Option<File>,
    /// Which session `conn` is: one more with every attach.
    turn: u64,
    /// Output nobody was there to take, oldest first.
    held: std::collections::VecDeque<(u8, Vec<u8>)>,
    held_bytes: usize,
    exit: Option<i32>,
}

/// The commands started with `keep`, also after they have ended: their
/// exit codes are still owed to whoever attaches. One per cell, by name;
/// the VM's own under "".
static KEPT: Mutex<Vec<(String, Arc<Run>)>> = Mutex::new(Vec::new());

/// How much output is held back with no session. Past it the oldest goes:
/// a container must not stall, nor fill the VM's memory, because nobody is
/// reading its log.
const HELD_MAX: usize = 4 << 20;

impl Out {
    /// Tell the session, if there is one, how the command ended.
    fn report_exit(&mut self) {
        if let (Some(code), Some(conn)) = (self.exit, self.conn.as_mut()) {
            let _ = proto::write_frame(conn, proto::EXIT, &code.to_le_bytes());
            unsafe { libc::shutdown(conn.as_raw_fd(), libc::SHUT_RDWR) };
        }
    }
}

impl Run {
    /// Pass output on. False once nobody will ever take it.
    fn emit(&self, kind: u8, payload: &[u8]) -> bool {
        let mut out = self.out.lock().unwrap();
        if let Some(conn) = out.conn.as_mut() {
            if proto::write_frame(conn, kind, payload).is_ok() {
                return true;
            }
            out.conn = None;
        }
        if !self.keep {
            return false;
        }
        out.held_bytes += payload.len();
        out.held.push_back((kind, payload.to_vec()));
        while out.held_bytes > HELD_MAX {
            let Some((_, oldest)) = out.held.pop_front() else { break };
            out.held_bytes -= oldest.len();
        }
        true
    }

    /// Client -> command: input, signals and window sizes, for as long as
    /// the session lasts. A client that vanishes takes the command with it,
    /// unless the command is kept.
    fn take_input(&self, mut reader: File, turn: u64) {
        let mut payload = Vec::new();
        loop {
            match proto::read_frame(&mut reader, &mut payload) {
                // A terminal has no end of input; it stays open for the command.
                Ok(proto::STDIN) if payload.is_empty() && !self.on_terminal => *self.stdin.lock().unwrap() = None,
                Ok(proto::STDIN) => {
                    let mut stdin = self.stdin.lock().unwrap();
                    if stdin.as_mut().is_some_and(|s| s.write_all(&payload).is_err()) {
                        *stdin = None;
                    }
                }
                Ok(proto::SIGNAL) if payload.len() == 1 => {
                    if !self.done.load(Ordering::SeqCst) {
                        unsafe { libc::kill(self.pid, payload[0] as i32) };
                    }
                }
                Ok(proto::RESIZE) if payload.len() == 4 => {
                    if let (true, Some(s)) = (self.on_terminal, self.stdin.lock().unwrap().as_ref()) {
                        let rows = u16::from_le_bytes([payload[0], payload[1]]);
                        let cols = u16::from_le_bytes([payload[2], payload[3]]);
                        set_window(s.as_raw_fd(), rows, cols);
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    if self.keep {
                        // Output is held back from here on, not written
                        // into a connection nobody reads.
                        let mut out = self.out.lock().unwrap();
                        if out.turn == turn {
                            out.conn = None;
                        }
                    } else if !self.done.load(Ordering::SeqCst) {
                        unsafe { libc::kill(self.pid, libc::SIGKILL) };
                    }
                    return;
                }
            }
        }
    }
}

/// A session that opened with ATTACH: it takes over the kept command.
fn attach(reader: File, cell: String) {
    let found = KEPT.lock().unwrap().iter().find(|(name, _)| *name == cell).map(|(_, run)| run.clone());
    let Some(run) = found else {
        let mut reader = reader;
        let _ = proto::write_frame(&mut reader, proto::ERROR, b"no command to attach to");
        return;
    };
    let turn = {
        let mut out = run.out.lock().unwrap();
        let Ok(mut conn) = reader.try_clone() else { return };
        if let Some(old) = out.conn.take() {
            unsafe { libc::shutdown(old.as_raw_fd(), libc::SHUT_RDWR) };
        }
        // What was held back goes first, in order: nothing new is written
        // while this holds the lock.
        while let Some((kind, bytes)) = out.held.pop_front() {
            out.held_bytes -= bytes.len();
            if proto::write_frame(&mut conn, kind, &bytes).is_err() {
                out.held_bytes += bytes.len();
                out.held.push_front((kind, bytes));
                return;
            }
        }
        out.turn += 1;
        out.conn = Some(conn);
        out.report_exit();
        out.turn
    };
    run.take_input(reader, turn);
}

/// Filtered networking: offer an HTTP proxy on loopback and hand every
/// connection, as is, to the host. The allowlist is enforced there.
fn proxy_relay() {
    let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", proto::GUEST_PROXY_PORT)) else {
        return log("proxy: cannot listen on loopback");
    };
    for client in listener.incoming().flatten() {
        std::thread::spawn(move || {
            let Some(host) = connect_host(proto::PROXY_PORT) else { return };
            let client = File::from(std::os::fd::OwnedFd::from(client));
            let (Ok(client2), Ok(host2)) = (client.try_clone(), host.try_clone()) else { return };
            let up = std::thread::spawn(move || {
                copy(&client2, &host2);
                unsafe { libc::shutdown(host2.as_raw_fd(), libc::SHUT_WR) };
            });
            copy(&host, &client);
            unsafe { libc::shutdown(client.as_raw_fd(), libc::SHUT_RDWR) };
            let _ = up.join();
        });
    }
}

fn agent() -> ! {
    let listener = listen_sessions();
    if boot_option("portal.proxy").is_some() {
        std::thread::spawn(proxy_relay);
    }
    if let Some(max_mb) = boot_option("portal.memory").and_then(|v| v.parse().ok()) {
        std::thread::spawn(move || memory_manager(max_mb));
    }
    std::thread::spawn(|| ready_link());
    loop {
        let (mut peer, mut len) = (vsock_addr(0, 0), ADDR_LEN);
        let fd = unsafe {
            libc::accept4(listener, &mut peer as *mut _ as *mut libc::sockaddr, &mut len, libc::SOCK_CLOEXEC)
        };
        if fd >= 0 {
            let conn = unsafe { File::from_raw_fd(fd) };
            // Sessions come from the Mac only: a program in here must not
            // reach the agent and have it run something with full rights.
            if peer.svm_cid == libc::VMADDR_CID_HOST {
                std::thread::spawn(move || session(conn));
            }
        }
    }
}

fn main() {
    // A cell's holder (see `cell`), started by the agent.
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 3 && args[1] == "cell" {
        cell::holder_main(&args[2]);
    }
    if std::process::id() != 1 {
        eprintln!("portal-guest must run as PID 1");
        std::process::exit(1);
    }
    mount(c"devtmpfs", c"/dev", c"devtmpfs");
    mount(c"proc", c"/proc", c"proc");
    mount(c"sysfs", c"/sys", c"sysfs");
    mount(c"tmpfs", c"/tmp", c"tmpfs");
    mount(c"tmpfs", c"/run", c"tmpfs");
    mount(c"devpts", c"/dev/pts", c"devpts");
    // Programs log by opening these (nginx's log files are links to them).
    for (target, link) in [
        (c"/proc/self/fd", c"/dev/fd"),
        (c"/proc/self/fd/0", c"/dev/stdin"),
        (c"/proc/self/fd/1", c"/dev/stdout"),
        (c"/proc/self/fd/2", c"/dev/stderr"),
    ] {
        unsafe { libc::symlink(target.as_ptr(), link.as_ptr()) };
    }
    mount(c"tmpfs", c"/dev/shm", c"tmpfs");
    mount(c"cgroup2", c"/sys/fs/cgroup", c"cgroup2");
    load_group("core");
    loopback_up();
    let wants_network = boot_option("portal.net").is_some();
    let dhcp = if wants_network { network_start() } else { None };
    if !wants_network && boot_option("portal.l2").is_some() {
        load_group("net");
    }
    let rosetta = boot_option("portal.rosetta").is_some();
    // Alpine ships fuse with virtiofs. A device mapping can need it even
    // when there are no shared directories.
    let needs_fuse = boot_options("portal.device").iter().any(|d| d.starts_with("/dev/fuse:"));
    if !boot_options("portal.mount").is_empty() || rosetta || needs_fuse {
        load_group("share");
    }
    if rosetta {
        load_group("rosetta");
    }
    if let Some(dev) = boot_option("portal.root") {
        load_group("disk");
        if let Err(e) = switch_root(&dev) {
            log(&e);
            unsafe { libc::reboot(libc::RB_POWER_OFF) };
        }
    } else if boot_option("portal.disk").is_some() {
        load_group("disk");
    }
    mount_volumes();
    mount_tmpfs();
    mount_shares();
    mount_binds();
    if boot_option("portal.dev").as_deref() == Some("clean") {
        if let Err(e) = clean_dev() {
            log(&format!("/dev: {e}"));
        }
    }
    if rosetta {
        if let Err(e) = register_rosetta() {
            log(&format!("rosetta: {e}"));
        }
    }
    if boot_option("portal.proxy").is_some() {
        let proxy = format!("http://127.0.0.1:{}", proto::GUEST_PROXY_PORT);
        for name in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"] {
            std::env::set_var(name, &proxy);
        }
        std::env::set_var("no_proxy", "localhost,127.0.0.1");
        std::env::set_var("NO_PROXY", "localhost,127.0.0.1");
    }
    std::env::set_var("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin");
    std::env::set_var("HOME", "/root");
    std::env::set_var("TERM", "dumb");
    let _ = std::env::set_current_dir("/root");

    // An image can bring a boot hook (start services, load modules). It runs
    // to completion before the sandbox reports ready, so with a warm pool its
    // cost is paid ahead of time.
    if std::path::Path::new("/etc/portal/boot").exists() {
        match Command::new("/etc/portal/boot").stdin(Stdio::null()).status() {
            Ok(s) if s.success() => {}
            other => log(&format!("/etc/portal/boot: {other:?}")),
        }
    }

    // The network is up before the sandbox reports ready, but a boot hook
    // that needs it immediately must wait for the default route itself.
    let mut renewal = None;
    if wants_network {
        match (network_lease(), dhcp) {
            (Some(lease), dhcp) => {
                network_names(&lease);
                renewal = dhcp.map(|dhcp| (dhcp, lease));
            }
            (None, dhcp) => network_finish(dhcp),
        }
    }

    // When the guest runs out of memory the kernel kills processes to make
    // room. It must never pick the agent: without it the host cannot reach
    // this VM. Programs the agent starts are made killable again (see
    // `session`); anything the boot hook started keeps its own setting.
    let _ = std::fs::write("/proc/self/oom_score_adj", "-1000");

    let mut restarts = 0;
    let mut agent_pid = unsafe { libc::fork() };
    if agent_pid == 0 {
        agent();
    }
    // After the fork, which would copy only one of this process's threads.
    if let Some((dhcp, lease)) = renewal {
        std::thread::spawn(move || network_renewed(dhcp, &lease));
    }
    // PID 1: reap everything. The agent exiting cleanly is the host asking
    // for shutdown; the agent dying any other way is an accident, and the VM
    // (and whatever runs in it) carries on with a new agent.
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
        if pid < 0 || (pid == agent_pid && libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0) {
            unsafe {
                libc::sync();
                libc::reboot(libc::RB_POWER_OFF);
            }
        }
        if pid == agent_pid {
            restarts += 1;
            if restarts > 20 {
                // Something is wrong with the agent itself, not an accident.
                log("the agent keeps dying; shutting down");
                unsafe { libc::reboot(libc::RB_POWER_OFF) };
            }
            log(&format!("the agent died (wait status {status:#x}); starting a new one"));
            report_memory_kills();
            std::thread::sleep(std::time::Duration::from_millis(100));
            agent_pid = unsafe { libc::fork() };
            if agent_pid == 0 {
                agent();
            }
        }
    }
}

/// Copy the kernel's recent messages that mention any of `words` to the
/// console log.
fn report_kernel(words: &[&str]) {
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(mut kmsg) = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(dev("kmsg")) else { return };
    let mut record = vec![0u8; 8192];
    let mut found = Vec::new();
    while let Ok(n) = kmsg.read(&mut record) {
        let line = String::from_utf8_lossy(&record[..n]);
        let text = line.split_once(';').map_or(line.to_string(), |(_, text)| text.trim().to_string());
        if words.iter().any(|w| text.contains(w)) {
            found.push(text);
        }
    }
    for line in found.iter().rev().take(12).rev() {
        log(&format!("kernel: {line}"));
    }
}

/// Copy the kernel's out-of-memory kill reports to the console log, which is
/// where someone will look after a VM misbehaves.
fn report_memory_kills() {
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(mut kmsg) = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(dev("kmsg")) else { return };
    let mut record = vec![0u8; 8192];
    let mut kills = Vec::new();
    // Each read returns one record; it fails when there are no more.
    while let Ok(n) = kmsg.read(&mut record) {
        let line = String::from_utf8_lossy(&record[..n]);
        if line.contains("Out of memory") || line.contains("invoked oom-killer") {
            kills.push(line.split_once(';').map_or(line.to_string(), |(_, text)| text.trim().to_string()));
        }
    }
    for kill in kills.iter().rev().take(12).rev() {
        log(&format!("kernel: {kill}"));
    }
}
