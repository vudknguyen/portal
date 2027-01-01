//! portald: owns sandbox lifecycle. One runner process per sandbox.
//!
//! Control protocol: JSON lines over `portald.sock`. Requests carry `op`
//! (`create`, `fork`, `snapshot`, `forward`, `list`, `images`, `remove_image`,
//! `destroy`, `ping`, `shutdown`); replies carry `ok` and either the result
//! fields or `error`.
//! Exec traffic never passes through here: clients talk to the sandbox's own
//! socket.
//!
//! Disks: an image with a `rootfs.img` gives every sandbox its own
//! copy-on-write clone of it (APFS clonefile: instant, no space until
//! written). `fork` and `snapshot` clone a running sandbox's disk the same
//! way, with the guest filesystem frozen and the VM paused for the instant
//! the clone takes.
//!
//! Warm pool: for every spec that has been asked for (and the default spec at
//! startup), the daemon keeps `PORTAL_POOL` (default 1) booted-then-paused VMs
//! ready. `create` resumes one (about a millisecond) instead of booting, and a
//! background thread boots its replacement. A paused VM uses no CPU.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::{client, paths};

#[derive(Clone, PartialEq, Eq, Hash)]
struct Spec {
    image: String,
    cpus: u64,
    mem_mb: u64,
    /// "none", "nat" or "filtered".
    net: String,
    /// Hosts a filtered sandbox may reach (`host`, `*.domain`, `host:port`).
    allow: Vec<String>,
    /// Attach this file as a raw, writable, non-root disk (image building).
    raw_disk: Option<String>,
    /// Host folders shared into the guest: (host path, guest path, read-only).
    mounts: Vec<(String, String, bool)>,
    /// Private network segments to join, one network device each, in this
    /// order (see switch.rs).
    l2: Vec<String>,
    /// Boot from a clone of this root disk instead of the image's own.
    root_disk: Option<String>,
    /// Boot from this very disk, which the caller owns: no clone is made
    /// and nothing is deleted when the VM goes away.
    boot_disk: Option<String>,
    /// A persistent second disk (vdb in the guest), created by the caller.
    data_disk: Option<String>,
    /// Volume disks the guest mounts: (host disk, guest path, read-only).
    volumes: Vec<(String, String, bool)>,
    /// Single files bound into place inside the guest: (guest source, guest
    /// path, read-only). The source is a file in one of `mounts`.
    binds: Vec<(String, String, bool)>,
    /// Guest paths that get a memory-backed folder.
    tmpfs: Vec<String>,
    /// A /dev with only the usual devices plus these (VM path, path in the
    /// root), as Docker gives a container; None keeps the VM's whole /dev.
    devices: Option<Vec<(String, String)>>,
    /// Hand memory the guest is not using back to macOS, and give it back to
    /// the guest (up to `mem_mb`) when it needs more.
    elastic: bool,
    /// Run x86-64 programs with Rosetta.
    rosetta: bool,
}

struct Sandbox {
    id: String,
    spec: Spec,
    /// The runner, when this daemon started it; one taken over from an
    /// earlier daemon is known by its process id alone.
    child: Option<Child>,
    pid: libc::pid_t,
    /// Runner command channel. Closing it stops a runner that is not kept.
    control: BufReader<UnixStream>,
    /// The request it was created for, and whether it outlives the daemon
    /// (see `keep`).
    req: Value,
    kept: bool,
    /// This sandbox's own root disk clone, deleted with it.
    disk: Option<PathBuf>,
    /// Host addresses forwarded into the guest; socket files are removed with it.
    forwards: Vec<String>,
    boot_ms: u64,
    created: u64,
    /// Its network identity, given back when the sandbox is gone.
    _mac: Option<Mac>,
}

/// One of a small set of MAC addresses that VMs on the NAT network take
/// turns with.
///
/// macOS gives each new MAC address on that network its own IP address
/// from a pool of about 250 and keeps it reserved for about an hour after
/// the VM is gone. With a random MAC per VM, a busy hour of containers uses
/// the pool up, after which a new VM waits a long time for an address or
/// gets none. Reusing the lowest free
/// MAC keeps the number of reservations at the largest number of VMs that
/// ever ran at once.
struct Mac(u16);

static MACS_IN_USE: Mutex<std::collections::BTreeSet<u16>> = Mutex::new(std::collections::BTreeSet::new());

impl Mac {
    /// The address a sandbox taken over from an earlier daemon already has.
    fn claim(number: u16) -> Mac {
        MACS_IN_USE.lock().unwrap().insert(number);
        Mac(number)
    }

    fn take() -> Option<Mac> {
        let mut in_use = MACS_IN_USE.lock().unwrap();
        let free = (0..=u16::MAX).find(|n| !in_use.contains(n))?;
        in_use.insert(free);
        Some(Mac(free))
    }

    /// Locally administered, so it cannot collide with a real device's.
    /// Each Portal home has its own block, so two daemons on one Mac (the
    /// usual one and a test suite's) never hand out the same address.
    fn address(&self) -> String {
        format!("02:50:4f:{:02x}:{:02x}:{:02x}", 0x52 + Mac::home_block(), self.0 >> 8, self.0 & 0xff)
    }

    /// 0 for the usual home (~/.portal), 1 to 15 for any other, from its path.
    fn home_block() -> u8 {
        static BLOCK: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *BLOCK.get_or_init(|| {
            let home = paths::home();
            let usual = PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".portal");
            if home == usual {
                return 0;
            }
            // FNV-1a: stable across runs, unlike the standard hasher.
            let hash =
                home.to_string_lossy().bytes().fold(0x811c9dc5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x01000193));
            1 + (hash % 15) as u8
        })
    }
}

impl Mac {
    /// An address on the NAT network for this VM to fall back on, as
    /// `ADDRESS:GATEWAY`, counted down from the top of the range: macOS
    /// hands its own out from the bottom. Only the first VMs get one, so
    /// the two cannot meet in ordinary use. The usual home takes .254 down
    /// to .155; any other home .154 down to .115.
    fn fallback(&self) -> Option<String> {
        let gateway = Mac::gateway();
        let [a, b, c, _] = gateway.octets();
        let (top, count) = if Mac::home_block() == 0 { (254, 100) } else { (154, 40) };
        (self.0 < count).then(|| format!("{a}.{b}.{c}.{}:{gateway}", top - self.0))
    }

    /// The Mac's address on the NAT network: 192.168.64.1 unless it has been
    /// changed in the system's settings for shared VM networks.
    fn gateway() -> std::net::Ipv4Addr {
        static GATEWAY: std::sync::OnceLock<std::net::Ipv4Addr> = std::sync::OnceLock::new();
        *GATEWAY.get_or_init(|| {
            Command::new("/usr/bin/defaults")
                .args(["read", "/Library/Preferences/SystemConfiguration/com.apple.vmnet.plist", "Shared_Net_Address"])
                .output()
                .ok()
                .and_then(|out| String::from_utf8_lossy(&out.stdout).trim().parse().ok())
                .unwrap_or(std::net::Ipv4Addr::new(192, 168, 64, 1))
        })
    }

    /// The address macOS has already leased to this MAC, as
    /// `ADDRESS:GATEWAY`, if the lease is good for a while yet. The VM uses
    /// it from the start and renews it on the side, rather than have every
    /// boot wait for DHCP, which takes longer than the kernel does.
    fn lease(&self) -> Option<String> {
        // PORTAL_LEASES names another file, for the smoke suite to be wrong in.
        let file = std::env::var("PORTAL_LEASES").unwrap_or("/var/db/dhcpd_leases".into());
        let leases = std::fs::read_to_string(file).ok()?;
        let gateway = Mac::gateway();
        leased(&leases, &self.address(), gateway, now()).map(|address| format!("{address}:{gateway}"))
    }
}

/// The address `leases` (macOS's /var/db/dhcpd_leases) holds for `mac` on
/// the /24 network of `gateway`, if it stays valid for two more minutes:
/// time enough to renew it. The file writes the MAC's bytes without leading
/// zeros, after the hardware type (1), and when the lease ends in hex.
fn leased(leases: &str, mac: &str, gateway: std::net::Ipv4Addr, now: u64) -> Option<std::net::Ipv4Addr> {
    let bytes: Option<Vec<String>> =
        mac.split(':').map(|b| u8::from_str_radix(b, 16).ok().map(|b| format!("{b:x}"))).collect();
    let hardware = format!("1,{}", bytes?.join(":"));
    let latest = leases
        .split('}')
        .filter_map(|entry| {
            let field = |key: &str| entry.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='));
            let ends = u64::from_str_radix(field("lease")?.strip_prefix("0x")?, 16).ok()?;
            let address: std::net::Ipv4Addr = field("ip_address")?.parse().ok()?;
            (field("hw_address")? == hardware).then_some((ends, address))
        })
        .max()?;
    let (ends, address) = latest;
    (ends > now + 120 && address != gateway && address.octets()[..3] == gateway.octets()[..3]).then_some(address)
}

impl Drop for Mac {
    fn drop(&mut self) {
        MACS_IN_USE.lock().unwrap().remove(&self.0);
    }
}

impl Sandbox {
    /// Send "pause" or "resume" to the runner and wait for its verdict.
    fn command(&mut self, cmd: &str) -> Result<(), String> {
        self.query(cmd).map(drop)
    }

    /// A command whose answer carries a value: what follows "ok ".
    fn query(&mut self, cmd: &str) -> Result<String, String> {
        writeln!(self.control.get_mut(), "{cmd}").map_err(|e| e.to_string())?;
        let mut line = String::new();
        self.control.read_line(&mut line).map_err(|e| e.to_string())?;
        let line = line.trim();
        match line.strip_prefix("ok") {
            Some(rest) if rest.is_empty() || rest.starts_with(' ') => Ok(rest.trim().to_string()),
            _ => Err(format!("{cmd}: {}", line.strip_prefix("err ").unwrap_or("runner died"))),
        }
    }

    /// Clone the root disk to `dest` at a consistent point: guest filesystem
    /// flushed and frozen, VM paused, for the instant the clone takes.
    fn clone_disk(&mut self, dest: &Path) -> Result<(), String> {
        let disk = self.disk.clone().ok_or("sandbox has no disk (its image runs from memory)")?;
        client::control(&self.id, "freeze")?;
        let cloned = self.command("pause").and_then(|()| {
            let cloned = clone_file(&disk, dest);
            self.command("resume").and(cloned)
        });
        client::control(&self.id, "thaw")?;
        cloned
    }

    fn running(&mut self) -> bool {
        match &mut self.child {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => unsafe { libc::kill(self.pid, 0) == 0 },
        }
    }

    /// Have the VM outlive this daemon: its runner stays when the daemon's
    /// connection ends, and what the next daemon needs to take it over is
    /// written down.
    fn keep(&mut self) -> Result<(), String> {
        self.command("keep")?;
        self.kept = true;
        self.record();
        Ok(())
    }

    fn record(&self) {
        if !self.kept {
            return;
        }
        let record = json!({
            "id": self.id, "req": self.req, "disk": self.disk, "forwards": self.forwards,
            "boot_ms": self.boot_ms, "created": self.created, "mac": self._mac.as_ref().map(|mac| mac.0),
        });
        let path = paths::sandbox_record(&self.id);
        let tmp = path.with_extension("tmp");
        if let Err(e) = std::fs::write(&tmp, record.to_string()).and_then(|()| std::fs::rename(&tmp, &path)) {
            eprintln!("[portald] cannot record sandbox {}: {e}", self.id);
        }
    }

    /// A sandbox an earlier daemon kept, if its runner still answers.
    fn adopt(record: &Value) -> Result<Sandbox, String> {
        let id = record["id"].as_str().filter(|id| paths::is_safe_name(id)).ok_or("no id")?.to_string();
        let spec = parse_spec(&record["req"])?;
        let control = UnixStream::connect(paths::sandbox_control(&id)).map_err(|e| e.to_string())?;
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        use std::os::fd::AsRawFd;
        if unsafe {
            libc::getsockopt(
                control.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                &mut pid as *mut _ as *mut _,
                &mut len,
            )
        } != 0
            || pid <= 0
        {
            return Err("cannot tell which process the runner is".into());
        }
        // Its private network devices: the runner hands over their switch ends.
        (&control).write_all(b"l2\n").map_err(|e| e.to_string())?;
        let (reply, ends) = crate::runner::receive_with_files(&control)?;
        if reply != "ok" || ends.len() != spec.l2.len() {
            return Err(format!("runner answered {reply:?} with {} network devices for {}", ends.len(), spec.l2.len()));
        }
        for (segment, end) in spec.l2.iter().zip(ends) {
            crate::switch::plug(segment, &id, end);
        }
        Ok(Sandbox {
            spec,
            child: None,
            pid,
            control: BufReader::new(control),
            req: record["req"].clone(),
            kept: true,
            disk: record["disk"].as_str().map(PathBuf::from),
            forwards: record["forwards"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|f| f.as_str().map(String::from))
                .collect(),
            boot_ms: record["boot_ms"].as_u64().unwrap_or(0),
            created: record["created"].as_u64().unwrap_or(0),
            _mac: record["mac"].as_u64().map(|number| Mac::claim(number as u16)),
            id,
        })
    }

    fn stop(mut self) {
        crate::switch::unplug(&self.id);
        // A VM that stopped by itself leaves its console log behind as
        // evidence; one we stop does not.
        if !self.running() {
            let log = paths::console_log(&self.id);
            let _ = std::fs::rename(&log, log.with_extension("exited"));
            eprintln!(
                "[portald] sandbox {} had stopped on its own; console kept at {}",
                self.id,
                log.with_extension("exited").display()
            );
        }
        match &mut self.child {
            Some(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            None => unsafe {
                libc::kill(self.pid, libc::SIGKILL);
                // Not a child of this daemon: wait for it to be gone, so
                // that its disks are free when this returns.
                for _ in 0..2000 {
                    if libc::kill(self.pid, 0) != 0 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            },
        }
        cleanup_files(&self.id);
        for path in self.forwards.iter().filter(|f| f.starts_with('/')) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Default)]
pub(crate) struct State {
    active: HashMap<String, Sandbox>,
    pool: HashMap<Spec, Vec<Sandbox>>,
    /// Pool boots in flight, so concurrent creates do not over-fill.
    warming: HashMap<Spec, usize>,
    /// Specs by last use, most recent first; decides what the pool evicts.
    recent: Vec<Spec>,
}

pub(crate) type Shared = Arc<Mutex<State>>;

/// Spare VMs kept booted and paused for the next `create` of the same kind
/// (`PORTAL_POOL`). None by default: a VM boots in about 0.3 seconds, and a
/// spare saves only some 40 ms of that while holding 55 MB of the Mac's
/// memory. Docker containers never use one.
fn pool_size() -> usize {
    std::env::var("PORTAL_POOL").ok().and_then(|s| s.parse().ok()).unwrap_or(0)
}

/// Most warm VMs kept across all specs (`PORTAL_POOL_MAX`, default 3). Each
/// holds its guest's touched memory, so the pool must not grow with every
/// spec ever requested.
fn pool_max() -> usize {
    std::env::var("PORTAL_POOL_MAX").ok().and_then(|s| s.parse().ok()).unwrap_or(3)
}

/// Remove warm VMs of the least recently used specs until the pool fits.
fn evict(s: &mut State) -> Vec<Sandbox> {
    let mut evicted = Vec::new();
    while s.pool.values().map(Vec::len).sum::<usize>() > pool_max() {
        let rank = |spec: &Spec| s.recent.iter().position(|r| r == spec).unwrap_or(usize::MAX);
        let Some(coldest) =
            s.pool.iter().filter(|(_, v)| !v.is_empty()).map(|(k, _)| k).max_by_key(|k| rank(k)).cloned()
        else {
            break;
        };
        evicted.extend(s.pool.get_mut(&coldest).and_then(Vec::pop));
        if s.pool.get(&coldest).is_some_and(Vec::is_empty) {
            s.pool.remove(&coldest);
        }
    }
    evicted
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn new_id() -> String {
    let mut bytes = [0u8; 4];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).expect("/dev/urandom");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Copy-on-write clone where the filesystem supports it (APFS), else a copy.
pub(crate) fn clone_file(src: &Path, dst: &Path) -> Result<(), String> {
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    if unsafe { libc::clonefile(c(src).as_ptr(), c(dst).as_ptr(), 0) } == 0 {
        return Ok(());
    }
    std::fs::copy(src, dst).map(drop).map_err(|e| format!("copy {}: {e}", src.display()))
}

fn cleanup_files(id: &str) {
    let _ = std::fs::remove_file(paths::sandbox_socket(id));
    let _ = std::fs::remove_file(paths::sandbox_control(id));
    let _ = std::fs::remove_file(paths::sandbox_record(id));
    let _ = std::fs::remove_file(paths::console_log(id));
    let _ = std::fs::remove_file(paths::sandbox_disk(id));
}

fn parse_spec(req: &Value) -> Result<Spec, String> {
    let image = req["image"].as_str().unwrap_or("minimal");
    if !paths::is_safe_name(image) {
        return Err(format!("invalid image name: {image}"));
    }
    let net = req["net"].as_str().unwrap_or("none");
    if !matches!(net, "none" | "nat" | "filtered") {
        return Err(format!("unknown network mode '{net}' (none, nat, filtered)"));
    }
    let mut allow: Vec<String> = Vec::new();
    for entry in req["allow"].as_array().into_iter().flatten() {
        let entry = entry.as_str().unwrap_or("");
        let ok = !entry.is_empty()
            && entry.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'*' | b':'))
            && (!entry.contains('*') || (entry.starts_with("*.") && entry.matches('*').count() == 1));
        if !ok {
            return Err(format!("bad allowlist entry '{entry}' (use host, *.domain or host:port)"));
        }
        allow.push(entry.to_ascii_lowercase());
    }
    allow.sort();
    allow.dedup();
    if !allow.is_empty() && net != "filtered" {
        return Err("an allowlist needs net=filtered".into());
    }
    let mut mounts = Vec::new();
    for m in req["mounts"].as_array().into_iter().flatten() {
        let (host, guest) = (m["host"].as_str().unwrap_or(""), m["guest"].as_str().unwrap_or(""));
        // Clients resolve paths; the daemon's own working directory must
        // never decide what a relative path means.
        if !host.starts_with('/') {
            return Err(format!("mount source '{host}' must be an absolute path"));
        }
        let host = std::fs::canonicalize(host).map_err(|e| format!("mount {host}: {e}"))?;
        if !host.is_dir() {
            return Err(format!("mount {}: not a directory", host.display()));
        }
        if !guest.starts_with('/') || guest.contains(|c: char| c.is_whitespace() || c == ':') {
            return Err(format!("mount target '{guest}' must be an absolute path without spaces or colons"));
        }
        mounts.push((host.to_string_lossy().into_owned(), guest.to_string(), m["ro"].as_bool().unwrap_or(false)));
    }
    // These end up as words on the guest's kernel command line.
    let plain = |path: &str| path.starts_with('/') && !path.contains(|c: char| c.is_whitespace() || c == ':');
    let triple = |key: &str, from: &str| -> Result<Vec<(String, String, bool)>, String> {
        let mut found = Vec::new();
        for entry in req[key].as_array().into_iter().flatten() {
            let (source, guest) = (entry[from].as_str().unwrap_or(""), entry["guest"].as_str().unwrap_or(""));
            if !plain(source) || !plain(guest) {
                return Err(format!("{key}: '{source}' and '{guest}' must be absolute paths without spaces or colons"));
            }
            found.push((source.to_string(), guest.to_string(), entry["ro"].as_bool().unwrap_or(false)));
        }
        Ok(found)
    };
    let tmpfs: Vec<String> =
        req["tmpfs"].as_array().into_iter().flatten().filter_map(|p| p.as_str().map(String::from)).collect();
    if let Some(bad) = tmpfs.iter().find(|path| !plain(path)) {
        return Err(format!("tmpfs: '{bad}' must be an absolute path without spaces or colons"));
    }
    let devices = match req["devices"].as_array() {
        None => None,
        Some(list) => {
            let mut found = Vec::new();
            for entry in list {
                let (vm, root) = (entry["vm"].as_str().unwrap_or(""), entry["root"].as_str().unwrap_or(""));
                if !plain(vm) || !plain(root) || !vm.starts_with("/dev/") {
                    return Err(format!(
                        "devices: '{vm}' must be under /dev, and both absolute paths without spaces or colons"
                    ));
                }
                found.push((vm.to_string(), root.to_string()));
            }
            Some(found)
        }
    };
    Ok(Spec {
        devices,
        volumes: triple("volumes", "disk")?,
        binds: triple("binds", "source")?,
        tmpfs,
        mounts,
        allow,
        image: image.to_string(),
        cpus: req["cpus"].as_u64().unwrap_or(2).clamp(1, 64),
        mem_mb: req["mem_mb"].as_u64().unwrap_or(512).clamp(64, 1 << 20),
        net: net.to_string(),
        raw_disk: req["raw_disk"].as_str().map(String::from),
        elastic: req["elastic_memory"].as_bool() == Some(true),
        rosetta: req["rosetta"].as_bool() == Some(true),
        l2: match &req["l2"] {
            Value::String(one) => vec![one.clone()],
            many => many.as_array().into_iter().flatten().filter_map(|s| s.as_str().map(String::from)).collect(),
        },
        root_disk: req["root_disk"].as_str().map(String::from),
        boot_disk: req["boot_disk"].as_str().map(String::from),
        data_disk: req["data_disk"].as_str().map(String::from),
    })
}

/// Boot a VM and wait until its guest agent is ready. The root disk is a
/// clone of `root_from` if given, else of the image's rootfs.img if it has one.
fn boot(spec: &Spec, root_from: Option<&Path>) -> Result<Sandbox, String> {
    // A disk a VM just let go of can stay held a moment longer by the
    // system process that ran that VM: a quick restart then finds it busy.
    let mut tries = 0;
    loop {
        match boot_once(spec, root_from) {
            Err(e) if e.contains("storage device attachment is invalid") && tries < 12 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            done => return done,
        }
    }
}

fn boot_once(spec: &Spec, root_from: Option<&Path>) -> Result<Sandbox, String> {
    let dir = paths::image_dir(&spec.image);
    if !dir.is_dir() {
        return Err(format!("image '{}' not found in {}", spec.image, dir.display()));
    }
    // An image may bring its own kernel and initramfs; most are just a root
    // disk and boot with the stock ones, so they always get the current agent.
    // An image can also name another image whose kernel it needs ("kernel"
    // in its info.json): the engine images use the full Alpine kernel.
    let named: Option<String> = std::fs::read(dir.join("info.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|info| info["kernel"].as_str().filter(|k| paths::is_safe_name(k)).map(String::from));
    let stock = paths::image_dir(named.as_deref().unwrap_or("minimal"));
    let pick = |file: &str| Some(dir.join(file)).filter(|p| p.exists()).unwrap_or(stock.join(file));
    let (kernel, initramfs) = (pick("kernel"), pick("initramfs"));
    if !kernel.exists() || !initramfs.exists() {
        return Err(format!("no kernel/initramfs in {} (run scripts/mk-guest-assets.sh)", stock.display()));
    }
    let id = new_id();
    let mac = if spec.net == "nat" { Mac::take() } else { None };
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg("runner")
        .arg(format!("kernel={}", kernel.display()))
        .arg(format!("initramfs={}", initramfs.display()))
        .arg(format!("cpus={}", spec.cpus))
        .arg(format!("mem={}", spec.mem_mb))
        .arg(format!("net={}", spec.net))
        .args(mac.as_ref().map(|mac| format!("mac={}", mac.address())))
        .args(mac.as_ref().and_then(Mac::fallback).map(|fallback| format!("fallback={fallback}")))
        // PORTAL_DHCP=wait has every VM wait for DHCP, lease or not.
        .args(
            mac.as_ref()
                .filter(|_| std::env::var("PORTAL_DHCP").is_err())
                .and_then(Mac::lease)
                .map(|lease| format!("lease={lease}")),
        )
        // PORTAL_DHCP=off skips DHCP and uses the fallback address at once.
        .args(std::env::var("PORTAL_DHCP").ok().filter(|v| v == "off").map(|_| "dhcp=off"))
        .arg(format!("socket={}", paths::sandbox_socket(&id).display()))
        .arg(format!("control={}", paths::sandbox_control(&id).display()))
        .arg(format!("console={}", paths::console_log(&id).display()));

    if spec.net == "filtered" {
        cmd.arg(format!("allow={}", spec.allow.join(",")));
    }
    if spec.elastic {
        cmd.arg("elastic=1");
    }
    if spec.rosetta {
        crate::vm::rosetta()?;
        cmd.arg("rosetta=1");
    }
    if let Some(data) = &spec.data_disk {
        cmd.arg(format!("data={data}"));
    }
    let mode = |read_only: &bool| if *read_only { "ro" } else { "rw" };
    for (disk, guest, read_only) in &spec.volumes {
        cmd.arg(format!("volume={}:{guest}:{disk}", mode(read_only)));
    }
    for path in &spec.tmpfs {
        cmd.arg(format!("tmpfs={path}"));
    }
    if let Some(devices) = &spec.devices {
        cmd.arg("dev=clean");
        for (vm, root) in devices {
            cmd.arg(format!("device={vm}:{root}"));
        }
    }
    for (host, guest, read_only) in &spec.mounts {
        cmd.arg(format!("share={}:{guest}:{host}", mode(read_only)));
    }
    for (source, guest, read_only) in &spec.binds {
        cmd.arg(format!("bind={}:{source}:{guest}", mode(read_only)));
    }

    let image_root = dir.join("rootfs.img");
    let root_source = root_from
        .map(Path::to_path_buf)
        .or(spec.root_disk.as_ref().map(PathBuf::from))
        .or(image_root.exists().then_some(image_root));
    let mut disk = None;
    if let Some(raw) = &spec.raw_disk {
        cmd.arg(format!("disk={raw}"));
    } else if let Some(own) = &spec.boot_disk {
        cmd.arg(format!("disk={own}")).arg("root=1");
    } else if let Some(source) = root_source {
        let clone = paths::sandbox_disk(&id);
        clone_file(&source, &clone)?;
        cmd.arg(format!("disk={}", clone.display())).arg("root=1");
        disk = Some(clone);
    }

    // Private segments: for each, the runner gets both ends of a socket
    // pair, one for the VM and one to hand to a later daemon; the switch
    // has the second end as well.
    let mut segments = Vec::new();
    let mut inherited = Vec::new();
    for name in &spec.l2 {
        use std::os::fd::AsRawFd;
        let (vm_end, switch_end) = crate::switch::pair()?;
        cmd.arg(format!("l2={},{}", vm_end.as_raw_fd(), switch_end.as_raw_fd()));
        inherited.extend([vm_end.as_raw_fd(), switch_end.as_raw_fd()]);
        segments.push((name.clone(), vm_end, switch_end));
    }
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(move || {
            // Its own session: a signal meant for the daemon (Ctrl-C in its
            // terminal) is not one for the VMs.
            libc::setsid();
            for fd in &inherited {
                libc::fcntl(*fd, libc::F_SETFD, 0);
            }
            Ok(())
        })
    };

    let mut child = cmd
        // Open until this daemon has the control connection (see the runner).
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn runner: {e}"))?;
    for (name, vm_end, switch_end) in segments {
        drop(vm_end); // the runner has its own copy now
        crate::switch::plug(&name, &id, switch_end);
    }
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut line = String::new();
    let _ = stdout.read_line(&mut line);
    let ready = line.trim().strip_prefix("ready ").and_then(|ms| ms.parse().ok());
    let control = ready.and_then(|_| UnixStream::connect(paths::sandbox_control(&id)).ok());
    let (Some(boot_ms), Some(control)) = (ready, control) else {
        let _ = child.kill();
        let _ = child.wait();
        crate::switch::unplug(&id);
        // Keep the console log: it usually says why the guest died.
        let _ = std::fs::remove_file(paths::sandbox_socket(&id));
        let _ = std::fs::remove_file(paths::sandbox_control(&id));
        let _ = std::fs::remove_file(paths::sandbox_disk(&id));
        let why = line.trim().strip_prefix("err ").unwrap_or("runner exited before the guest was ready");
        return Err(format!("{why} ({})", paths::console_log(&id).display()));
    };
    drop(child.stdin.take());
    let pid = child.id() as libc::pid_t;
    Ok(Sandbox {
        id,
        spec: spec.clone(),
        child: Some(child),
        pid,
        control: BufReader::new(control),
        req: Value::Null,
        kept: false,
        disk,
        forwards: Vec::new(),
        boot_ms,
        created: now(),
        _mac: mac,
    })
}

/// Top the pool for `spec` back up, off the request path.
fn replenish(state: &Shared, spec: &Spec) {
    if spec.raw_disk.is_some() || spec.boot_disk.is_some() {
        return;
    }
    let want = pool_size();
    {
        let mut s = state.lock().unwrap();
        let have = s.pool.get(spec).map_or(0, Vec::len) + s.warming.get(spec).copied().unwrap_or(0);
        if have >= want {
            return;
        }
        *s.warming.entry(spec.clone()).or_default() += 1;
    }
    let (state, spec) = (state.clone(), spec.clone());
    std::thread::spawn(move || {
        let warmed = boot(&spec, None).and_then(|mut sandbox| match sandbox.command("pause") {
            Ok(()) => Ok(sandbox),
            Err(e) => {
                sandbox.stop();
                Err(e)
            }
        });
        let evicted = {
            let mut s = state.lock().unwrap();
            *s.warming.entry(spec.clone()).or_default() -= 1;
            match warmed {
                Ok(sandbox) => s.pool.entry(spec).or_default().push(sandbox),
                Err(e) => eprintln!("[portald] warm pool: {e}"),
            }
            evict(&mut s)
        };
        evicted.into_iter().for_each(Sandbox::stop);
    });
}

/// Resume a paused VM and correct its clock, which stood still meanwhile.
fn wake(sandbox: &mut Sandbox) -> Result<(), String> {
    sandbox.command("resume")?;
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?;
    client::control(&sandbox.id, &format!("settime {} {}", t.as_secs(), t.subsec_nanos()))
}

fn create(state: &Shared, req: &Value) -> Result<Value, String> {
    let t0 = Instant::now();
    let spec = parse_spec(req)?;
    let pooled = {
        let mut s = state.lock().unwrap();
        s.recent.retain(|r| r != &spec);
        s.recent.insert(0, spec.clone());
        s.recent.truncate(16);
        s.pool.get_mut(&spec).and_then(Vec::pop)
    };
    let (mut sandbox, from_pool) = match pooled {
        Some(mut sandbox) => match wake(&mut sandbox) {
            Ok(()) => {
                sandbox.created = now();
                (sandbox, true)
            }
            Err(e) => {
                eprintln!("[portald] pooled sandbox unusable: {e}");
                sandbox.stop();
                (boot(&spec, None)?, false)
            }
        },
        None => (boot(&spec, None)?, false),
    };
    // keep: true has the sandbox outlive this daemon.
    sandbox.req = req.clone();
    if req["keep"].as_bool() == Some(true)
        && let Err(e) = sandbox.keep()
    {
        sandbox.stop();
        return Err(e);
    }
    let reply = json!({
        "id": sandbox.id,
        "pooled": from_pool,
        "create_ms": (t0.elapsed().as_secs_f64() * 1e5).round() / 100.0,
    });
    state.lock().unwrap().active.insert(sandbox.id.clone(), sandbox);
    // One-of-a-kind sandboxes (pool: false) are not worth keeping a spare of.
    if req["pool"].as_bool() != Some(false) {
        replenish(state, &spec);
    }
    Ok(reply)
}

/// Run `f` on one sandbox without holding the daemon lock: the sandbox is
/// taken out of the table for the duration, so a guest that stalls (these
/// operations wait on the guest) delays only requests for itself.
fn with_sandbox<T>(state: &Shared, id: &str, f: impl FnOnce(&mut Sandbox) -> Result<T, String>) -> Result<T, String> {
    let mut sandbox = state.lock().unwrap().active.remove(id).ok_or(format!("no such sandbox: {id}"))?;
    let result = f(&mut sandbox);
    state.lock().unwrap().active.insert(id.to_string(), sandbox);
    result
}

/// New sandbox whose disk starts as a copy of a running sandbox's disk.
/// Processes and memory are not carried over; the fork boots fresh.
fn fork(state: &Shared, req: &Value) -> Result<Value, String> {
    let t0 = Instant::now();
    let id = req["id"].as_str().ok_or("missing id")?;
    let staging = paths::run_dir().join(format!("fork-{}.disk", new_id()));
    let spec = with_sandbox(state, id, |source| {
        source.clone_disk(&staging)?;
        Ok(source.spec.clone())
    })?;
    let booted = boot(&spec, Some(&staging));
    let _ = std::fs::remove_file(&staging);
    let sandbox = booted?;
    let reply = json!({
        "id": sandbox.id,
        "create_ms": (t0.elapsed().as_secs_f64() * 1e5).round() / 100.0,
    });
    state.lock().unwrap().active.insert(sandbox.id.clone(), sandbox);
    Ok(reply)
}

/// Save a running sandbox's disk as a new image.
fn snapshot(state: &Shared, req: &Value) -> Result<Value, String> {
    let id = req["id"].as_str().ok_or("missing id")?;
    let name = req["name"].as_str().ok_or("missing name")?;
    if !paths::is_safe_name(name) {
        return Err(format!("invalid image name: {name}"));
    }
    let dest = paths::image_dir(name);
    if dest.exists() {
        return Err(format!("image '{name}' already exists"));
    }
    with_sandbox(state, id, |source| {
        if source.disk.is_none() {
            return Err("sandbox has no disk (its image runs from memory)".into());
        }
        let from = paths::image_dir(&source.spec.image);
        std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
        // Carry over a custom kernel or initramfs if the source image has one.
        let mut result = Ok(());
        for file in ["kernel", "initramfs", "info.json"] {
            if from.join(file).exists() && source.spec.image != "minimal" {
                result = result.and_then(|()| clone_file(&from.join(file), &dest.join(file)));
            }
        }
        let result = result.and_then(|()| source.clone_disk(&dest.join("rootfs.img")));
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&dest);
        }
        result.map(|()| json!({ "image": name }))
    })
}

fn check_forward(host: &str, guest: &str) -> Result<(), String> {
    let port = |kind: &str| host.strip_prefix(kind).is_some_and(|p| p.parse::<u16>().is_ok());
    let udp = port("udp:127.0.0.1:");
    if !(udp || port("tcp:127.0.0.1:") || host.starts_with('/')) || host.contains(char::is_whitespace) {
        return Err(
            "host address must be an absolute socket path, tcp:127.0.0.1:PORT or udp:127.0.0.1:PORT, without spaces"
                .into(),
        );
    }
    // `@<cell>/` first: a container that shares the VM (see `client::connect`).
    let guest = match guest.strip_prefix('@').and_then(|rest| rest.split_once('/')) {
        Some((cell, rest)) if cell.bytes().all(|b| b.is_ascii_alphanumeric()) => rest,
        _ => guest,
    };
    if udp != guest.starts_with("udp:") {
        return Err("a UDP port can only be joined to a UDP port".into());
    }
    if !(udp || guest.starts_with("unix:/") || guest.starts_with("tcp:")) || guest.contains(char::is_whitespace) {
        return Err("guest address must be unix:/path or tcp:host:port, without spaces".into());
    }
    Ok(())
}

/// Expose a socket inside the guest on the host: as a Unix socket, or as a
/// TCP port on localhost only.
fn forward(state: &Shared, req: &Value) -> Result<Value, String> {
    let id = req["id"].as_str().ok_or("missing id")?;
    let (host, guest) = (req["host"].as_str().ok_or("missing host")?, req["guest"].as_str().ok_or("missing guest")?);
    check_forward(host, guest)?;
    let mut s = state.lock().unwrap();
    let sandbox = s.active.get_mut(id).ok_or(format!("no such sandbox: {id}"))?;
    sandbox.command(&format!("forward {host} {guest}"))?;
    sandbox.forwards.push(host.to_string());
    sandbox.record();
    Ok(json!({}))
}

/// TCP ports that containers in a sandbox's Docker-compatible engine publish.
fn published_ports(id: &str, engine_socket: &str) -> Result<Vec<u16>, String> {
    let mut stream = client::tunnel(id, &format!("unix:{engine_socket}"))?;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
    stream.write_all(b"GET /v1.41/containers/json HTTP/1.0\r\nHost: portal\r\n\r\n").map_err(|e| e.to_string())?;
    // The guest answers this; bound how much and how long we listen.
    let mut reply = Vec::new();
    (&stream).take(4 << 20).read_to_end(&mut reply).map_err(|e| e.to_string())?;
    let body = reply.windows(4).position(|w| w == b"\r\n\r\n").map(|i| &reply[i + 4..]).ok_or("bad reply")?;
    let containers: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let mut ports: Vec<u16> = containers
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|c| c["Ports"].as_array().into_iter().flatten())
        .filter(|p| p["Type"] == "tcp")
        .filter_map(|p| p["PublicPort"].as_u64().filter(|&n| n > 0).map(|n| n as u16))
        .collect();
    ports.sort();
    ports.dedup();
    Ok(ports)
}

/// A connection that produces bytes whenever a container starts or dies.
fn container_events(id: &str, engine_socket: &str) -> Result<std::os::unix::net::UnixStream, String> {
    let mut stream = client::tunnel(id, &format!("unix:{engine_socket}"))?;
    // filters={"type":["container"],"event":["start","die"]}
    let filters = "%7B%22type%22%3A%5B%22container%22%5D%2C%22event%22%3A%5B%22start%22%2C%22die%22%5D%7D";
    write!(stream, "GET /v1.41/events?filters={filters} HTTP/1.0\r\nHost: portal\r\n\r\n")
        .map_err(|e| e.to_string())?;
    // Read the response head; what follows is one line per event.
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if (&stream).read(&mut byte).map_err(|e| e.to_string())? == 0 || head.len() > 8192 {
            return Err("engine closed the event stream".into());
        }
        head.push(byte[0]);
    }
    if !head.starts_with(b"HTTP/1.0 200") && !head.starts_with(b"HTTP/1.1 200") {
        return Err("engine refused the event stream".into());
    }
    let _ = stream.set_read_timeout(None);
    Ok(stream)
}

/// Keep localhost in step with a container engine: every published container
/// port becomes 127.0.0.1:PORT on the host, and goes away with its container.
fn watch_ports(state: &Shared, req: &Value) -> Result<Value, String> {
    let id = req["id"].as_str().ok_or("missing id")?.to_string();
    let engine = req["engine_socket"].as_str().ok_or("missing engine_socket")?.to_string();
    if !state.lock().unwrap().active.contains_key(&id) {
        return Err(format!("no such sandbox: {id}"));
    }
    let state = state.clone();
    std::thread::spawn(move || {
        let (mut live, mut refused): (Vec<u16>, Vec<u16>) = (Vec::new(), Vec::new());
        loop {
            if !state.lock().unwrap().active.contains_key(&id) {
                return;
            }
            // Subscribe before listing, so a container that starts in between
            // is not missed; then sleep until the engine reports a change.
            // An idle engine is not polled, so it costs no CPU.
            let events = container_events(&id, &engine);
            let Ok(wanted) = published_ports(&id, &engine) else {
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            };
            let mut s = state.lock().unwrap();
            let Some(sandbox) = s.active.get_mut(&id) else { return };
            let fresh: Vec<u16> =
                wanted.iter().copied().filter(|p| !live.contains(p) && !refused.contains(p)).collect();
            for port in fresh {
                let host = format!("tcp:127.0.0.1:{port}");
                match sandbox.command(&format!("forward {host} tcp:127.0.0.1:{port}")) {
                    Ok(()) => {
                        sandbox.forwards.push(host);
                        live.push(port);
                    }
                    Err(e) => {
                        eprintln!("[portald] cannot publish port {port} on localhost: {e}");
                        refused.push(port);
                    }
                }
            }
            for &port in live.iter().filter(|p| !wanted.contains(p)) {
                let host = format!("tcp:127.0.0.1:{port}");
                let _ = sandbox.command(&format!("unforward {host}"));
                sandbox.forwards.retain(|f| f != &host);
            }
            live.retain(|p| wanted.contains(p));
            refused.retain(|p| wanted.contains(p));
            drop(s);
            let waited = std::time::Instant::now();
            let changed = events.is_ok_and(|stream| (&stream).read(&mut [0u8; 512]).is_ok_and(|n| n > 0));
            if !changed && waited.elapsed() < std::time::Duration::from_millis(500) {
                // No event stream (engine restarting, sandbox going away).
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    });
    Ok(json!({}))
}

fn images() -> Value {
    let mut names: Vec<Value> = std::fs::read_dir(paths::home().join("images"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("kernel").exists() || e.path().join("rootfs.img").exists())
        .map(|e| {
            let size = std::fs::metadata(e.path().join("rootfs.img")).ok().map(|m| m.len());
            // Optional info.json: what the image is and which hosts its
            // package manager needs, so an agent can write a tight allowlist.
            let info: Value = std::fs::read(e.path().join("info.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or(json!({}));
            json!({
                "name": e.file_name().to_string_lossy(),
                "disk_bytes": size,
                "description": info["description"],
                "package_hosts": info["package_hosts"],
            })
        })
        .collect();
    names.sort_by_key(|v| v["name"].as_str().map(String::from));
    json!({ "images": names })
}

/// Delete an image. Running sandboxes keep their own disk clones and are
/// unaffected; warm VMs of that image are discarded.
fn remove_image(state: &Shared, req: &Value) -> Result<Value, String> {
    let name = req["name"].as_str().ok_or("missing name")?;
    if !paths::is_safe_name(name) {
        return Err(format!("invalid image name: {name}"));
    }
    if name == "minimal" {
        return Err("the built-in image 'minimal' cannot be removed".into());
    }
    let dir = paths::image_dir(name);
    if !dir.is_dir() {
        return Err(format!("no such image: {name}"));
    }
    let stale: Vec<Sandbox> = {
        let mut s = state.lock().unwrap();
        let specs: Vec<Spec> = s.pool.keys().filter(|k| k.image == name).cloned().collect();
        specs.iter().filter_map(|k| s.pool.remove(k)).flatten().collect()
    };
    stale.into_iter().for_each(Sandbox::stop);
    std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(json!({}))
}

fn destroy(state: &Shared, req: &Value) -> Result<Value, String> {
    let id = req["id"].as_str().ok_or("missing id")?;
    let sandbox = state.lock().unwrap().active.remove(id).ok_or(format!("no such sandbox: {id}"))?;
    sandbox.stop();
    Ok(json!({ "destroyed": id }))
}

fn list(state: &Shared) -> Value {
    let mut s = state.lock().unwrap();
    let mut rows: Vec<Value> = s
        .active
        .values_mut()
        .map(|sb| {
            let running = sb.running();
            json!({
                "id": sb.id,
                "image": sb.spec.image,
                "cpus": sb.spec.cpus,
                "mem_mb": sb.spec.mem_mb,
                "net": sb.spec.net,
                "allow": sb.spec.allow,
                "boot_ms": sb.boot_ms,
                "created": sb.created,
                "kept": sb.kept,
                "state": if running { "running" } else { "exited" },
            })
        })
        .collect();
    rows.sort_by_key(|r| r["created"].as_u64());
    let warm: usize = s.pool.values().map(Vec::len).sum();
    json!({ "sandboxes": rows, "warm": warm })
}

pub(crate) fn handle(state: &Shared, req: &Value) -> Result<Value, String> {
    match req["op"].as_str() {
        Some("create") => create(state, req),
        Some("fork") => fork(state, req),
        Some("snapshot") => snapshot(state, req),
        Some("destroy") => destroy(state, req),
        Some("list") => Ok(list(state)),
        Some("forward") => forward(state, req),
        Some("unforward") => {
            let (id, host) = (req["id"].as_str().ok_or("missing id")?, req["host"].as_str().ok_or("missing host")?);
            let mut s = state.lock().unwrap();
            let sandbox = s.active.get_mut(id).ok_or(format!("no such sandbox: {id}"))?;
            sandbox.command(&format!("unforward {host}"))?;
            sandbox.forwards.retain(|f| f != host);
            sandbox.record();
            Ok(json!({}))
        }
        // Stop a sandbox's VM where it stands, and let it go on. Nothing
        // in it runs meanwhile, and its clock is set right afterwards.
        Some(op @ ("pause" | "resume")) => {
            let id = req["id"].as_str().ok_or("missing id")?;
            with_sandbox(state, id, |sandbox| if op == "pause" { sandbox.command("pause") } else { wake(sandbox) })
                .map(|()| json!({}))
        }
        // A VM nobody uses sleeps; it wakes for the next session or
        // connection to a published port by itself (see the runner).
        Some(op @ ("sleep" | "wake")) => {
            let id = req["id"].as_str().ok_or("missing id")?;
            with_sandbox(state, id, |sandbox| sandbox.command(op)).map(|()| json!({}))
        }
        Some("idle") => {
            let id = req["id"].as_str().ok_or("missing id")?;
            let secs = with_sandbox(state, id, |sandbox| sandbox.query("idle"))?;
            Ok(json!({ "seconds": secs.parse::<u64>().unwrap_or(0) }))
        }
        Some("watch_ports") => watch_ports(state, req),
        Some("images") => Ok(images()),
        Some("remove_image") => remove_image(state, req),
        Some("docker_serve") => crate::dockerapi::serve(state),
        Some("docker_stop") => Ok(crate::dockerapi::stop()),
        Some("ping") => Ok(json!({ "pid": std::process::id() })),
        Some("shutdown") => {
            crate::dockerapi::stop();
            let mut s = state.lock().unwrap();
            let pooled: Vec<Sandbox> = s.pool.drain().flat_map(|(_, v)| v).collect();
            let active: Vec<Sandbox> = s.active.drain().map(|(_, v)| v).collect();
            pooled.into_iter().chain(active).for_each(Sandbox::stop);
            let _ = std::fs::remove_file(paths::daemon_socket());
            std::process::exit(0);
        }
        _ => Err("unknown op".into()),
    }
}

fn client(state: Shared, stream: UnixStream) {
    let Ok(mut writer) = stream.try_clone() else { return };
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle(&state, &req),
            Err(e) => Err(format!("bad request: {e}")),
        };
        let mut reply = match reply {
            Ok(mut v) => {
                v["ok"] = json!(true);
                v
            }
            Err(e) => json!({ "ok": false, "error": e }),
        }
        .to_string();
        reply.push('\n');
        if writer.write_all(reply.as_bytes()).is_err() {
            break;
        }
    }
}

pub fn run() -> ! {
    let socket = paths::daemon_socket();
    std::fs::create_dir_all(paths::run_dir()).expect("create PORTAL_HOME");
    if UnixStream::connect(&socket).is_ok() {
        eprintln!("portald is already running at {}", socket.display());
        std::process::exit(1);
    }
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap_or_else(|e| {
        eprintln!("{}: {e}", socket.display());
        std::process::exit(1);
    });
    // Sandboxes an earlier daemon kept are taken over; everything else it
    // left is cleared away.
    let state: Shared = Arc::default();
    let left: Vec<PathBuf> =
        std::fs::read_dir(paths::run_dir()).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
    for path in left.iter().filter(|path| path.extension().is_some_and(|e| e == "json")) {
        let record: Value = std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        match Sandbox::adopt(&record) {
            Ok(sandbox) => {
                eprintln!("[portald] sandbox {} is still running; taken over", sandbox.id);
                state.lock().unwrap().active.insert(sandbox.id.clone(), sandbox);
            }
            Err(e) => eprintln!("[portald] {} is no longer running: {e}", path.display()),
        }
    }
    let adopted: Vec<String> = state.lock().unwrap().active.keys().map(|id| format!("{id}.")).collect();
    for path in left {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !adopted.iter().any(|id| name.starts_with(id.as_str())) {
            let _ = std::fs::remove_file(path);
        }
    }
    // They were the Docker API's, so it serves again without being asked.
    if !adopted.is_empty()
        && let Err(e) = crate::dockerapi::serve(&state)
    {
        eprintln!("[portald] docker api: {e}");
    }
    // No spare VM is booted in advance: Docker containers never use one.
    // With PORTAL_POOL set, the first `create` of a kind starts one for the next.
    for stream in listener.incoming().flatten() {
        let state = state.clone();
        std::thread::spawn(move || client(state, stream));
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEASES: &str = "{\n\tip_address=192.168.64.4\n\thw_address=1,2:50:4f:5a:0:0\n\tidentifier=1,2:50:4f:5a:0:0\n\tlease=0x3e8\n}\n{\n\tname=colima\n\tip_address=192.168.64.5\n\thw_address=1,2:50:4f:5a:0:10\n\tlease=0xfff\n}\n{\n\tip_address=192.168.64.9\n\thw_address=1,2:50:4f:5a:0:0\n\tlease=0x7d0\n}\n";
    const GATEWAY: std::net::Ipv4Addr = std::net::Ipv4Addr::new(192, 168, 64, 1);

    fn find(mac: &str, now: u64) -> Option<String> {
        leased(LEASES, mac, GATEWAY, now).map(|a| a.to_string())
    }

    #[test]
    fn a_lease_is_found_by_mac() {
        // The latest of several; bytes are written without leading zeros.
        assert_eq!(find("02:50:4f:5a:00:00", 100).as_deref(), Some("192.168.64.9"));
        assert_eq!(find("02:50:4f:5a:00:10", 100).as_deref(), Some("192.168.64.5"));
        // :01 is not :10, and an unknown MAC has none.
        assert_eq!(find("02:50:4f:5a:00:01", 100), None);
        assert_eq!(leased("", "02:50:4f:5a:00:00", GATEWAY, 0), None);
        assert_eq!(leased("{ lease=zz }", "02:50:4f:5a:00:00", GATEWAY, 0), None);
    }

    #[test]
    fn a_lease_that_ends_soon_or_is_for_another_network_is_not_used() {
        assert_eq!(find("02:50:4f:5a:00:00", 2000 - 121).as_deref(), Some("192.168.64.9"));
        assert_eq!(find("02:50:4f:5a:00:00", 2000 - 120), None);
        assert_eq!(find("02:50:4f:5a:00:00", 5000), None);
        let moved = std::net::Ipv4Addr::new(192, 168, 65, 1);
        assert_eq!(leased(LEASES, "02:50:4f:5a:00:00", moved, 100), None);
    }
}
