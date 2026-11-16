//! portald: owns sandbox lifecycle. One runner process per sandbox.
//!
//! Control protocol: JSON lines over `portald.sock`. Requests carry `op`
//! (`create`, `fork`, `snapshot`, `forward`, `list`, `images`, `remove_image`,
//! `destroy`, `ping`, `shutdown`); replies carry `ok` and either the result fields or `error`.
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
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::{client, paths};

#[derive(Clone, PartialEq, Eq, Hash)]
struct Spec {
    image: String,
    cpus: u64,
    mem_mb: u64,
    /// "none" or "nat".
    net: String,
    /// Attach this file as a raw, writable, non-root disk (image building).
    raw_disk: Option<String>,
    /// Host folders shared into the guest: (host path, guest path, read-only).
    mounts: Vec<(String, String, bool)>,
}

struct Sandbox {
    id: String,
    spec: Spec,
    child: Child,
    /// Runner command channel. EOF on its stdin stops the runner.
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// This sandbox's own root disk clone, deleted with it.
    disk: Option<PathBuf>,
    /// Host addresses forwarded into the guest; socket files are removed with it.
    forwards: Vec<String>,
    boot_ms: u64,
    created: u64,
}

impl Sandbox {
    /// Send "pause" or "resume" to the runner and wait for its verdict.
    fn command(&mut self, cmd: &str) -> Result<(), String> {
        writeln!(self.stdin, "{cmd}").map_err(|e| e.to_string())?;
        let mut line = String::new();
        self.stdout.read_line(&mut line).map_err(|e| e.to_string())?;
        match line.trim() {
            "ok" => Ok(()),
            other => Err(format!("{cmd}: {}", other.strip_prefix("err ").unwrap_or("runner died"))),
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

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        cleanup_files(&self.id);
        for path in self.forwards.iter().filter(|f| f.starts_with('/')) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Default)]
struct State {
    active: HashMap<String, Sandbox>,
    pool: HashMap<Spec, Vec<Sandbox>>,
    /// Pool boots in flight, so concurrent creates do not over-fill.
    warming: HashMap<Spec, usize>,
    /// Specs by last use, most recent first; decides what the pool evicts.
    recent: Vec<Spec>,
}

type Shared = Arc<Mutex<State>>;

fn pool_size() -> usize {
    std::env::var("PORTAL_POOL").ok().and_then(|s| s.parse().ok()).unwrap_or(1)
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
        let Some(coldest) = s.pool.iter().filter(|(_, v)| !v.is_empty()).map(|(k, _)| k).max_by_key(|k| rank(k)).cloned()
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
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .expect("/dev/urandom");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Copy-on-write clone where the filesystem supports it (APFS), else a copy.
fn clone_file(src: &Path, dst: &Path) -> Result<(), String> {
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    if unsafe { libc::clonefile(c(src).as_ptr(), c(dst).as_ptr(), 0) } == 0 {
        return Ok(());
    }
    std::fs::copy(src, dst).map(drop).map_err(|e| format!("copy {}: {e}", src.display()))
}

fn cleanup_files(id: &str) {
    let _ = std::fs::remove_file(paths::sandbox_socket(id));
    let _ = std::fs::remove_file(paths::console_log(id));
    let _ = std::fs::remove_file(paths::sandbox_disk(id));
}

fn parse_spec(req: &Value) -> Result<Spec, String> {
    let image = req["image"].as_str().unwrap_or("minimal");
    if !paths::is_safe_name(image) {
        return Err(format!("invalid image name: {image}"));
    }
    let net = req["net"].as_str().unwrap_or("none");
    if !matches!(net, "none" | "nat") {
        return Err(format!("unknown network mode '{net}' (none, nat)"));
    }
    let mut mounts = Vec::new();
    for m in req["mounts"].as_array().into_iter().flatten() {
        let (host, guest) = (m["host"].as_str().unwrap_or(""), m["guest"].as_str().unwrap_or(""));
        let host = std::fs::canonicalize(host).map_err(|e| format!("mount {host}: {e}"))?;
        if !host.is_dir() {
            return Err(format!("mount {}: not a directory", host.display()));
        }
        if !guest.starts_with('/') || guest.contains(|c: char| c.is_whitespace() || c == ':') {
            return Err(format!("mount target '{guest}' must be an absolute path without spaces or colons"));
        }
        mounts.push((host.to_string_lossy().into_owned(), guest.to_string(), m["ro"].as_bool().unwrap_or(false)));
    }
    Ok(Spec {
        mounts,
        image: image.to_string(),
        cpus: req["cpus"].as_u64().unwrap_or(2).clamp(1, 64),
        mem_mb: req["mem_mb"].as_u64().unwrap_or(512).clamp(64, 1 << 20),
        net: net.to_string(),
        raw_disk: req["raw_disk"].as_str().map(String::from),
    })
}

/// Boot a VM and wait until its guest agent is ready. The root disk is a
/// clone of `root_from` if given, else of the image's rootfs.img if it has one.
fn boot(spec: &Spec, root_from: Option<&Path>) -> Result<Sandbox, String> {
    let dir = paths::image_dir(&spec.image);
    if !dir.is_dir() {
        return Err(format!("image '{}' not found in {}", spec.image, dir.display()));
    }
    // An image may bring its own kernel and initramfs; most are just a root
    // disk and boot with the stock ones, so they always get the current agent.
    let stock = paths::image_dir("minimal");
    let pick = |file: &str| Some(dir.join(file)).filter(|p| p.exists()).unwrap_or(stock.join(file));
    let (kernel, initramfs) = (pick("kernel"), pick("initramfs"));
    if !kernel.exists() || !initramfs.exists() {
        return Err(format!("no kernel/initramfs in {} (run scripts/mk-guest-assets.sh)", stock.display()));
    }
    let id = new_id();
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg("runner")
        .arg(format!("kernel={}", kernel.display()))
        .arg(format!("initramfs={}", initramfs.display()))
        .arg(format!("cpus={}", spec.cpus))
        .arg(format!("mem={}", spec.mem_mb))
        .arg(format!("net={}", spec.net))
        .arg(format!("socket={}", paths::sandbox_socket(&id).display()))
        .arg(format!("console={}", paths::console_log(&id).display()));

    for (host, guest, read_only) in &spec.mounts {
        cmd.arg(format!("share={}:{guest}:{host}", if *read_only { "ro" } else { "rw" }));
    }

    let image_root = dir.join("rootfs.img");
    let root_source = root_from.map(Path::to_path_buf).or(image_root.exists().then_some(image_root));
    let mut disk = None;
    if let Some(raw) = &spec.raw_disk {
        cmd.arg(format!("disk={raw}"));
    } else if let Some(source) = root_source {
        let clone = paths::sandbox_disk(&id);
        clone_file(&source, &clone)?;
        cmd.arg(format!("disk={}", clone.display())).arg("root=1");
        disk = Some(clone);
    }

    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn runner: {e}"))?;
    let stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut line = String::new();
    let _ = stdout.read_line(&mut line);
    let Some(boot_ms) = line.trim().strip_prefix("ready ").and_then(|ms| ms.parse().ok()) else {
        let _ = child.kill();
        let _ = child.wait();
        // Keep the console log: it usually says why the guest died.
        let _ = std::fs::remove_file(paths::sandbox_socket(&id));
        let _ = std::fs::remove_file(paths::sandbox_disk(&id));
        let why = line.trim().strip_prefix("err ").unwrap_or("runner exited before the guest was ready");
        return Err(format!("{why} ({})", paths::console_log(&id).display()));
    };
    Ok(Sandbox { id, spec: spec.clone(), child, stdin, stdout, disk, forwards: Vec::new(), boot_ms, created: now() })
}

/// Top the pool for `spec` back up, off the request path.
fn replenish(state: &Shared, spec: &Spec) {
    if spec.raw_disk.is_some() {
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

/// Resume a pooled VM and correct its clock, which stood still while paused.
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
    let (sandbox, from_pool) = match pooled {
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

/// New sandbox whose disk starts as a copy of a running sandbox's disk.
/// Processes and memory are not carried over; the fork boots fresh.
fn fork(state: &Shared, req: &Value) -> Result<Value, String> {
    let t0 = Instant::now();
    let id = req["id"].as_str().ok_or("missing id")?;
    let staging = paths::run_dir().join(format!("fork-{}.disk", new_id()));
    let spec = {
        let mut s = state.lock().unwrap();
        let source = s.active.get_mut(id).ok_or(format!("no such sandbox: {id}"))?;
        source.clone_disk(&staging)?;
        source.spec.clone()
    };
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
    let mut s = state.lock().unwrap();
    let source = s.active.get_mut(id).ok_or(format!("no such sandbox: {id}"))?;
    if source.disk.is_none() {
        return Err("sandbox has no disk (its image runs from memory)".into());
    }
    let from = paths::image_dir(&source.spec.image);
    std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    // Carry over a custom kernel or initramfs if the source image has one.
    let mut result = Ok(());
    for file in ["kernel", "initramfs"] {
        if from.join(file).exists() && source.spec.image != "minimal" {
            result = result.and_then(|()| clone_file(&from.join(file), &dest.join(file)));
        }
    }
    let result = result.and_then(|()| source.clone_disk(&dest.join("rootfs.img")));
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&dest);
    }
    result.map(|()| json!({ "image": name }))
}

fn check_forward(host: &str, guest: &str) -> Result<(), String> {
    let loopback_tcp = host.strip_prefix("tcp:127.0.0.1:").is_some_and(|p| p.parse::<u16>().is_ok());
    if !(loopback_tcp || host.starts_with('/')) || host.contains(char::is_whitespace) {
        return Err("host address must be an absolute socket path or tcp:127.0.0.1:PORT, without spaces".into());
    }
    if !(guest.starts_with("unix:/") || guest.starts_with("tcp:")) || guest.contains(char::is_whitespace) {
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
    Ok(json!({}))
}

/// TCP ports that containers in a sandbox's Docker-compatible engine publish.
fn published_ports(id: &str, engine_socket: &str) -> Result<Vec<u16>, String> {
    let mut stream = client::tunnel(id, &format!("unix:{engine_socket}"))?;
    stream
        .write_all(b"GET /v1.41/containers/json HTTP/1.0\r\nHost: portal\r\n\r\n")
        .map_err(|e| e.to_string())?;
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).map_err(|e| e.to_string())?;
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
            std::thread::sleep(std::time::Duration::from_millis(500));
            if !state.lock().unwrap().active.contains_key(&id) {
                return;
            }
            let Ok(wanted) = published_ports(&id, &engine) else { continue };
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
            json!({ "name": e.file_name().to_string_lossy(), "disk_bytes": size })
        })
        .collect();
    names.sort_by_key(|v| v["name"].as_str().map(String::from));
    json!({ "images": names })
}

/// Delete an image. Running sandboxes keep their own disk clones and are
/// unaffected; warm VMs of that image are discarded.
fn remove_image(state: &Shared, req: &Value) -> Result<Value, String> {
    let name = req["name"].as_str().ok_or("missing name")?;
    if !paths::is_safe_name(name) || name == "minimal" {
        return Err(format!("cannot remove image '{name}'"));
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
    Ok(json!({}))
}

fn list(state: &Shared) -> Value {
    let mut s = state.lock().unwrap();
    let mut rows: Vec<Value> = s
        .active
        .values_mut()
        .map(|sb| {
            let running = matches!(sb.child.try_wait(), Ok(None));
            json!({
                "id": sb.id,
                "image": sb.spec.image,
                "cpus": sb.spec.cpus,
                "mem_mb": sb.spec.mem_mb,
                "net": sb.spec.net,
                "boot_ms": sb.boot_ms,
                "created": sb.created,
                "state": if running { "running" } else { "exited" },
            })
        })
        .collect();
    rows.sort_by_key(|r| r["created"].as_u64());
    let warm: usize = s.pool.values().map(Vec::len).sum();
    json!({ "sandboxes": rows, "warm": warm })
}

fn handle(state: &Shared, req: &Value) -> Result<Value, String> {
    match req["op"].as_str() {
        Some("create") => create(state, req),
        Some("fork") => fork(state, req),
        Some("snapshot") => snapshot(state, req),
        Some("destroy") => destroy(state, req),
        Some("list") => Ok(list(state)),
        Some("forward") => forward(state, req),
        Some("watch_ports") => watch_ports(state, req),
        Some("images") => Ok(images()),
        Some("remove_image") => remove_image(state, req),
        Some("ping") => Ok(json!({ "pid": std::process::id() })),
        Some("shutdown") => {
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
    // Nothing from a previous daemon survives it; clear its leftovers.
    for entry in std::fs::read_dir(paths::run_dir()).into_iter().flatten().flatten() {
        let _ = std::fs::remove_file(entry.path());
    }
    let state: Shared = Arc::default();
    // Warm the default spec right away if its image is installed.
    if let Ok(spec) = parse_spec(&json!({})) {
        if paths::image_dir(&spec.image).join("kernel").exists() {
            // (the default image is the stock one)
            replenish(&state, &spec);
        }
    }
    for stream in listener.incoming().flatten() {
        let state = state.clone();
        std::thread::spawn(move || client(state, stream));
    }
    std::process::exit(0);
}
