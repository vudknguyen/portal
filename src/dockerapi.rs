//! The Docker API, answered by Portal itself, with every container in its
//! own VM.
//!
//!   docker / compose ──> $PORTAL_HOME/docker.sock ──> this module
//!        containers: one VM each, booted from the image's filesystem
//!        images, builds, registries: passed through to one "image engine"
//!                                    VM running dockerd, started on demand
//!
//! A container's VM is destroyed when its process exits, so its memory goes
//! back to macOS at once. What must outlive the VM is on disk, under
//! `$PORTAL_HOME/containers/<id>/`: `config.json` (what the container is and
//! what state it is in), `log` (its output) and `rootfs.img` (its own root
//! disk). A stopped container therefore starts again with its files, and
//! containers, networks and logs survive a restart of the daemon; one that
//! was running when the daemon went away comes back as exited.
//!
//! The image engine is stopped after it has been idle for a while
//! (`PORTAL_ENGINE_IDLE` seconds, default 30); its images live on a
//! persistent disk, `$PORTAL_HOME/engine/data.img`.
//!
//! An image becomes bootable by exporting its filesystem into an ext4 disk
//! image, once per image, cached under `$PORTAL_HOME/oci/<image id>/`. Each
//! container gets a copy-on-write clone of that disk on its first start.
//!
//! A container's Docker networks ride one trunk into its VM, a VLAN per
//! network (see `switch`), so it joins or leaves one while it runs.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portal_proto as proto;
use serde_json::{Value, json};

use crate::origin::{self, Origin};
use crate::rules;
use crate::{client, daemon, paths};

const API_VERSION: &str = "1.47";
const ENGINE_SOCKET: &str = "/run/docker.sock";

type Fail = (u16, String);
type Reply = Result<(u16, Value), Fail>;

/// One piece of output: stream kind, arrival time (ns since 1970), bytes.
type Chunk = (u8, u64, Vec<u8>);

/// A container's output, kept for `logs` and streamed to `attach`.
#[derive(Default)]
struct Log {
    /// (stream kind, when it arrived in nanoseconds since 1970, bytes) in
    /// arrival order, and whether the process ended. A time of 0 is not
    /// known (output kept by a Portal that did not record times).
    chunks: Mutex<(Vec<Chunk>, bool, usize)>,
    changed: Condvar,
    /// The same output on disk, as frames of kind, length (u32 LE) and
    /// bytes; a kind with its top bit set (`TIMED`) has the time (u64 LE)
    /// between length and bytes.
    file: Mutex<Option<(PathBuf, File)>>,
}

/// On disk, a log frame's kind has this bit when the frame carries its time.
const TIMED: u8 = 0x80;

/// Which part of a log to show, beyond where it starts: Docker's
/// `timestamps`, `since` and `until` (nanoseconds since 1970).
#[derive(Clone, Copy, Default)]
struct Window {
    timestamps: bool,
    since: u64,
    until: Option<u64>,
}

/// Docker's time arguments: seconds since 1970, with an optional fraction
/// ("1733650000.5"), as nanoseconds.
fn unix_nanos(text: &str) -> Option<u64> {
    let (secs, fraction) = text.split_once('.').unwrap_or((text, ""));
    let secs: u64 = secs.parse().ok()?;
    let digits: String = fraction.chars().take(9).collect();
    let nanos: u64 = if digits.is_empty() { 0 } else { format!("{digits:0<9}").parse().ok()? };
    Some(secs * 1_000_000_000 + nanos)
}

fn now_nanos() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

/// How much of a container's output is kept, in memory and on disk.
const LOG_KEPT: usize = 16 << 20;

impl Log {
    /// The log stored at `path`, with what an earlier run left there.
    fn open(path: PathBuf) -> Arc<Log> {
        let log = Log::default();
        let old = std::fs::read(&path).unwrap_or_default();
        let mut rest = &old[..];
        while let Some((head, tail)) = rest.split_first_chunk::<5>() {
            let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
            let (time, tail) = match head[0] & TIMED {
                0 => (0, tail),
                _ => match tail.split_first_chunk::<8>() {
                    Some((time, tail)) => (u64::from_le_bytes(*time), tail),
                    None => break,
                },
            };
            if len > tail.len() {
                break; // a frame cut short by a crash
            }
            log.keep(head[0] & !TIMED, time, &tail[..len]);
            rest = &tail[len..];
        }
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&path).ok();
        *log.file.lock().unwrap() = file.map(|f| (path, f));
        Arc::new(log)
    }

    /// Rewrite the file from what memory still holds, once it has grown
    /// well past that.
    fn compact(&self) {
        let g = self.chunks.lock().unwrap();
        let mut file = self.file.lock().unwrap();
        let Some((path, f)) = file.as_mut() else { return };
        if f.metadata().map_or(0, |m| m.len()) < 4 * LOG_KEPT as u64 {
            return;
        }
        let mut bytes = Vec::with_capacity(g.2 + 13 * g.0.len());
        for (kind, time, data) in g.0.iter().filter(|(_, _, d)| !d.is_empty()) {
            bytes.extend_from_slice(&Log::frame(*kind, *time, data));
        }
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, &bytes).and_then(|()| std::fs::rename(&tmp, &*path)).is_ok()
            && let Ok(new) = std::fs::OpenOptions::new().append(true).open(&*path)
        {
            *f = new;
        }
    }

    /// A frame as the file holds it.
    fn frame(kind: u8, time: u64, data: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(data.len() + 13);
        frame.push(if time == 0 { kind } else { kind | TIMED });
        frame.extend_from_slice(&(data.len() as u32).to_le_bytes());
        if time != 0 {
            frame.extend_from_slice(&time.to_le_bytes());
        }
        frame.extend_from_slice(data);
        frame
    }

    /// New output, arriving now: kept, and written to the file.
    fn push(&self, kind: u8, data: &[u8]) {
        let time = now_nanos();
        if let Some((_, file)) = self.file.lock().unwrap().as_mut() {
            let _ = file.write_all(&Log::frame(kind, time, data));
        }
        self.keep(kind, time, data);
    }

    /// Output kept in memory only (read back from the file, or new).
    fn keep(&self, kind: u8, time: u64, data: &[u8]) {
        let mut g = self.chunks.lock().unwrap();
        g.2 += data.len();
        g.0.push((kind, time, data.to_vec()));
        // Bound memory: forget the oldest output, keeping positions stable.
        let mut i = 0;
        while g.2 > LOG_KEPT && i < g.0.len() {
            g.2 -= g.0[i].2.len();
            g.0[i].2 = Vec::new();
            i += 1;
        }
        self.changed.notify_all();
    }

    fn finish(&self) {
        self.chunks.lock().unwrap().1 = true;
        self.changed.notify_all();
    }

    /// Write output from position `from` on, as Docker's multiplexed stream
    /// (or raw for terminals). With `follow`, keeps going until the process
    /// ends or the reader goes away.
    fn stream(&self, from: usize, follow: bool, raw: bool, kinds: (bool, bool), out: impl Write) {
        self.stream_at((from, 0), follow, raw, kinds, Window::default(), out)
    }

    /// Where the last `lines` lines of the chosen streams start: a chunk,
    /// and how far into it. A last line with no newline yet counts, as with
    /// Docker; an empty stream, or one with fewer lines, starts at the top.
    fn tail(&self, lines: usize, kinds: (bool, bool)) -> (usize, usize) {
        let g = self.chunks.lock().unwrap();
        if lines == 0 {
            return (g.0.len(), 0);
        }
        let wanted = |kind: u8| if kind == proto::STDERR { kinds.1 } else { kinds.0 };
        let mut seen = 0;
        // The newline ending the very last line does not start another.
        let mut last = true;
        for (i, (_, _, data)) in g.0.iter().enumerate().rev().filter(|(_, (kind, _, _))| wanted(*kind)) {
            for (at, &byte) in data.iter().enumerate().rev() {
                if std::mem::take(&mut last) && byte == b'\n' {
                    continue;
                }
                if byte == b'\n' {
                    seen += 1;
                    if seen == lines {
                        return (i, at + 1);
                    }
                }
            }
        }
        (0, 0)
    }

    /// `stream`, from a point inside a chunk (see `tail`), and only what
    /// arrived in `window`, each line led by its time if asked.
    fn stream_at(
        &self,
        (mut from, mut skip): (usize, usize),
        follow: bool,
        raw: bool,
        kinds: (bool, bool),
        window: Window,
        mut out: impl Write,
    ) {
        // Whether each stream (stdout, stderr) is at the start of a line.
        let mut line_start = [true, true];
        loop {
            let batch: Vec<(u8, u64, Vec<u8>)> = {
                let mut g = self.chunks.lock().unwrap();
                while follow && g.0.len() <= from && !g.1 {
                    g = self.changed.wait(g).unwrap();
                }
                if g.0.len() <= from {
                    return;
                }
                g.0[from..].to_vec()
            };
            from += batch.len();
            for (kind, time, mut data) in batch {
                // A tail may start partway into the first chunk.
                data.drain(..std::mem::take(&mut skip).min(data.len()));
                let stream = if kind == proto::STDERR { 2u8 } else { 1u8 };
                if data.is_empty() || (stream == 1 && !kinds.0) || (stream == 2 && !kinds.1) || time < window.since {
                    continue;
                }
                if window.until.is_some_and(|until| time > until) {
                    let _ = out.flush();
                    return;
                }
                if window.timestamps {
                    // Docker's form: RFC 3339 with nanoseconds, then a space.
                    let stamp = rfc3339(UNIX_EPOCH + Duration::from_nanos(time)) + " ";
                    let at_start = &mut line_start[usize::from(stream - 1)];
                    let mut stamped = Vec::with_capacity(data.len() + stamp.len());
                    for byte in data {
                        if std::mem::replace(at_start, byte == b'\n') {
                            stamped.extend_from_slice(stamp.as_bytes());
                        }
                        stamped.push(byte);
                    }
                    data = stamped;
                }
                let mut frame = Vec::with_capacity(data.len() + 8);
                if !raw {
                    frame.extend_from_slice(&[stream, 0, 0, 0]);
                    frame.extend_from_slice(&(data.len() as u32).to_be_bytes());
                }
                frame.extend_from_slice(&data);
                if out.write_all(&frame).is_err() {
                    return;
                }
            }
            let _ = out.flush();
        }
    }

    fn len(&self) -> usize {
        self.chunks.lock().unwrap().0.len()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Created,
    Running,
    Exited,
}

struct Container {
    id: String,
    name: String,
    /// The create request, as sent.
    body: Value,
    image: String,
    image_id: String,
    image_config: Value,
    /// The image's architecture: "arm64", or "amd64", which runs with Rosetta.
    arch: String,
    created: SystemTime,
    started: Option<SystemTime>,
    finished: Option<SystemTime>,
    status: Status,
    exit_code: i64,
    /// Its VM's kernel ran out of memory and killed one of its processes,
    /// in its last run (Docker's `State.OOMKilled`).
    oom_killed: bool,
    /// The VM this container runs in, while it runs.
    sandbox: Option<String>,
    /// The main process's session: signals and stdin are written here.
    session: Option<UnixStream>,
    log: Arc<Log>,
    /// The private segments it is on while it runs, one per Docker network,
    /// in the order of its network devices.
    links: Vec<Link>,
    /// (container port/proto, host port) published on localhost.
    ports: Vec<(String, u16)>,
    /// The Mac's address as this container sees it, when it has a network.
    gateway: String,
    /// Health check result: empty (no check), `starting`, `healthy` or
    /// `unhealthy`, and how many checks in a row have failed.
    health: String,
    failing: u64,
    /// Times its restart policy has started it again.
    restarts: u64,
    /// Stopped or killed on request, so its restart policy stands down.
    asked_to_stop: bool,
    /// Being stopped to be started again (`docker restart`): with `--rm` it
    /// stays this once.
    restarting: bool,
    /// Its VM stands still (`docker pause`); it still counts as running.
    paused: bool,
    /// As an earlier daemon saved it while it ran; it may be running still
    /// (see `Api::resume`).
    left_running: Option<Value>,
    /// Who last created or started it: the command, and the agent and app
    /// it ran under (see `origin`).
    origin: Option<Origin>,
    /// Who created it; clean-up rules for what agents made go by this.
    created_by: Option<Origin>,
}

fn container_dir(id: &str) -> PathBuf {
    paths::home().join("containers").join(id)
}

fn write_json(path: &Path, value: &Value) {
    let tmp = path.with_extension("tmp");
    if let Err(e) = std::fs::write(&tmp, value.to_string()).and_then(|()| std::fs::rename(&tmp, path)) {
        eprintln!("[docker] cannot save {}: {e}", path.display());
    }
}

impl Container {
    /// Record what must survive the daemon.
    fn save(&self) {
        let millis = |t: SystemTime| t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        let state = json!({
            "Id": self.id, "Name": self.name, "Body": self.body, "Image": self.image, "ImageId": self.image_id,
            "ImageConfig": self.image_config, "Architecture": self.arch, "Created": millis(self.created), "Started": self.started.map(millis),
            "Finished": self.finished.map(millis), "ExitCode": self.exit_code, "OOMKilled": self.oom_killed,
            "Status": match self.status { Status::Created => "created", Status::Running => "running", Status::Exited => "exited" },
            "Origin": self.origin.as_ref().map(Origin::to_json),
            "CreatedBy": self.created_by.as_ref().map(Origin::to_json),
            // What a later daemon needs to take a running container over.
            "Run": match (&self.status, &self.sandbox) {
                (Status::Running, Some(sandbox)) => json!({
                    "Sandbox": sandbox, "Ports": self.ports, "Gateway": self.gateway, "Restarts": self.restarts, "Paused": self.paused,
                    "Links": self.links.iter().map(|link| json!({
                        "Network": link.network, "Segment": link.segment, "Address": link.address, "Aliases": link.aliases,
                    })).collect::<Vec<_>>(),
                }),
                _ => Value::Null,
            },
        });
        write_json(&container_dir(&self.id).join("config.json"), &state);
    }

    /// A container as an earlier daemon left it. One it left running counts
    /// as ended until `Api::resume` finds its VM still there.
    fn load(dir: &Path) -> Option<Container> {
        let state: Value = serde_json::from_slice(&std::fs::read(dir.join("config.json")).ok()?).ok()?;
        let id =
            state["Id"].as_str().filter(|id| dir.file_name().is_some_and(|n| n.to_string_lossy() == *id))?.to_string();
        let time = |v: &Value| v.as_u64().map(|ms| UNIX_EPOCH + Duration::from_millis(ms));
        let c = Container {
            name: state["Name"].as_str()?.to_string(),
            body: state["Body"].clone(),
            image: state["Image"].as_str()?.to_string(),
            image_id: state["ImageId"].as_str()?.to_string(),
            image_config: state["ImageConfig"].clone(),
            arch: state["Architecture"].as_str().unwrap_or("arm64").to_string(),
            created: time(&state["Created"])?,
            started: time(&state["Started"]),
            finished: time(&state["Finished"]),
            status: if state["Status"] == "created" { Status::Created } else { Status::Exited },
            exit_code: state["ExitCode"].as_i64().unwrap_or(0),
            oom_killed: state["OOMKilled"].as_bool().unwrap_or(false),
            sandbox: None,
            session: None,
            log: Log::open(dir.join("log")),
            links: Vec::new(),
            ports: Vec::new(),
            gateway: String::new(),
            health: String::new(),
            failing: 0,
            restarts: 0,
            asked_to_stop: false,
            restarting: false,
            paused: false,
            left_running: (state["Status"] == "running").then(|| state["Run"].clone()),
            origin: Origin::from_json(&state["Origin"]),
            created_by: Origin::from_json(&state["CreatedBy"]),
            id,
        };
        if c.status == Status::Exited && c.left_running.is_none() {
            c.log.finish();
        }
        Some(c)
    }
}

impl Inner {
    /// A container, or a start of one that failed, is done with its
    /// volumes. Returned are the VMs that no longer have a container and
    /// whose volumes nothing uses, each with the paths to flush before it
    /// is destroyed (see `Api::retire`).
    fn leave_volumes(&mut self, id: &str) -> Vec<(String, Vec<String>)> {
        for volume in self.attached.values_mut() {
            volume.users.retain(|user| user != id);
        }
        // A start that failed before its VM existed.
        self.attached.retain(|_, volume| !(volume.users.is_empty() && volume.sandbox.is_empty()));
        let mut idle: Vec<(String, Vec<String>)> = Vec::new();
        for volume in self.attached.values().filter(|volume| !volume.closing) {
            let sandbox = &volume.sandbox;
            let in_use = self.attached.values().any(|other| other.sandbox == *sandbox && !other.users.is_empty())
                || self.containers.values().any(|c| c.sandbox.as_deref().map(client::vm_of) == Some(sandbox.as_str()))
                || self.pods.values().any(|pod| pod.vm == *sandbox && !pod.cells.is_empty());
            if !in_use && !sandbox.is_empty() {
                match idle.iter_mut().find(|(found, _)| found == sandbox) {
                    Some((_, paths)) => paths.push(volume.path.clone()),
                    None => idle.push((sandbox.clone(), vec![volume.path.clone()])),
                }
            }
        }
        for volume in self.attached.values_mut() {
            volume.closing |= idle.iter().any(|(sandbox, _)| *sandbox == volume.sandbox);
        }
        self.save_volumes();
        idle
    }

    /// A VM is gone, and with it the volumes it had.
    fn lose_vm(&mut self, sandbox: &str) {
        self.attached.retain(|_, volume| volume.sandbox != sandbox);
        self.save_volumes();
        let gone: Vec<String> =
            self.pods.iter().filter(|(_, pod)| pod.vm == sandbox).map(|(project, _)| project.clone()).collect();
        for project in gone {
            self.forget_pod(&project);
        }
        self.save_pods();
    }

    /// A stack no longer has a VM: drop it, and the links to volume disks it
    /// had, which would otherwise keep a removed volume's disk on the Mac.
    /// The disks themselves stay where they are.
    fn forget_pod(&mut self, project: &str) {
        self.pods.remove(project);
        let dir = stack_dir(project);
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().starts_with("vol-") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        // Only once nothing else is in it.
        let _ = std::fs::remove_dir(&dir);
    }

    /// A container leaves its stack's VM. True when nothing needs the VM any
    /// more: it was the last one, and the VM passes no volume on to others.
    fn leave_pod(&mut self, id: &str, vm: &str) -> bool {
        let Some((project, pod)) = self.pods.iter_mut().find(|(_, pod)| pod.vm == vm) else { return false };
        pod.cells.retain(|(cell, _)| cell != id);
        let serving =
            self.attached.values().any(|volume| volume.sandbox == vm && volume.users.iter().any(|user| user != id));
        let unneeded = pod.cells.is_empty() && !serving;
        if unneeded {
            let project = project.clone();
            self.forget_pod(&project);
        }
        self.save_pods();
        unneeded
    }

    /// The stacks' VMs, for a later daemon (see `Api::resume`).
    fn save_pods(&self) {
        let pods: serde_json::Map<String, Value> = self
            .pods
            .iter()
            .filter(|(_, pod)| !pod.vm.is_empty())
            .map(|(project, pod)| (project.clone(), json!({ "Vm": pod.vm, "Segments": pod.segments, "Shares": pod.shares, "Cells": pod.cells, "MemoryMB": pod.memory_mb, "MemorySource": pod.memory_source })))
            .collect();
        write_json(&paths::home().join("pods.json"), &Value::Object(pods));
    }

    /// Which VM has which volume, and for whom: a later daemon that takes
    /// running containers over needs it (see `Api::resume`).
    fn save_volumes(&self) {
        let volumes: serde_json::Map<String, Value> = self
            .attached
            .iter()
            .filter(|(_, volume)| !volume.sandbox.is_empty())
            .map(|(name, volume)| {
                (name.clone(), json!({ "Sandbox": volume.sandbox, "Path": volume.path, "Users": volume.users }))
            })
            .collect();
        write_json(&paths::home().join("attached.json"), &Value::Object(volumes));
    }

    /// Fill in the ids of the networks a container description names.
    /// Compose compares them, and the description's mounts, with what its
    /// project declares, and recreates a container that does not match.
    fn with_network_ids(&self, mut described: Value) -> Value {
        for (name, endpoint) in described["NetworkSettings"]["Networks"].as_object_mut().into_iter().flatten() {
            if let Some((id, _)) = self.networks.iter().find(|(_, network)| network["Name"] == name.as_str()) {
                endpoint["NetworkID"] = json!(id);
            }
        }
        described
    }

    fn save_networks(&self) {
        write_json(&paths::home().join("networks.json"), &json!({ "Networks": self.networks }));
    }

    fn load(&mut self) {
        for entry in std::fs::read_dir(paths::home().join("containers")).into_iter().flatten().flatten() {
            if let Some(c) = Container::load(&entry.path()) {
                self.containers.insert(c.id.clone(), c);
            }
        }
        let saved: Value = std::fs::read(paths::home().join("networks.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        for (id, network) in saved["Networks"].as_object().into_iter().flatten() {
            self.networks.insert(id.clone(), network.clone());
        }
    }
}

/// What a container mounts, as `Api::mounts` works it out.
#[derive(Default)]
struct Mounts {
    /// Host folders shared into the VM.
    shares: Vec<Value>,
    /// Volume disks, and the names of those volumes.
    volumes: Vec<Value>,
    names: Vec<String>,
    /// Single files, bound into place from a shared folder.
    binds: Vec<Value>,
    tmpfs: Vec<Value>,
}

/// A stopped container's VM, up for `docker cp` (see `Api::visit`).
struct Visit {
    api: Arc<Api>,
    id: String,
    sandbox: String,
    /// The copy of its root disk the VM booted from.
    disk: PathBuf,
    /// The copy wrote into the container: it becomes its root disk.
    keep: bool,
}

impl Drop for Visit {
    fn drop(&mut self) {
        let api = &self.api;
        // Its root disk at rest, before it is handed on or thrown away.
        let _ = client::control(&self.sandbox, "freeze");
        let (idle, serving) = {
            let mut inner = api.inner.lock().unwrap();
            let idle = inner.leave_volumes(&self.id);
            // A volume it attached that a container started meanwhile
            // still uses: the VM stays to serve it, as a stopped
            // container's does, and goes with the last user.
            let retiring = idle.iter().any(|(vm, _)| *vm == self.sandbox);
            (idle, !retiring && inner.attached.values().any(|volume| volume.sandbox == self.sandbox))
        };
        let retiring = idle.iter().any(|(vm, _)| *vm == self.sandbox);
        api.retire(idle);
        if !retiring && !serving {
            let _ = daemon::handle(&api.daemon, &json!({ "op": "destroy", "id": self.sandbox }));
        }
        if self.keep {
            let own = container_dir(&self.id).join("rootfs.img");
            let next = own.with_extension("next");
            if daemon::clone_file(&self.disk, &next)
                .and_then(|()| std::fs::rename(&next, &own).map_err(|e| e.to_string()))
                .is_err()
            {
                let _ = std::fs::remove_file(&next);
            }
        }
        let _ = std::fs::remove_file(&self.disk);
        api.inner.lock().unwrap().busy.retain(|other| *other != self.id);
        api.changed.notify_all();
    }
}

/// A running container's place on one Docker network.
#[derive(Clone)]
struct Link {
    /// The network as the container names it, and the switch segment it is.
    network: String,
    segment: String,
    address: String,
    /// Further names it answers to on this network only.
    aliases: Vec<String>,
}

impl Container {
    /// Its address on a network, or on its first one; empty when it has none.
    fn address_on(&self, network: Option<&str>) -> &str {
        let link = match network {
            Some(name) => self.links.iter().find(|link| link.network == name),
            None => self.links.first(),
        };
        link.map_or("", |link| link.address.as_str())
    }
}

struct ExecState {
    container: String,
    body: Value,
    running: bool,
    exit_code: i64,
    /// The running command's session, for window size changes.
    session: Option<UnixStream>,
}

#[derive(Default)]
struct Inner {
    containers: HashMap<String, Container>,
    networks: HashMap<String, Value>,
    execs: HashMap<String, ExecState>,
    events: Vec<mpsc::Sender<String>>,
    /// Image reference -> (image id, image config), so running a known image
    /// does not need the image engine. Cleared when images may have changed.
    refs: HashMap<String, (String, Value, String)>,
    /// Exit codes of containers that were removed, for a `wait` that asks
    /// after the fact (`docker run --rm` does).
    gone: HashMap<String, i64>,
    /// Bumped on teardown; a listener from an older generation stops.
    generation: u64,
    /// The volumes in use, by name.
    attached: HashMap<String, Attached>,
    /// The VMs Compose stacks share, by project.
    pods: HashMap<String, Pod>,
    /// Containers whose cell is being ended (see `Api::close_cell`): a new
    /// start of one waits for that.
    closing: Vec<String>,
    /// Containers being started, or whose files `docker cp` reaches while
    /// they are stopped (see `Api::visit`): each waits for the other, so
    /// two VMs never have one root disk, and a removal waits for both.
    busy: Vec<String>,
}

/// The VM the containers of one Compose stack share. Each container is a
/// cell in it (see the guest's `cell` module): its own root disk, network
/// namespace, host name and cgroup, under one kernel. Most of what a
/// container costs the Mac is its VM, so a stack of ten costs about what
/// one container does, plus what its programs use.
///
/// A VM's devices are fixed when it boots, so it gets a device for every
/// network, and a share for every Mac folder, that the project's
/// containers name at that point (Compose creates them all before it
/// starts any). A container that names others later gets a VM of its own.
struct Pod {
    /// Empty while it boots.
    vm: String,
    /// The Docker networks it is on, by segment: VLAN 1 on its trunk on.
    segments: Vec<String>,
    /// Mac folders shared into it, the n-th at /run/portal-share/<n>.
    shares: Vec<PathBuf>,
    /// Its containers, each with its index in it.
    cells: Vec<(String, u32)>,
    /// When someone last used one of its containers through Docker (exec,
    /// attach, copying files): with traffic on its ports, what keeps it
    /// awake (see `Api::watch_sleep`).
    last_used: Instant,
    /// It slept while /etc/hosts changed for its containers.
    hosts_stale: bool,
    /// The most memory it can have, in MB, fixed when it booted, and where
    /// that came from (see `stack_ceiling`); 0 for one an earlier Portal
    /// booted without saying.
    memory_mb: u64,
    memory_source: String,
}

/// Whether a container's VM sleeps (see the runner's `sleep`).
fn asleep(target: &str) -> bool {
    paths::run_dir().join(format!("{}.asleep", client::vm_of(target))).exists()
}

/// A place in a stack's VM: what `Api::join_stack` hands a container.
struct Joined {
    vm: String,
    index: u32,
    segments: Vec<String>,
    shares: Vec<PathBuf>,
}

/// Where a stack's folder (disk images and files, as hard links) is, on
/// the Mac and in its VM.
fn stack_dir(project: &str) -> PathBuf {
    paths::home().join("stacks").join(project)
}
const STACK_IN_VM: &str = "/run/portal-stack";

/// Portal's settings, as the app changes them (see `PUT /portal/settings`):
/// `StackMemoryMB`, the memory ceiling of a stack's VM unless the stack
/// says otherwise, and `Stacks`, by project, each with its own `MemoryMB`.
fn settings() -> Value {
    std::fs::read(paths::home().join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// The ceiling a stack's VM gets unless set otherwise. Its memory is
/// elastic: it takes from the Mac what its programs use, not this; a
/// higher ceiling costs the Mac about 1.5% of it while it runs.
const STACK_MEMORY_MB: u64 = 4096;

/// The Mac's memory, in MB.
fn mac_memory_mb() -> u64 {
    let (mut bytes, mut size) = (0u64, std::mem::size_of::<u64>());
    let found = unsafe {
        libc::sysctlbyname(c"hw.memsize".as_ptr(), (&raw mut bytes).cast(), &mut size, std::ptr::null_mut(), 0)
    } == 0;
    if found { bytes >> 20 } else { 16384 }
}

/// A size such as `8g`, `6144m` or `512M`, in MB; a bare number is MB.
fn megabytes(text: &str) -> Option<u64> {
    let text = text.trim().to_ascii_lowercase();
    let text = text.strip_suffix('b').unwrap_or(&text);
    let (number, scale) = match text.chars().last()? {
        'g' => (&text[..text.len() - 1], 1024.0),
        'm' => (&text[..text.len() - 1], 1.0),
        't' => (&text[..text.len() - 1], 1024.0 * 1024.0),
        _ => (text, 1.0),
    };
    let mb = number.trim().parse::<f64>().ok().filter(|n| *n > 0.0)? * scale;
    Some(mb as u64)
}

/// The memory ceiling, in MB, of a stack's VM for the containers whose
/// create requests are `bodies`, and where it comes from: the stack's own
/// setting in the app (`stack`), the label `dev.portal.stack-memory` on a
/// service (`label`, the largest), `PORTAL_STACK_MEMORY` where the daemon
/// started (`environment`), the app's default (`settings`), or Portal's
/// (`default`). It is at least what the services' own limits add up to,
/// and some for the VM (`limits`), and at most the Mac's memory (`mac`).
fn stack_ceiling<'a>(project: &str, bodies: impl Iterator<Item = &'a Value>) -> (u64, &'static str) {
    let (mut limits, mut label) = (0, None::<u64>);
    for body in bodies {
        limits += body["HostConfig"]["Memory"].as_u64().filter(|&m| m > 0).map_or(0, |m| m >> 20);
        if let Some(mb) = body["Labels"]["dev.portal.stack-memory"].as_str().and_then(megabytes) {
            label = Some(label.map_or(mb, |other| other.max(mb)));
        }
    }
    let saved = settings();
    let environment = std::env::var("PORTAL_STACK_MEMORY").ok().and_then(|mb| megabytes(&mb));
    let (chosen, source) = if let Some(mb) = saved["Stacks"][project]["MemoryMB"].as_u64() {
        (mb, "stack")
    } else if let Some(mb) = label {
        (mb, "label")
    } else if let Some(mb) = environment {
        (mb, "environment")
    } else if let Some(mb) = saved["StackMemoryMB"].as_u64() {
        (mb, "settings")
    } else {
        (STACK_MEMORY_MB, "default")
    };
    let (floor, most) = (limits + 256, mac_memory_mb());
    match chosen.max(512) {
        mb if mb < floor && floor <= most => (floor, "limits"),
        mb if mb > most => (most, "mac"),
        mb => (mb, source),
    }
}

/// The Compose project whose VM a container shares, when it can share one.
/// `PORTAL_STACK_VM=0` gives every container a VM of its own. A container
/// with privileges, devices or a capability beyond `SHAREABLE` gets one
/// too: it could reach the others.
fn stack_of(c: &Container) -> Option<String> {
    if std::env::var("PORTAL_STACK_VM").is_ok_and(|v| v == "0") {
        return None;
    }
    let project = c.body["Labels"]["com.docker.compose.project"].as_str()?;
    let host_config = &c.body["HostConfig"];
    let mode = host_config["NetworkMode"].as_str().unwrap_or("");
    let shareable = host_config["Privileged"].as_bool() != Some(true)
        && !matches!(mode, "none" | "host")
        && !mode.starts_with("container:")
        && host_config["Devices"].as_array().is_none_or(|d| d.is_empty())
        && capabilities(host_config).is_ok_and(|caps| caps.is_some_and(|caps| caps & !shareable() == 0));
    (shareable && paths::is_safe_name(project)).then(|| project.to_string())
}

/// The Mac folders a container description binds, as `Api::mounts` shares
/// them (single files go through the stack's folder instead).
fn bind_dirs(body: &Value) -> Vec<PathBuf> {
    let host_config = &body["HostConfig"];
    let mut sources: Vec<String> = host_config["Binds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|b| b.split(':').next())
        .map(String::from)
        .collect();
    sources.extend(
        host_config["Mounts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["Type"] == "bind")
            .filter_map(|m| m["Source"].as_str().map(String::from)),
    );
    sources
        .into_iter()
        .filter(|source| source.starts_with('/') && !Path::new(source).is_file())
        .filter_map(|source| std::fs::create_dir_all(&source).ok().and_then(|()| std::fs::canonicalize(&source).ok()))
        .collect()
}

/// A volume in use. Its disk is attached to one VM: that of the first
/// container to start with it. Every container that starts with it later
/// gets it from that VM, over 9P (see `Api::remote_volume`). The VM
/// therefore stays for as long as any of them runs, even after its own
/// container has ended.
struct Attached {
    /// The VM with the disk. Empty while that VM is still being started.
    sandbox: String,
    /// Where that VM has the volume, writable.
    path: String,
    /// The containers using it.
    users: Vec<String>,
    /// Nothing uses it any more and its VM is being destroyed. A container
    /// that wants the volume waits for that, then attaches the disk itself.
    closing: bool,
}

/// A volume the container gets from another container's VM.
struct Remote {
    sandbox: String,
    source: String,
    target: String,
    read_only: bool,
}

struct Engine {
    id: Option<String>,
    users: usize,
    last_used: Instant,
}

struct Api {
    daemon: daemon::Shared,
    inner: Mutex<Inner>,
    changed: Condvar,
    engine: Mutex<Engine>,
    /// A create can be using a cached disk before the container is visible.
    creating: RwLock<()>,
    /// One image conversion at a time.
    converting: Mutex<()>,
    /// One stack VM boots at a time.
    pod_boot: Mutex<()>,
    /// Agent runs (process, start time) seen ended, and since when.
    agents_gone: Mutex<HashMap<(i32, u64), Instant>>,
}

static API: OnceLock<Arc<Api>> = OnceLock::new();

fn socket_path() -> PathBuf {
    paths::home().join("docker.sock")
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)).expect("/dev/urandom");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// RFC 3339 in UTC, the way Docker prints times.
fn rfc3339(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (secs, nanos) = (d.as_secs() as i64, d.subsec_nanos());
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{nanos:09}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn ago(t: SystemTime) -> String {
    let s = t.elapsed().map_or(0, |d| d.as_secs());
    match s {
        0..=59 => format!("{s} seconds"),
        60..=3599 => format!("{} minutes", s / 60),
        3600..=86399 => format!("{} hours", s / 3600),
        _ => format!("{} days", s / 86400),
    }
}

/// The tags a classic build asks for: `t` may be given more than once, so
/// not from the parsed query.
fn build_tags(req: &Request) -> Vec<String> {
    let line = String::from_utf8_lossy(&req.head);
    let target = line.split(' ').nth(1).unwrap_or("");
    target
        .split_once('?')
        .map_or("", |(_, query)| query)
        .split('&')
        .filter_map(|pair| pair.strip_prefix("t="))
        .map(percent_decode)
        .filter(|tag| !tag.is_empty())
        .collect()
}

/// Who built which image: `docker build -t <tag>` and `docker compose
/// build`, by tag, with the time. Kept in `builds.json` for the app and for
/// clean-up rules; a tag built again is who built it last.
fn record_build(origin: &Origin, tags: Vec<String>) {
    if tags.is_empty() {
        return;
    }
    static LOCK: Mutex<()> = Mutex::new(());
    let _held = LOCK.lock().unwrap();
    let mut all = builds();
    let at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    for tag in tags {
        let tag =
            if tag.rsplit('/').next().is_some_and(|last| last.contains(':')) { tag } else { format!("{tag}:latest") };
        all[tag] = json!({ "Origin": origin.to_json(), "StartedBy": origin.describe(), "At": at });
    }
    write_json(&paths::home().join("builds.json"), &all);
}

fn builds() -> Value {
    std::fs::read(paths::home().join("builds.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let hex = |i: usize| bytes.get(i).and_then(|&b| (b as char).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                i += 3;
            }
            (b'+', _, _) => {
                out.push(b' ');
                i += 1;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------- image engine

impl Api {
    /// Make sure the image engine VM is up, and count one more user of it.
    fn engine_acquire(&self) -> Result<String, String> {
        let mut engine = self.engine.lock().unwrap();
        if let Some(id) = &engine.id {
            let alive = daemon::handle(&self.daemon, &json!({ "op": "list" }))
                .ok()
                .and_then(|l| {
                    l["sandboxes"]
                        .as_array()
                        .map(|a| a.iter().any(|s| s["id"] == id.as_str() && s["state"] == "running"))
                })
                .unwrap_or(false);
            if !alive {
                engine.id = None;
            }
        }
        if engine.id.is_none() {
            let dir = paths::home().join("engine");
            let oci = paths::home().join("oci");
            std::fs::create_dir_all(&dir).and_then(|()| std::fs::create_dir_all(&oci)).map_err(|e| e.to_string())?;
            let data = dir.join("data.img");
            if !data.exists() {
                // Sparse: takes space only as images are stored.
                File::create(&data)
                    .and_then(|f| f.set_len(64 << 30))
                    .map_err(|e| format!("{}: {e}", data.display()))?;
            }
            let created = daemon::handle(
                &self.daemon,
                &json!({
                    "op": "create", "image": "docker", "net": "nat", "pool": false, "elastic_memory": true,
                    "cpus": 4, "mem_mb": 4096, "data_disk": data,
                    // Builds for amd64 run their steps with Rosetta.
                    "rosetta": crate::vm::rosetta().is_ok(),
                    "mounts": [{ "host": oci, "guest": "/oci" }],
                }),
            )
            .map_err(|e| {
                format!("cannot start the image engine: {e} (build its image: scripts/mk-containers-image.sh)")
            })?;
            let id = created["id"].as_str().unwrap_or("").to_string();
            let wait = format!(
                "i=0; until [ -S {ENGINE_SOCKET} ]; do i=$((i+1)); [ $i -gt 2000 ] && exit 1; sleep 0.01; done"
            );
            if engine_sh(&id, &wait, 30).map(|(code, _)| code) != Ok(0) {
                let _ = daemon::handle(&self.daemon, &json!({ "op": "destroy", "id": id }));
                return Err("the image engine did not start".into());
            }
            engine.id = Some(id);
        }
        engine.users += 1;
        Ok(engine.id.clone().unwrap())
    }

    fn engine_release(&self) {
        let mut engine = self.engine.lock().unwrap();
        engine.users = engine.users.saturating_sub(1);
        engine.last_used = Instant::now();
    }

    /// Stop the image engine cleanly, so its disk is consistent.
    fn engine_stop(&self, idle: bool) {
        let mut engine = self.engine.lock().unwrap();
        if idle && engine.users != 0 {
            return;
        }
        if let Some(id) = engine.id.take() {
            if engine.users == 0 {
                self.prune_oci(&id);
            }
            let stop = "kill $(pidof dockerd) 2>/dev/null; i=0; while pidof dockerd >/dev/null && [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done; sync; fstrim /var/lib/docker 2>/dev/null; umount /var/lib/docker 2>/dev/null; sync";
            let _ = engine_sh(&id, stop, 15);
            let _ = daemon::handle(&self.daemon, &json!({ "op": "destroy", "id": id }));
        }
    }

    /// One request to the image engine's own Docker API.
    /// A container made from an image, named as on the command line or by its ID.
    fn image_user(&self, reference: &str) -> Option<String> {
        let reference = percent_decode(reference);
        let tagged = if reference.rsplit('/').next().is_some_and(|last| last.contains(':')) {
            reference.clone()
        } else {
            format!("{reference}:latest")
        };
        let hex = reference.trim_start_matches("sha256:");
        let by_id = hex.len() >= 12 && hex.bytes().all(|b| b.is_ascii_hexdigit());
        let inner = self.inner.lock().unwrap();
        inner
            .containers
            .values()
            .find(|c| {
                c.image == reference
                    || c.image == tagged
                    || (by_id && c.image_id.trim_start_matches("sha256:").starts_with(hex))
            })
            .map(|c| c.name.clone())
    }

    /// `docker image prune`: remove images no container was made from;
    /// only untagged ones, unless the filter dangling=false asks for all.
    fn prune_images(&self, filters: &Value) -> Reply {
        only_filters(filters, &["dangling", "label", "label!"])?;
        let untagged_only = filter_values(filters, "dangling").iter().all(|v| is_true(v));
        let (status, body) = self.engine_request("GET", "/images/json").map_err(|e| (500, e))?;
        let images: Vec<Value> = serde_json::from_slice(&body)
            .ok()
            .filter(|_| status == 200)
            .ok_or((500, "the image engine did not list its images".to_string()))?;
        let used: Vec<String> = self.inner.lock().unwrap().containers.values().map(|c| c.image_id.clone()).collect();
        let (mut deleted, mut reclaimed) = (Vec::new(), 0);
        for image in images {
            let id = image["Id"].as_str().unwrap_or("");
            let tagged = image["RepoTags"].as_array().is_some_and(|tags| tags.iter().any(|t| t != "<none>:<none>"));
            let wanted = passes(filters, |key, value| key != "label" || label_matches(&image["Labels"], value));
            if id.is_empty() || used.iter().any(|u| u == id) || (untagged_only && tagged) || !wanted {
                continue;
            }
            if let Ok((200, said)) = self.engine_request("DELETE", &format!("/images/{id}?force=1")) {
                deleted.extend(serde_json::from_slice::<Vec<Value>>(&said).unwrap_or_default());
                reclaimed += image["Size"].as_u64().unwrap_or(0);
            }
        }
        if !deleted.is_empty() {
            self.engine_discard();
        }
        Ok((200, json!({ "ImagesDeleted": deleted, "SpaceReclaimed": reclaimed })))
    }

    /// The images the engine tagged since a BuildKit connection opened, as
    /// built by whoever opened it. Two builds at once from different places
    /// can be told apart only by time, so either may be named for both.
    fn record_kit_build(&self, origin: &Origin, since: SystemTime) {
        let secs = |t: SystemTime| t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let (from, until) = (secs(since), secs(SystemTime::now()) + 1);
        let filters = percent_encode(r#"{"type":["image"],"event":["tag"]}"#);
        let Ok((200, body)) =
            self.engine_request("GET", &format!("/events?since={from}&until={until}&filters={filters}"))
        else {
            return;
        };
        // One JSON document per event.
        let tags: Vec<String> = serde_json::Deserializer::from_slice(&body)
            .into_iter::<Value>()
            .flatten()
            .filter_map(|event| event["Actor"]["Attributes"]["name"].as_str().map(String::from))
            .collect();
        record_build(origin, tags);
    }

    /// The image engine gives the Mac back the space of what it deleted:
    /// now, and again once its own cleanup, which goes on after the
    /// answer, is done.
    fn engine_discard(&self) {
        let engine = self.engine.lock().unwrap().id.clone();
        if let Some(id) = engine {
            let _ = client::control_reply(&id, "discard");
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(30));
                let _ = client::control_reply(&id, "discard");
            });
        }
    }

    fn engine_request(&self, method: &str, path: &str) -> Result<(u16, Vec<u8>), String> {
        let id = self.engine_acquire()?;
        let result = Self::request_on(&id, method, path, Duration::from_secs(60));
        self.engine_release();
        result
    }

    fn request_on(id: &str, method: &str, path: &str, timeout: Duration) -> Result<(u16, Vec<u8>), String> {
        let mut stream = client::tunnel(id, &format!("unix:{ENGINE_SOCKET}"))?;
        let _ = stream.set_read_timeout(Some(timeout));
        // A path may name its own API version (newer than Portal's).
        let version = if path.starts_with("/v1.") { String::new() } else { format!("/v{API_VERSION}") };
        write!(stream, "{method} {version}{path} HTTP/1.0\r\nHost: portal\r\n\r\n").map_err(|e| e.to_string())?;
        let mut reply = Vec::new();
        (&stream).take(16 << 20).read_to_end(&mut reply).map_err(|e| e.to_string())?;
        let split = reply.windows(4).position(|w| w == b"\r\n\r\n").ok_or("bad reply from the image engine")?;
        let status = std::str::from_utf8(&reply[..split])
            .ok()
            .and_then(|h| h.split(' ').nth(1)?.parse().ok())
            .ok_or("bad reply from the image engine")?;
        Ok((status, reply[split + 4..].to_vec()))
    }

    /// Called with the engine locked and no users, after any image rules.
    /// No pull or retag can race the inventory. Never wait for a create or
    /// conversion here: it might itself be waiting for the engine.
    fn prune_oci(&self, id: &str) {
        let (Ok(_creating), Ok(_converting)) = (self.creating.try_write(), self.converting.try_lock()) else { return };
        let Ok((200, body)) =
            Self::request_on(id, "GET", "/v1.49/images/json?all=1&manifests=1", Duration::from_secs(5))
        else {
            return;
        };
        let Some(mut keep) = image_prefixes(&body) else { return };
        {
            let Ok(inner) = self.inner.try_lock() else { return };
            for c in inner.containers.values() {
                let Some(prefix) = image_prefix(&c.image_id) else { return };
                keep.insert(prefix.to_string());
            }
        }
        prune_disks(&paths::home().join("oci"), &keep);

        // An interrupted export can also leave its unpacked tree on the
        // engine disk. Remove only our staging directories before fstrim.
        let cleanup = r#"for t in /var/lib/docker/portal-tmp-*; do
            [ -d "$t" ] || continue
            key=${t#/var/lib/docker/portal-tmp-}
            key=${key%-amd64}
            case "$key" in *[!0-9a-f]*) continue ;; esac
            [ "${#key}" = 24 ] && rm -rf "$t"
        done"#;
        let _ = engine_sh(id, cleanup, 10);
    }

    /// Image id, config and architecture for a reference, from the cache
    /// or the engine. With a platform (`--platform`), an image of another
    /// architecture is not found, as with Docker: the client then pulls the
    /// one asked for.
    fn image(&self, reference: &str, platform: Option<&str>) -> Result<(String, Value, String), Fail> {
        let wanted = platform.filter(|p| !p.is_empty()).map(arch_of).transpose().map_err(|e| (400, e))?;
        // One tag holds every platform pulled for it; without a platform the
        // engine picks this Mac's own, or else whichever it has.
        let key = format!("{reference}|{}", wanted.as_deref().unwrap_or(""));
        let cached = self.inner.lock().unwrap().refs.get(&key).cloned();
        let found = match cached.filter(|hit| oci_dir(&hit.0, &hit.2).join("rootfs.img").exists()) {
            Some(hit) => hit,
            None => {
                let lookup = |arch: Option<&str>| -> Result<Option<Value>, Fail> {
                    let path = match arch {
                        Some(arch) => {
                            let platform = json!({ "os": "linux", "architecture": arch }).to_string();
                            format!("/v1.49/images/{reference}/json?platform={}", percent_encode(&platform))
                        }
                        None => format!("/images/{reference}/json"),
                    };
                    let (status, body) = self.engine_request("GET", &path).map_err(|e| (500, e))?;
                    if status != 200 {
                        return Ok(None);
                    }
                    serde_json::from_slice(&body).map(Some).map_err(|e| (500, e.to_string()))
                };
                let mismatch = |arch: &str| {
                    (
                        404,
                        format!(
                            "image with reference {reference} was found but does not match the specified platform: wanted linux/{arch}"
                        ),
                    )
                };
                // A platform listed but not pulled has no architecture yet:
                // not found, so the client pulls it.
                let pulled = |info: &Value| info["Architecture"].as_str().is_some_and(|a| !a.is_empty());
                let info = match &wanted {
                    Some(arch) => match lookup(Some(arch))? {
                        Some(info) if pulled(&info) => info,
                        _ => return Err(mismatch(arch)),
                    },
                    // Without a platform this Mac's own comes first, as with
                    // Docker; a tag with none for arm64 runs what it has.
                    None => match lookup(Some("arm64"))? {
                        Some(info) if pulled(&info) => info,
                        Some(_) => return Err((404, format!("No such image: {reference}"))),
                        None => match lookup(None)? {
                            Some(info) if pulled(&info) => info,
                            _ => return Err((404, format!("No such image: {reference}"))),
                        },
                    },
                };
                let id = info["Id"].as_str().unwrap_or("").to_string();
                let arch = arch_of(info["Architecture"].as_str().unwrap_or("")).map_err(|e| (400, e))?;
                self.rootfs(&id, &arch, reference).map_err(|e| (500, e))?;
                let found = (id, info["Config"].clone(), arch);
                self.inner.lock().unwrap().refs.insert(key, found.clone());
                found
            }
        };
        if let Some(wanted) = wanted.filter(|w| *w != found.2) {
            return Err((
                404,
                format!(
                    "image with reference {reference} was found but does not match the specified platform: wanted linux/{wanted}, actual: linux/{}",
                    found.2
                ),
            ));
        }
        Ok(found)
    }

    /// The bootable disk for an image on one architecture, converting it
    /// on first use. An image of one platform out of several has an id the
    /// engine does not take as a name, so then it is found by `reference`.
    fn rootfs(&self, image_id: &str, arch: &str, reference: &str) -> Result<PathBuf, String> {
        let safe = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"./:_@-".contains(&b));
        if !safe(image_id) || !safe(reference) || !matches!(arch, "arm64" | "amd64") {
            return Err(format!("cannot prepare image {reference}: unexpected name"));
        }
        let dir = oci_dir(image_id, arch);
        let disk = dir.join("rootfs.img");
        let _one = self.converting.lock().unwrap();
        if disk.exists() {
            return Ok(disk);
        }
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let id = self.engine_acquire()?;
        // Export the image's filesystem and pack it into an ext4 image,
        // written straight to the shared folder. Sparse: 16 GB is the limit a
        // container can grow to, not what it takes.
        let script = format!(
            "set -e; export DOCKER_HOST=unix://{ENGINE_SOCKET}; d=/oci/{name}; t=/var/lib/docker/portal-tmp-{name}; \
             trap 'rm -f $d/rootfs.tmp; rm -rf $t' EXIT; rm -rf $t; mkdir -p $d $t; \
             s={image_id}; docker image inspect $s >/dev/null 2>&1 || s={reference}; \
             c=$(docker create --platform linux/{arch} $s 2>/dev/null || docker create --platform linux/{arch} $s /portal-no-command); \
             docker export $c | tar -x -C $t; docker rm $c >/dev/null; \
             mkdir -p $t/etc $t/proc $t/sys $t/dev $t/tmp $t/run; \
             mke2fs -q -t ext4 -d $t -E lazy_itable_init=1,lazy_journal_init=1 $d/rootfs.tmp 16G; \
             mv $d/rootfs.tmp $d/rootfs.img"
        );
        let result = engine_sh(&id, &script, 900);
        self.engine_release();
        match result {
            Ok((0, _)) if disk.exists() => Ok(disk),
            Ok((_, output)) => Err(format!("cannot prepare image: {}", output.trim())),
            Err(e) => Err(format!("cannot prepare image: {e}")),
        }
    }
}

/// The architecture a platform or an image names, as Docker writes it, if
/// Portal can run it: arm64 natively, amd64 with Rosetta.
fn arch_of(platform: &str) -> Result<String, String> {
    let mut parts = platform.split('/');
    let first = parts.next().unwrap_or("");
    let arch = if first == "linux" { parts.next().unwrap_or("") } else { first };
    match arch {
        "arm64" | "aarch64" => Ok("arm64".into()),
        "amd64" | "x86_64" | "x86-64" => Ok("amd64".into()),
        _ => Err(format!("Portal runs arm64 and amd64 (linux/x86_64) images, not {platform}")),
    }
}

/// Where an image's disk is kept. One image can hold several platforms, so
/// a disk for amd64 gets its own folder.
fn oci_dir(image_id: &str, arch: &str) -> PathBuf {
    let hex: String = image_id.trim_start_matches("sha256:").chars().filter(char::is_ascii_hexdigit).take(24).collect();
    let name = if hex.is_empty() { "unknown".to_string() } else { hex };
    paths::home().join("oci").join(if arch == "amd64" { format!("{name}-amd64") } else { name })
}

fn image_prefix(id: &str) -> Option<&str> {
    let hex = id.strip_prefix("sha256:")?;
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| &hex[..24])
}

/// An image list normally gives index IDs, but the disks are named for
/// individual platform manifests. Skip collection if the list is incomplete.
fn image_prefixes(body: &[u8]) -> Option<HashSet<String>> {
    let images: Vec<Value> = serde_json::from_slice(body).ok()?;
    let mut keep = HashSet::new();
    for image in images {
        keep.insert(image_prefix(image["Id"].as_str()?)?.to_string());
        let manifests = image["Manifests"].as_array()?;
        if manifests.is_empty() {
            return None;
        }
        for manifest in manifests {
            keep.insert(image_prefix(manifest["ID"].as_str()?)?.to_string());
        }
    }
    Some(keep)
}

fn prune_disks(oci: &Path, keep: &HashSet<String>) {
    if oci.is_symlink() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(oci) else { return };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|ty| ty.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let prefix = name.strip_suffix("-amd64").unwrap_or(name);
        if prefix.len() != 24 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let dir = entry.path();
        let _ = std::fs::remove_file(dir.join("rootfs.tmp"));
        if !keep.contains(prefix) && std::fs::remove_file(dir.join("rootfs.img")).is_ok() {
            eprintln!("[docker] removed unused image disk {name}");
        }
        let _ = std::fs::remove_dir(dir); // only if empty
    }
}

/// Run a shell script in the image engine; returns its exit code and output.
fn engine_sh(id: &str, script: &str, timeout_secs: u64) -> Result<(i32, String), String> {
    let req = proto::ExecRequest { argv: vec!["/bin/sh".into(), "-c".into(), script.into()], ..Default::default() };
    let mut output = Vec::new();
    let code = client::exec(id, &req, None, Some(Duration::from_secs(timeout_secs)), |_, data| {
        if output.len() < 64 * 1024 {
            output.extend_from_slice(data);
        }
    })?;
    Ok((code, String::from_utf8_lossy(&output).into_owned()))
}

// ---------------------------------------------------------------- containers

impl Inner {
    /// Find a container by id, id prefix or name.
    fn resolve(&self, key: &str) -> Option<String> {
        let key = key.trim_start_matches('/');
        if self.containers.contains_key(key) {
            return Some(key.to_string());
        }
        if let Some(c) = self.containers.values().find(|c| c.name == key) {
            return Some(c.id.clone());
        }
        let mut hits = self.containers.keys().filter(|id| !key.is_empty() && id.starts_with(key));
        match (hits.next(), hits.next()) {
            (Some(id), None) => Some(id.clone()),
            _ => None,
        }
    }
}

/// Tell `docker events` listeners (Compose is one) what happened.
fn emit(events: &mut Vec<mpsc::Sender<String>>, action: &str, c: &Container) {
    {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let mut attributes = c.body["Labels"].as_object().cloned().unwrap_or_default();
        attributes.insert("name".into(), json!(c.name));
        attributes.insert("image".into(), json!(c.image));
        if action == "die" {
            attributes.insert("exitCode".into(), json!(c.exit_code.to_string()));
        }
        let line = json!({
            "Type": "container", "Action": action, "status": action, "id": c.id, "from": c.image,
            "Actor": { "ID": c.id, "Attributes": attributes },
            "scope": "local", "time": now.as_secs(), "timeNano": now.as_nanos() as u64,
        })
        .to_string()
            + "\n";
        events.retain(|tx| tx.send(line.clone()).is_ok());
    }
}

fn not_found(key: &str) -> Fail {
    (404, format!("No such container: {key}"))
}

/// Networks a container is attached to: name -> endpoint settings.
fn networks_of(c: &Container) -> serde_json::Map<String, Value> {
    let mut nets = c.body["NetworkingConfig"]["EndpointsConfig"].as_object().cloned().unwrap_or_default();
    // "default" is another name for the bridge network.
    if let Some(endpoint) = nets.remove("default") {
        nets.insert("bridge".into(), endpoint);
    }
    if nets.is_empty() {
        let mode = c.body["HostConfig"]["NetworkMode"].as_str().filter(|m| !m.is_empty()).unwrap_or("bridge");
        let mode = if mode == "default" { "bridge" } else { mode };
        nets.insert(mode.to_string(), json!({}));
    }
    nets
}

/// The ports a container says it listens on: its image's and its own.
fn exposed_ports(body: &Value, image_config: &Value) -> std::collections::BTreeSet<String> {
    [image_config, body]
        .iter()
        .filter_map(|v| v["ExposedPorts"].as_object())
        .flatten()
        .map(|(k, _)| k.clone())
        .collect()
}

/// The ports to publish (`-p`, and with `-P` every exposed one), each with
/// the port asked for on the Mac, or None for any free one.
fn wanted_ports(body: &Value, image_config: &Value) -> Result<Vec<(String, Option<u16>)>, String> {
    let host_config = &body["HostConfig"];
    let mut wanted = Vec::new();
    for (port, bindings) in host_config["PortBindings"].as_object().into_iter().flatten() {
        for binding in bindings.as_array().into_iter().flatten() {
            let host = binding["HostPort"].as_str().and_then(|p| p.parse::<u16>().ok()).filter(|&p| p > 0);
            wanted.push((port.clone(), host));
        }
    }
    if host_config["PublishAllPorts"].as_bool() == Some(true) {
        for port in exposed_ports(body, image_config) {
            if !wanted.iter().any(|(named, _)| *named == port) {
                wanted.push((port, None));
            }
        }
    }
    match wanted.iter().find(|(port, _)| !matches!(port.split_once('/'), None | Some((_, "tcp" | "udp")))) {
        Some((port, _)) => Err(format!("cannot publish {port}: Portal publishes TCP and UDP ports")),
        None => Ok(wanted),
    }
}

/// Where on the Mac a container's published port is, as a forward names it.
fn published_at(port: &str, host: u16) -> String {
    let kind = if port.ends_with("/udp") { "udp" } else { "tcp" };
    format!("{kind}:127.0.0.1:{host}")
}

fn port_map(c: &Container) -> Value {
    let mut ports = serde_json::Map::new();
    for key in exposed_ports(&c.body, &c.image_config) {
        ports.insert(key, Value::Null);
    }
    for (port, host) in &c.ports {
        ports.insert(port.clone(), json!([{ "HostIp": "127.0.0.1", "HostPort": host.to_string() }]));
    }
    Value::Object(ports)
}

fn state_name(c: &Container) -> &'static str {
    match c.status {
        Status::Created => "created",
        Status::Running if c.paused => "paused",
        Status::Running => "running",
        Status::Exited => "exited",
    }
}

/// The entrypoint and command to run, from those asked for and the image's,
/// by Docker's rules: an entrypoint replaces both of the image's; without one,
/// an empty command (`[]`) counts as none given, so the image's is used.
fn command_of(asked: [&Value; 2], image: [&Value; 2]) -> (Vec<String>, Vec<String>) {
    let list = |v: &Value| -> Vec<String> {
        v.as_array().into_iter().flatten().filter_map(|s| s.as_str().map(String::from)).collect()
    };
    let (entrypoint, cmd) = (list(asked[0]), list(asked[1]));
    // `--entrypoint ""` takes the image's entrypoint away.
    if entrypoint == [""] {
        return (Vec::new(), cmd);
    }
    if !entrypoint.is_empty() {
        return (entrypoint, cmd);
    }
    let entrypoint = if asked[0].is_array() { Vec::new() } else { list(image[0]) };
    (entrypoint, if cmd.is_empty() { list(image[1]) } else { cmd })
}

/// Entrypoint + command and environment, image defaults overridden by the request.
fn process_of(c: &Container) -> (Vec<String>, Vec<(String, String)>, String) {
    let list = |v: &Value| -> Option<Vec<String>> {
        v.as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
    };
    let (entrypoint, cmd) =
        command_of([&c.body["Entrypoint"], &c.body["Cmd"]], [&c.image_config["Entrypoint"], &c.image_config["Cmd"]]);
    let mut env: Vec<(String, String)> = vec![
        ("PATH".into(), "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()),
        ("HOSTNAME".into(), hostname_of(c)),
    ];
    for entry in list(&c.image_config["Env"]).into_iter().chain(list(&c.body["Env"])).flatten() {
        let (key, value) = entry.split_once('=').unwrap_or((&entry, ""));
        env.retain(|(k, _)| k != key);
        env.push((key.to_string(), value.to_string()));
    }
    let cwd = [&c.body["WorkingDir"], &c.image_config["WorkingDir"]]
        .iter()
        .find_map(|v| v.as_str().filter(|s| !s.is_empty()))
        .unwrap_or("/")
        .to_string();
    (entrypoint.into_iter().chain(cmd).collect(), env, cwd)
}

/// A health check: the command, and how often and how patiently to run it.
struct Probe {
    argv: Vec<String>,
    interval: Duration,
    timeout: Duration,
    retries: u64,
    start_period: Duration,
    start_interval: Duration,
}

/// A container's health check: its own, else its image's. Times are given
/// in nanoseconds, zero meaning Docker's default.
fn probe_of(c: &Container) -> Option<Probe> {
    let sources = [&c.body["Healthcheck"], &c.image_config["Healthcheck"]];
    let test = sources.iter().find_map(|h| h["Test"].as_array().filter(|t| !t.is_empty()))?;
    let test: Vec<&str> = test.iter().filter_map(Value::as_str).collect();
    let argv: Vec<String> = match test.split_first()? {
        (&"CMD", rest) if !rest.is_empty() => rest.iter().map(|word| word.to_string()).collect(),
        (&"CMD-SHELL", [script, ..]) => vec!["/bin/sh".into(), "-c".into(), script.to_string()],
        _ => return None, // NONE: the check is switched off
    };
    let number = |key: &str| sources.iter().find_map(|h| h[key].as_u64().filter(|&n| n > 0));
    let time = |key: &str, seconds: u64| number(key).map_or(Duration::from_secs(seconds), Duration::from_nanos);
    Some(Probe {
        argv,
        interval: time("Interval", 30),
        timeout: time("Timeout", 30),
        retries: number("Retries").unwrap_or(3),
        start_period: time("StartPeriod", 0),
        start_interval: time("StartInterval", 5),
    })
}

/// Docker's `[height, width]`, or the usual 24 by 80 when it gives none.
fn console_size(v: &Value) -> (u16, u16) {
    match (v[0].as_u64(), v[1].as_u64()) {
        (Some(h), Some(w)) if h > 0 && w > 0 => (h as u16, w as u16),
        _ => (24, 80),
    }
}

/// Who a container's processes run as: its own setting, else the image's.
fn user_of(c: &Container) -> Option<String> {
    [&c.body["User"], &c.image_config["User"]]
        .iter()
        .find_map(|v| v.as_str().filter(|s| !s.is_empty()).map(String::from))
}

/// Linux capabilities by number.
const CAPABILITIES: [&str; 41] = [
    "CHOWN",
    "DAC_OVERRIDE",
    "DAC_READ_SEARCH",
    "FOWNER",
    "FSETID",
    "KILL",
    "SETGID",
    "SETUID",
    "SETPCAP",
    "LINUX_IMMUTABLE",
    "NET_BIND_SERVICE",
    "NET_BROADCAST",
    "NET_ADMIN",
    "NET_RAW",
    "IPC_LOCK",
    "IPC_OWNER",
    "SYS_MODULE",
    "SYS_RAWIO",
    "SYS_CHROOT",
    "SYS_PTRACE",
    "SYS_PACCT",
    "SYS_ADMIN",
    "SYS_BOOT",
    "SYS_NICE",
    "SYS_RESOURCE",
    "SYS_TIME",
    "SYS_TTY_CONFIG",
    "MKNOD",
    "LEASE",
    "AUDIT_WRITE",
    "AUDIT_CONTROL",
    "SETFCAP",
    "MAC_OVERRIDE",
    "MAC_ADMIN",
    "SYSLOG",
    "WAKE_ALARM",
    "BLOCK_SUSPEND",
    "AUDIT_READ",
    "PERFMON",
    "BPF",
    "CHECKPOINT_RESTORE",
];
/// What a container holds unless told otherwise, the same set as Docker's.
const DEFAULT_CAPABILITIES: [&str; 14] = [
    "CHOWN",
    "DAC_OVERRIDE",
    "FSETID",
    "FOWNER",
    "MKNOD",
    "NET_RAW",
    "SETGID",
    "SETUID",
    "SETFCAP",
    "SETPCAP",
    "NET_BIND_SERVICE",
    "SYS_CHROOT",
    "KILL",
    "AUDIT_WRITE",
];

/// Capabilities beyond the defaults that a container may hold and still
/// share its stack's VM: these act only within its own namespaces (its
/// network, its memory). Any other one (SYS_ADMIN mounts binfmt_misc
/// handlers that run in every container; DAC_READ_SEARCH opens files by
/// handle across mounts; and so on, including ones Linux adds later) gets
/// the container a VM of its own.
const SHAREABLE_EXTRA: [&str; 5] = ["NET_ADMIN", "NET_BROADCAST", "IPC_LOCK", "IPC_OWNER", "LEASE"];

fn shareable() -> u64 {
    DEFAULT_CAPABILITIES
        .iter()
        .chain(SHAREABLE_EXTRA.iter())
        .fold(0u64, |bits, name| bits | 1 << CAPABILITIES.iter().position(|c| c == name).unwrap())
}

/// The size of a container's /dev/shm, as Docker gives it: --shm-size, else
/// 64 MB. None when the container mounts something of its own there.
fn shm_size(body: &Value) -> Option<u64> {
    let host_config = &body["HostConfig"];
    let at_shm = |target: &str| target.trim_end_matches('/') == "/dev/shm";
    let own = host_config["Tmpfs"].as_object().is_some_and(|tmpfs| tmpfs.keys().any(|k| at_shm(k)))
        || host_config["Binds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|bind| bind.split(':').nth(1).is_some_and(at_shm))
        || host_config["Mounts"].as_array().into_iter().flatten().any(|m| m["Target"].as_str().is_some_and(at_shm));
    (!own).then(|| host_config["ShmSize"].as_u64().filter(|size| *size > 0).unwrap_or(64 << 20))
}

/// The /dev a container's VM gives it, for the daemon: None (the VM's
/// whole /dev) for a privileged container, else the devices it asked for
/// (`--device`), each from the VM's /dev to its path in the container.
fn devices_of(host_config: &Value) -> Value {
    if host_config["Privileged"].as_bool() == Some(true) {
        return Value::Null;
    }
    let devices: Vec<Value> = host_config["Devices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| {
            let vm = d["PathOnHost"].as_str()?;
            let root = d["PathInContainer"].as_str().filter(|p| !p.is_empty()).unwrap_or(vm);
            Some(json!({ "vm": vm, "root": root }))
        })
        .collect();
    Value::Array(devices)
}

/// The capabilities a container's processes may hold, as a bit per number:
/// the default set, changed by CapAdd and CapDrop. None for a privileged
/// container, which keeps them all.
fn capabilities(host_config: &Value) -> Result<Option<u64>, String> {
    if host_config["Privileged"].as_bool() == Some(true) {
        return Ok(None);
    }
    let all = (1u64 << CAPABILITIES.len()) - 1;
    let bits = |key: &str| {
        host_config[key].as_array().into_iter().flatten().filter_map(Value::as_str).try_fold(0u64, |bits, name| {
            let upper = name.to_ascii_uppercase();
            let short = upper.strip_prefix("CAP_").unwrap_or(&upper);
            match CAPABILITIES.iter().position(|known| *known == short) {
                Some(number) => Ok(bits | 1 << number),
                None if short == "ALL" => Ok(all),
                None => Err(format!("unknown capability: {name}")),
            }
        })
    };
    let (add, drop) = (bits("CapAdd")?, bits("CapDrop")?);
    let usual = DEFAULT_CAPABILITIES
        .iter()
        .fold(0u64, |bits, name| bits | 1 << CAPABILITIES.iter().position(|c| c == name).unwrap());
    Ok(Some((usual & !drop) | add))
}

fn no_new_privileges(host: &Value) -> bool {
    host["SecurityOpt"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|v| matches!(v.as_str(), Some("no-new-privileges" | "no-new-privileges:true" | "no-new-privileges=true")))
}

fn caps_of(c: &Container) -> Option<u64> {
    capabilities(&c.body["HostConfig"]).unwrap_or(Some(0))
}

fn hostname_of(c: &Container) -> String {
    c.body["Hostname"].as_str().filter(|h| !h.is_empty()).map_or(c.id[..12].to_string(), String::from)
}

/// Its labels, and those that say where it came from:
/// `dev.portal.started-by` (who and the command), `dev.portal.agent`,
/// `dev.portal.agent-session`, `dev.portal.agent-running` (whether that run
/// of the agent is still going: `docker ps --filter
/// label=dev.portal.agent-running=false` lists what agents left behind),
/// `dev.portal.cwd`, `dev.portal.started-at` (when, as in `State.StartedAt`)
/// and `dev.portal.created-by` (who created it, when known). They are not
/// stored with the labels it was created with, which Compose compares.
fn labels(c: &Container) -> serde_json::Map<String, Value> {
    let mut labels = c.body["Labels"].as_object().cloned().unwrap_or_default();
    // Not arm64: it runs with Rosetta.
    if c.arch != "arm64" {
        labels.insert("dev.portal.arch".into(), json!(c.arch));
    }
    if let Some(created) = &c.created_by {
        labels.insert("dev.portal.created-by".into(), json!(created.describe()));
    }
    if let Some(started) = c.started {
        labels.insert("dev.portal.started-at".into(), json!(rfc3339(started)));
    }
    if c.oom_killed {
        labels.insert("dev.portal.oom-killed".into(), json!("true"));
    }
    if let Some(origin) = &c.origin {
        labels.insert("dev.portal.started-by".into(), json!(origin.describe()));
        labels.insert("dev.portal.cwd".into(), json!(origin.cwd));
        if let Some(agent) = &origin.agent {
            labels.insert("dev.portal.agent".into(), json!(agent.name));
            labels.insert("dev.portal.agent-running".into(), json!(origin::alive(agent).to_string()));
            if let Some(session) = &agent.session {
                labels.insert("dev.portal.agent-session".into(), json!(session));
            }
        }
    }
    labels
}

fn inspect(c: &Container) -> Value {
    let (argv, env, cwd) = process_of(c);
    let networks: serde_json::Map<String, Value> = networks_of(c)
        .into_iter()
        .map(|(name, endpoint)| {
            let settings = json!({
                "IPAddress": c.address_on(Some(&name)), "IPPrefixLen": 24, "Gateway": "", "NetworkID": name, "EndpointID": if c.status == Status::Running { &c.id[..] } else { "" },
                "MacAddress": "", "Aliases": endpoint["Aliases"], "DNSNames": endpoint["Aliases"], "Links": null, "IPAMConfig": null,
            });
            (name, settings)
        })
        .collect();
    let zero = "0001-01-01T00:00:00Z".to_string();
    let mut inspected = json!({
        "Id": c.id,
        "Created": rfc3339(c.created),
        "Path": argv.first(),
        "Args": argv.get(1..),
        "State": {
            "Status": state_name(c), "Running": c.status == Status::Running, "Paused": c.paused, "Restarting": false,
            "OOMKilled": c.oom_killed, "Dead": false, "Pid": if c.status == Status::Running { 1 } else { 0 },
            "ExitCode": c.exit_code, "Error": "",
            "StartedAt": c.started.map_or(zero.clone(), rfc3339), "FinishedAt": c.finished.map_or(zero, rfc3339),
        },
        "Image": c.image_id,
        "Name": format!("/{}", c.name),
        "RestartCount": c.restarts,
        "Driver": "portal-vm",
        "Platform": "linux",
        "MountLabel": "", "ProcessLabel": "", "AppArmorProfile": "", "ExecIDs": null,
        // Clients read fields of it without a look whether it is there.
        "HostConfig": if c.body["HostConfig"].is_object() { c.body["HostConfig"].clone() } else { json!({}) },
        "Mounts": mount_list(&c.body),
        "Config": {
            "Hostname": hostname_of(c), "Domainname": "", "User": user_of(c).unwrap_or_default(),
            "AttachStdin": c.body["AttachStdin"].as_bool().unwrap_or(false),
            "AttachStdout": c.body["AttachStdout"].as_bool().unwrap_or(false),
            "AttachStderr": c.body["AttachStderr"].as_bool().unwrap_or(false),
            "Tty": c.body["Tty"].as_bool().unwrap_or(false),
            "OpenStdin": c.body["OpenStdin"].as_bool().unwrap_or(false),
            "StdinOnce": c.body["StdinOnce"].as_bool().unwrap_or(false),
            "Env": env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>(),
            "Cmd": c.body["Cmd"], "Entrypoint": c.body["Entrypoint"], "Image": c.image,
            "WorkingDir": cwd, "Labels": labels(c),
            "ExposedPorts": exposed_ports(&c.body, &c.image_config).into_iter().map(|port| (port, json!({}))).collect::<serde_json::Map<_, _>>(), "Volumes": null, "OnBuild": null,
        },
        "NetworkSettings": {
            "Bridge": "", "SandboxID": c.sandbox, "IPAddress": c.address_on(None), "IPPrefixLen": 24, "Gateway": "", "MacAddress": "",
            "Ports": port_map(c), "Networks": networks,
        },
    });
    if !c.health.is_empty() {
        inspected["State"]["Health"] = json!({ "Status": c.health, "FailingStreak": c.failing, "Log": [] });
    }
    inspected
}

/// A container's mounts as `inspect` and `ps` list them.
fn mount_list(body: &Value) -> Vec<Value> {
    let entry = |source: &str, target: &str, read_only: bool| {
        if source.starts_with('/') {
            json!({ "Type": "bind", "Source": source, "Destination": target, "Mode": "", "RW": !read_only, "Propagation": "rprivate" })
        } else {
            json!({
                "Type": "volume", "Name": source, "Source": volume_dir(source), "Destination": target,
                "Driver": "local", "Mode": "z", "RW": !read_only, "Propagation": "",
            })
        }
    };
    let mut list = Vec::new();
    for bind in body["HostConfig"]["Binds"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        let mut parts = bind.splitn(3, ':');
        if let (Some(source), Some(target)) = (parts.next(), parts.next()) {
            list.push(entry(source, target, parts.next().is_some_and(|options| options.split(',').any(|o| o == "ro"))));
        }
    }
    for mount in body["HostConfig"]["Mounts"].as_array().into_iter().flatten() {
        let (source, target) = (mount["Source"].as_str().unwrap_or(""), mount["Target"].as_str().unwrap_or(""));
        if matches!(mount["Type"].as_str(), Some("bind" | "volume")) && !source.is_empty() {
            list.push(entry(source, target, mount["ReadOnly"].as_bool().unwrap_or(false)));
        }
    }
    list
}

fn summary(c: &Container) -> Value {
    let (argv, _, _) = process_of(c);
    let status = match c.status {
        Status::Created => "Created".to_string(),
        Status::Running if c.paused => format!("Up {} (Paused)", ago(c.started.unwrap_or(c.created))),
        Status::Running if c.sandbox.as_deref().is_some_and(|target| target.contains('@') && asleep(target)) => {
            format!("Up {} (sleeping)", ago(c.started.unwrap_or(c.created)))
        }
        Status::Running if c.health.is_empty() => format!("Up {}", ago(c.started.unwrap_or(c.created))),
        Status::Running => format!(
            "Up {} ({})",
            ago(c.started.unwrap_or(c.created)),
            if c.health == "starting" { "health: starting" } else { &c.health }
        ),
        Status::Exited => format!("Exited ({}) {} ago", c.exit_code, ago(c.finished.unwrap_or(c.created))),
    };
    let ports: Vec<Value> = c
        .ports
        .iter()
        .map(|(port, host)| {
            let (number, kind) = port.split_once('/').unwrap_or((port, "tcp"));
            json!({ "IP": "127.0.0.1", "PrivatePort": number.parse::<u16>().unwrap_or(0), "PublicPort": host, "Type": kind })
        })
        .collect();
    let networks: serde_json::Map<String, Value> = networks_of(c)
        .into_iter()
        .map(|(name, _)| (name.clone(), json!({ "IPAddress": c.address_on(Some(&name)), "NetworkID": name })))
        .collect();
    json!({
        "Id": c.id, "Names": [format!("/{}", c.name)], "Image": c.image, "ImageID": c.image_id,
        "Command": argv.join(" "), "Created": unix_secs(c.created), "State": state_name(c), "Status": status,
        "Ports": ports, "Labels": labels(c),
        "SizeRw": 0, "SizeRootFs": 0,
        "HostConfig": { "NetworkMode": c.body["HostConfig"]["NetworkMode"].as_str().unwrap_or("bridge") },
        "NetworkSettings": { "Networks": networks }, "Mounts": mount_list(&c.body),
    })
}

/// The values given for one key of Docker's `filters`. Clients write them in
/// two ways: `{"label": ["a=b"]}` (docker-py, older ones) and
/// `{"label": {"a=b": true}}` (the docker command).
fn filter_values(filters: &Value, key: &str) -> Vec<String> {
    match &filters[key] {
        Value::Array(a) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
        Value::Object(o) => o.keys().cloned().collect(),
        _ => Vec::new(),
    }
}

/// Refuse filters other than the `known` ones. Ignoring one would show, or
/// delete, things the caller meant to leave out.
fn only_filters(filters: &Value, known: &[&str]) -> Result<(), Fail> {
    match filters.as_object().into_iter().flatten().find(|(key, _)| !known.contains(&key.as_str())) {
        Some((key, _)) => Err((400, format!("the filter '{key}' is not supported here (only {})", known.join(", ")))),
        None => Ok(()),
    }
}

/// Does a container (or other labelled object) pass Docker's `filters`?
/// Each key lists accepted values; all keys must match. One of a key's
/// values is enough, except for labels, where every one must match, and
/// `label!`, where none may.
fn passes(filters: &Value, check: impl Fn(&str, &str) -> bool) -> bool {
    filters.as_object().into_iter().flatten().all(|(key, _)| {
        let values = filter_values(filters, key);
        match key.as_str() {
            "label" => values.iter().all(|v| check(key, v)),
            "label!" => !values.iter().any(|v| check("label", v)),
            _ => values.is_empty() || values.iter().any(|v| check(key, v)),
        }
    })
}

/// A filter that is on or off, as in `dangling=true`.
fn is_true(value: &str) -> bool {
    matches!(value, "1" | "true" | "True" | "TRUE" | "t" | "T")
}

/// Is a port the one a `publish` or `expose` filter names: `80`, `80/udp`
/// or `8000-8080/tcp`?
fn port_matches(number: u16, kind: &str, wanted: &str) -> bool {
    let (range, wanted_kind) = wanted.split_once('/').unwrap_or((wanted, "tcp"));
    let (first, last) = range.split_once('-').unwrap_or((range, range));
    kind == wanted_kind
        && matches!((first.parse::<u16>(), last.parse::<u16>()), (Ok(first), Ok(last)) if (first..=last).contains(&number))
}

/// Docker's name filter: part of the name, or with ^ and $ its start, its
/// end or all of it. Other pattern characters are taken as they are.
fn name_matches(name: &str, pattern: &str) -> bool {
    let (from_start, to_end) = (pattern.starts_with('^'), pattern.ends_with('$'));
    let part = pattern.trim_start_matches('^').trim_end_matches('$').trim_start_matches('/');
    match (from_start, to_end) {
        (true, true) => name == part,
        (true, false) => name.starts_with(part),
        (false, true) => name.ends_with(part),
        (false, false) => name.contains(part),
    }
}

fn label_matches(labels: &Value, wanted: &str) -> bool {
    match wanted.split_once('=') {
        Some((key, value)) => labels[key].as_str() == Some(value),
        None => labels.get(wanted).is_some(),
    }
}

impl Api {
    fn create(&self, query: &HashMap<String, String>, body: Value, origin: Option<Origin>) -> Reply {
        let image = body["Image"].as_str().unwrap_or("").to_string();
        if image.is_empty() {
            return Err((400, "no image specified".into()));
        }
        capabilities(&body["HostConfig"]).map_err(|e| (400, e))?;
        let _creating = self.creating.read().unwrap();
        let (image_id, image_config, arch) = self.image(&image, query.get("platform").map(String::as_str))?;
        wanted_ports(&body, &image_config).map_err(|e| (400, e))?;
        let mut inner = self.inner.lock().unwrap();
        let id = random_hex(32);
        let name = match query.get("name").filter(|n| !n.is_empty()) {
            Some(name) => {
                if let Some(holder) = inner.containers.values().find(|c| &c.name == name) {
                    let message = format!(
                        "Conflict. The container name \"/{name}\" is already in use by container \"{}\". You have to remove (or rename) that container to be able to reuse that name.",
                        holder.id
                    );
                    return Err((409, message));
                }
                name.clone()
            }
            None => format!("portal_{}", &id[..8]),
        };
        let container = Container {
            id: id.clone(),
            name,
            body,
            image,
            image_id,
            image_config,
            arch,
            created: SystemTime::now(),
            started: None,
            finished: None,
            status: Status::Created,
            exit_code: 0,
            oom_killed: false,
            sandbox: None,
            session: None,
            log: {
                std::fs::create_dir_all(container_dir(&id))
                    .map_err(|e| (500, format!("cannot store the container: {e}")))?;
                Log::open(container_dir(&id).join("log"))
            },
            links: Vec::new(),
            ports: Vec::new(),
            gateway: String::new(),
            health: String::new(),
            failing: 0,
            restarts: 0,
            asked_to_stop: false,
            restarting: false,
            paused: false,
            left_running: None,
            created_by: origin.clone(),
            origin,
        };
        container.save();
        emit(&mut inner.events, "create", &container);
        inner.containers.insert(id.clone(), container);
        Ok((201, json!({ "Id": id, "Warnings": [] })))
    }

    /// What a container mounts, from its binds, volumes and tmpfs entries,
    /// as the fields of the request that creates its VM.
    ///
    /// A host folder is shared as it is. A named volume is a disk of its
    /// own (see `volume_disk`). A single host file cannot be shared by
    /// itself, and sharing its folder would expose the files beside it, so
    /// it is hard-linked into a folder of the container's that holds nothing
    /// else, and bound into place inside the guest. As with Docker, the
    /// link follows the file's contents but not a replacement of the file.
    fn mounts(&self, id: &str, body: &Value) -> Result<Mounts, Fail> {
        let mut wanted: Vec<(String, String, bool)> = Vec::new();
        let mut found = Mounts::default();
        for bind in body["HostConfig"]["Binds"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let mut parts = bind.splitn(3, ':');
            let (Some(source), Some(target)) = (parts.next(), parts.next()) else {
                return Err((400, format!("invalid bind: {bind}")));
            };
            let read_only = parts.next().is_some_and(|options| options.split(',').any(|o| o == "ro"));
            wanted.push((source.to_string(), target.to_string(), read_only));
        }
        for mount in body["HostConfig"]["Mounts"].as_array().into_iter().flatten() {
            let (source, target) = (mount["Source"].as_str().unwrap_or(""), mount["Target"].as_str().unwrap_or(""));
            match mount["Type"].as_str() {
                Some("bind" | "volume") if !target.is_empty() => {
                    wanted.push((source.to_string(), target.to_string(), mount["ReadOnly"].as_bool().unwrap_or(false)))
                }
                Some("tmpfs") if !target.is_empty() => found.tmpfs.push(json!(target)),
                other => return Err((400, format!("mount type {other:?} is not supported"))),
            }
        }
        found.tmpfs.extend(body["HostConfig"]["Tmpfs"].as_object().into_iter().flatten().map(|(path, _)| json!(path)));
        let files = container_dir(id).join("files");
        let _ = std::fs::remove_dir_all(&files);
        for (source, target, read_only) in wanted {
            if !source.starts_with('/') {
                let name = if source.is_empty() { random_hex(16) } else { source.clone() };
                if !paths::is_safe_name(&name) {
                    return Err((400, format!("invalid volume name: {name}")));
                }
                let meta_path = volume_dir(&name).join("meta.json");
                let new = !volume_dir(&name).exists();
                let disk = self.volume_disk(&name).map_err(|e| (500, e))?;
                let mut meta: Value = std::fs::read(&meta_path)
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({ "Labels": {} }));
                // Made by mounting it (`docker run -v name:/data`): made by
                // whoever made the container. One that was there already,
                // from before makers were kept, stays made by no one.
                if new && meta.get("CreatedBy").is_none() {
                    meta["CreatedBy"] = self
                        .inner
                        .lock()
                        .unwrap()
                        .containers
                        .get(id)
                        .and_then(|c| c.created_by.as_ref().map(Origin::to_json))
                        .unwrap_or(Value::Null);
                }
                // In use from now: the clean-up rules count unused time
                // from the last start, however short the run.
                meta["LastUsed"] = json!(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()));
                write_json(&meta_path, &meta);
                found.volumes.push(json!({ "disk": disk, "guest": target, "ro": read_only }));
                found.names.push(name);
                continue;
            }
            let host = PathBuf::from(&source);
            if host.is_file() {
                let mode = if read_only { "ro" } else { "rw" };
                let dir = files.join(mode);
                let link = dir.join(found.binds.len().to_string());
                std::fs::create_dir_all(&dir)
                    .and_then(|()| std::fs::hard_link(&host, &link))
                    .map_err(|e| (400, format!("cannot mount the file {}: {e}", host.display())))?;
                let inside = format!("/run/portal-files/{mode}");
                if !found.shares.iter().any(|share| share["guest"] == inside.as_str()) {
                    found.shares.push(json!({ "host": dir, "guest": inside, "ro": read_only }));
                }
                let name = link.file_name().unwrap().to_string_lossy().into_owned();
                found.binds.push(json!({ "source": format!("{inside}/{name}"), "guest": target, "ro": read_only }));
                continue;
            }
            std::fs::create_dir_all(&host).map_err(|e| (500, format!("{}: {e}", host.display())))?;
            let host = std::fs::canonicalize(&host).map_err(|e| (500, format!("{}: {e}", host.display())))?;
            found.shares.push(json!({ "host": host, "guest": target, "ro": read_only }));
        }
        Ok(found)
    }

    /// A named volume's disk, made on first use: a sparse 64 GB ext4 image,
    /// which takes space only as it fills. Volumes are disks rather than
    /// shared Mac folders because programs such as databases set owners and
    /// modes on their data, which a shared folder does not allow.
    ///
    /// The first volume has the image engine format a blank disk; every
    /// later one is an instant copy-on-write clone of that.
    fn volume_disk(&self, name: &str) -> Result<PathBuf, String> {
        let dir = volume_dir(name);
        let disk = dir.join("data.img");
        // Checked under the lock: two containers of one Compose project
        // often ask for the same new volume at the same moment.
        let _one = self.converting.lock().unwrap();
        if disk.exists() {
            return Ok(disk);
        }
        let blank = paths::home().join("oci").join("volume.img");
        if !blank.exists() {
            let id = self.engine_acquire()?;
            let script = "set -e; rm -f /oci/volume.tmp; \
                 mke2fs -q -t ext4 -E lazy_itable_init=1,lazy_journal_init=1 /oci/volume.tmp 64G; \
                 mv /oci/volume.tmp /oci/volume.img";
            let result = engine_sh(&id, script, 120);
            self.engine_release();
            match result {
                Ok((0, _)) if blank.exists() => {}
                Ok((_, output)) => return Err(format!("cannot prepare a volume: {}", output.trim())),
                Err(e) => return Err(format!("cannot prepare a volume: {e}")),
            }
        }
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        daemon::clone_file(&blank, &disk)?;
        Ok(disk)
    }

    /// Start a container on request. One made with `--rm` does not outlive
    /// a start that fails, which also ends the `wait` and `attach` that
    /// `docker run` has open on it.
    fn start(self: &Arc<Self>, key: &str) -> Reply {
        let busy = {
            let mut inner = self.inner.lock().unwrap();
            let id = inner.resolve(key);
            if let Some(id) = &id {
                while inner.busy.contains(id) {
                    inner = self.changed.wait(inner).unwrap();
                }
                inner.busy.push(id.clone());
            }
            if let Some(c) = id.as_ref().and_then(|id| inner.containers.get_mut(id)) {
                c.asked_to_stop = false;
            }
            id
        };
        let result = self.start_once(key);
        if let Some(id) = busy {
            self.inner.lock().unwrap().busy.retain(|other| *other != id);
            self.changed.notify_all();
        }
        if result.is_err() {
            let mut inner = self.inner.lock().unwrap();
            let doomed = inner.resolve(key).filter(|id| {
                let c = &inner.containers[id];
                c.status != Status::Running && c.body["HostConfig"]["AutoRemove"].as_bool() == Some(true)
            });
            if let Some(c) = doomed.and_then(|id| inner.containers.remove(&id)) {
                inner.gone.insert(c.id.clone(), 125);
                emit(&mut inner.events, "destroy", &c);
                forget(&c.id);
            }
            drop(inner);
            self.changed.notify_all();
        }
        result
    }

    fn start_once(self: &Arc<Self>, key: &str) -> Reply {
        if let Some(reply) = self.start_in_stack(key) {
            return reply;
        }
        let (id, body, image_id, image_config, argv, env, cwd, hostname, user, arch, image) = {
            let inner = self.inner.lock().unwrap();
            let id = inner.resolve(key).ok_or(not_found(key))?;
            let c = &inner.containers[&id];
            if c.status == Status::Running {
                return Ok((304, Value::Null));
            }
            let (argv, env, cwd) = process_of(c);
            (
                id,
                c.body.clone(),
                c.image_id.clone(),
                c.image_config.clone(),
                argv,
                env,
                cwd,
                hostname_of(c),
                user_of(c),
                c.arch.clone(),
                c.image.clone(),
            )
        };
        let links = self.take_links(&id)?;
        let release = |api: &Api| api.release_start(&id);
        if argv.is_empty() {
            release(self);
            return Err((400, "no command specified".into()));
        }
        let host_config = &body["HostConfig"];
        let network = host_config["NetworkMode"].as_str() != Some("none");
        // Its own root disk: a clone of the image's on the first start, the
        // same disk with whatever it wrote on every later one.
        let disk = container_dir(&id).join("rootfs.img");
        if !disk.exists() {
            self.rootfs(&image_id, &arch, &image)
                .and_then(|image_disk| daemon::clone_file(&image_disk, &disk))
                .inspect_err(|_| release(self))
                .map_err(|e| (500, e))?;
        }
        let (sandbox, volume_names) = self.boot(&id, &body, &disk, &arch, network, &links, true)?;
        let abandon = |why: String| -> Fail {
            let _ = daemon::handle(&self.daemon, &json!({ "op": "destroy", "id": sandbox }));
            self.inner.lock().unwrap().lose_vm(&sandbox);
            release(self);
            (500, why)
        };
        let _ = client::control(&sandbox, &format!("hostname {hostname}"));
        if let Some(size) = shm_size(&body) {
            client::control(&sandbox, &format!("shm {size}")).map_err(abandon)?;
        }
        let gateway = match network {
            true => client::control_reply(&sandbox, "gateway")
                .map(|g| String::from_utf8_lossy(&g).trim().to_string())
                .unwrap_or_default(),
            false => String::new(),
        };
        // The trunk comes after the NAT device, when there is one.
        let trunk = usize::from(network);
        for (n, link) in links.iter().enumerate() {
            client::control(&sandbox, &format!("vlan eth{trunk} {} {} 255.255.255.0", n + 1, link.address))
                .map_err(abandon)?;
        }

        // Published ports appear on localhost.
        let mut ports = Vec::new();
        for (port, host) in wanted_ports(&body, &image_config).map_err(abandon)? {
            self.publish(&sandbox, "", port, host, &mut ports).map_err(abandon)?;
        }

        self.refresh_hosts_with(Some((&id, &sandbox, &gateway)));
        if host_config["ReadonlyRootfs"].as_bool() == Some(true) {
            client::control(&sandbox, "readonly").map_err(abandon)?;
        }
        // Last of the setup: after it the VM's disks cannot be opened.
        let caps = capabilities(host_config).map_err(abandon)?;
        if caps.is_some() {
            client::control(&sandbox, "confine").map_err(abandon)?;
        }

        // The container's main process.
        let request = proto::ExecRequest {
            argv,
            env,
            cwd: Some(cwd),
            user,
            no_new_privileges: no_new_privileges(host_config),
            tty: (body["Tty"].as_bool() == Some(true)).then(|| console_size(&host_config["ConsoleSize"])),
            caps,
            // It runs on if this daemon goes; the next one attaches to it.
            keep: true,
        };
        let mut session = UnixStream::connect(paths::sandbox_socket(&sandbox)).map_err(|e| abandon(e.to_string()))?;
        let mut hello = Vec::new();
        proto::write_frame(&mut hello, proto::EXEC, &request.encode()).unwrap();
        if body["OpenStdin"].as_bool() != Some(true) {
            proto::write_frame(&mut hello, proto::STDIN, &[]).unwrap();
        }
        session.write_all(&hello).map_err(|e| abandon(e.to_string()))?;
        let reader = session.try_clone().map_err(|e| abandon(e.to_string()))?;

        let log = {
            let mut inner = self.inner.lock().unwrap();
            let Some(c) = inner.containers.get_mut(&id) else {
                return Err(abandon("the container was removed".into()));
            };
            c.status = Status::Running;
            c.exit_code = 0;
            c.oom_killed = false;
            c.started = Some(SystemTime::now());
            c.finished = None;
            c.sandbox = Some(sandbox.clone());
            c.session = Some(session);
            c.ports = ports;
            c.gateway = gateway;
            c.failing = 0;
            c.health = if probe_of(c).is_some() { "starting".into() } else { String::new() };
            // The same log as before: a client may already be attached to it.
            c.log.chunks.lock().unwrap().1 = false;
            c.save();
            let log = c.log.clone();
            let inner = &mut *inner;
            emit(&mut inner.events, "start", &inner.containers[&id]);
            log
        };
        self.changed.notify_all();
        self.refresh_hosts();
        log.compact();
        self.clone().watch_health(id.clone());

        let keeps_data = body["HostConfig"]["AutoRemove"].as_bool() != Some(true) || !volume_names.is_empty();
        self.watch(id, sandbox, reader, log, keeps_data);
        Ok((204, Value::Null))
    }

    /// Boot a container's VM from `disk`, with its folders, files and
    /// volumes in place and nothing run in it yet: the VM's id, and the
    /// names of the volumes it mounts. A volume no running container has is
    /// attached to this VM; one in use comes from the VM that has it. On
    /// failure nothing is left of the start (see `release_start`).
    #[allow(clippy::too_many_arguments)]
    fn boot(
        &self,
        id: &str,
        body: &Value,
        disk: &Path,
        arch: &str,
        network: bool,
        links: &[Link],
        tmpfs: bool,
    ) -> Result<(String, Vec<String>), Fail> {
        let host_config = &body["HostConfig"];
        let cpus = host_config["NanoCpus"].as_u64().filter(|&n| n > 0).map_or(2, |n| n.div_ceil(1_000_000_000));
        let mem_mb = host_config["Memory"].as_u64().filter(|&m| m > 0).map_or(default_memory(), |m| (m >> 20).max(128));
        let mounts = self.mounts(id, body).inspect_err(|_| self.release_start(id))?;
        if let Some(twice) =
            mounts.names.iter().enumerate().find_map(|(n, name)| mounts.names[..n].contains(name).then_some(name))
        {
            self.release_start(id);
            return Err((
                400,
                format!("volume {twice} is mounted at two paths in one container, which Portal does not support"),
            ));
        }
        // A volume is a disk, and a disk is attached to one VM. A volume
        // that no running container has yet goes to this container's VM;
        // one that is in use is passed on by the VM that has it.
        let (mut disks, mut held, mut remotes) = (Vec::new(), Vec::new(), Vec::new());
        {
            let mut inner = self.inner.lock().unwrap();
            // Another container may be starting with one of them right
            // now, or the last one to use it may just have ended: wait
            // until that VM is up and can serve it, or is gone.
            while mounts
                .names
                .iter()
                .any(|name| inner.attached.get(name).is_some_and(|volume| volume.sandbox.is_empty() || volume.closing))
            {
                inner = self.changed.wait(inner).unwrap();
            }
            for (name, spec) in mounts.names.iter().zip(&mounts.volumes) {
                let (target, read_only) = (spec["guest"].as_str().unwrap_or("").to_string(), spec["ro"] == true);
                match inner.attached.get_mut(name) {
                    Some(volume) => {
                        volume.users.push(id.to_string());
                        remotes.push(Remote {
                            sandbox: volume.sandbox.clone(),
                            source: volume.path.clone(),
                            target,
                            read_only,
                        });
                    }
                    None => {
                        inner.attached.insert(
                            name.clone(),
                            Attached {
                                sandbox: String::new(),
                                path: target,
                                users: vec![id.to_string()],
                                closing: false,
                            },
                        );
                        held.push(name.clone());
                        disks.push(spec.clone());
                    }
                }
            }
        }
        let created = daemon::handle(
            &self.daemon,
            &json!({
                "op": "create", "image": "minimal", "pool": false, "elastic_memory": true, "keep": true,
                "net": if network { "nat" } else { "none" }, "cpus": cpus, "mem_mb": mem_mb,
                "rosetta": arch == "amd64",
                // Its Docker networks over one trunk, VLAN n for the n-th (see
                // `switch`): it can join more while it runs.
                "boot_disk": disk, "l2": if links.is_empty() { vec![] } else { vec![crate::switch::trunk(&links.iter().map(|link| link.segment.clone()).collect::<Vec<_>>())] },
                "mounts": mounts.shares, "volumes": disks, "binds": mounts.binds, "tmpfs": if tmpfs { &mounts.tmpfs[..] } else { &[] },
                // Docker's /dev: the usual devices and those it asked for; a
                // privileged container sees them all.
                "devices": devices_of(host_config),
            }),
        )
        .inspect_err(|_| self.release_start(id))
        .map_err(|e| (500, format!("cannot start the container's VM: {e}")))?;
        let sandbox = created["id"].as_str().unwrap_or("").to_string();
        let abandon = |why: String| -> Fail {
            let _ = daemon::handle(&self.daemon, &json!({ "op": "destroy", "id": sandbox }));
            self.inner.lock().unwrap().lose_vm(&sandbox);
            self.release_start(id);
            (500, why)
        };
        if !held.is_empty() {
            // The guest mounted its disks before it reported ready.
            let mut inner = self.inner.lock().unwrap();
            for name in &held {
                if let Some(volume) = inner.attached.get_mut(name) {
                    volume.sandbox = sandbox.clone();
                }
            }
            inner.save_volumes();
            drop(inner);
            self.changed.notify_all();
        }
        for remote in &remotes {
            remote_volume(remote, &sandbox).map_err(abandon)?;
        }
        Ok((sandbox, mounts.names))
    }

    /// A start that did not get as far as running: its network places and
    /// volumes go.
    fn release_start(&self, id: &str) {
        let idle = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(c) = inner.containers.get_mut(id) {
                c.links.clear();
            }
            inner.leave_volumes(id)
        };
        self.changed.notify_all();
        self.retire(idle);
    }

    /// Start a container of a Compose stack in the VM the stack shares,
    /// booting that VM first if none runs. None: the container gets a VM of
    /// its own instead (see `stack_of` and `Pod`).
    fn start_in_stack(self: &Arc<Self>, key: &str) -> Option<Reply> {
        let (id, project) = {
            let mut inner = self.inner.lock().unwrap();
            let id = inner.resolve(key)?;
            // Its last run's cell must be gone before the next one starts.
            while inner.closing.contains(&id) {
                inner = self.changed.wait(inner).unwrap();
            }
            let c = &inner.containers[&id];
            if c.status == Status::Running {
                return Some(Ok((304, Value::Null)));
            }
            (id.clone(), stack_of(c)?)
        };
        let links = match self.take_links(&id) {
            Ok(links) => links,
            Err(e) => return Some(Err(e)),
        };
        let release = |api: &Api| {
            let idle = {
                let mut inner = api.inner.lock().unwrap();
                if let Some(c) = inner.containers.get_mut(&id) {
                    c.links.clear();
                }
                inner.leave_volumes(&id)
            };
            api.changed.notify_all();
            api.retire(idle);
        };
        let body = self.inner.lock().unwrap().containers.get(&id).map(|c| c.body.clone())?;
        let mounts = match self.mounts(&id, &body) {
            Ok(mounts) => mounts,
            Err(e) => {
                release(self);
                return Some(Err(e));
            }
        };
        let folders: Vec<PathBuf> = mounts
            .shares
            .iter()
            .filter(|share| !share["guest"].as_str().unwrap_or("").starts_with("/run/portal-files/"))
            .filter_map(|share| share["host"].as_str().map(PathBuf::from))
            .collect();
        let segments: Vec<String> = links.iter().map(|link| link.segment.clone()).collect();
        let joined = match self.join_stack(&project, &id, &segments, &folders) {
            Ok(Some(joined)) => joined,
            Ok(None) => {
                release(self);
                return None;
            }
            Err(e) => {
                release(self);
                return Some(Err(e));
            }
        };
        let target = format!("{}@{}", joined.vm, &id[..12]);
        let mut ports = Vec::new();
        let started = self.start_cell(&id, &project, &joined, &links, &mounts, &body, &mut ports);
        if started.is_err() {
            self.close_cell(&id, &target, &ports, false);
        }
        Some(started)
    }

    /// A place in the project's VM: the one that runs, or one booted now.
    /// None when the running one lacks a network or folder this container
    /// needs.
    fn join_stack(
        &self,
        project: &str,
        id: &str,
        segments: &[String],
        folders: &[PathBuf],
    ) -> Result<Option<Joined>, Fail> {
        loop {
            {
                let mut inner = self.inner.lock().unwrap();
                while inner.pods.get(project).is_some_and(|pod| pod.vm.is_empty()) {
                    inner = self.changed.wait(inner).unwrap();
                }
                if let Some(pod) = inner.pods.get_mut(project) {
                    let fits = segments.iter().all(|s| pod.segments.contains(s))
                        && folders.iter().all(|f| pod.shares.contains(f));
                    let index = (1..=250u32).find(|n| !pod.cells.iter().any(|(_, m)| m == n));
                    let (true, Some(index)) = (fits, index) else {
                        eprintln!(
                            "[docker] {}: a VM of its own; the {project} stack's VM lacks a network or folder it needs",
                            &id[..12]
                        );
                        return Ok(None);
                    };
                    pod.cells.push((id.to_string(), index));
                    pod.last_used = Instant::now();
                    let joined = Joined {
                        vm: pod.vm.clone(),
                        index,
                        segments: pod.segments.clone(),
                        shares: pod.shares.clone(),
                    };
                    inner.save_pods();
                    return Ok(Some(joined));
                }
            }
            let _booting = self.pod_boot.lock().unwrap();
            if self.inner.lock().unwrap().pods.contains_key(project) {
                continue;
            }
            // Every network and folder the project's containers name, and
            // room for all of them.
            let members: Vec<(Vec<String>, Value)> = {
                let inner = self.inner.lock().unwrap();
                inner
                    .containers
                    .values()
                    .filter(|c| c.body["Labels"]["com.docker.compose.project"] == project && stack_of(c).is_some())
                    .map(|c| {
                        (
                            networks_of(c).keys().filter(|n| *n != "none" && *n != "host").cloned().collect(),
                            c.body.clone(),
                        )
                    })
                    .collect()
            };
            let mut all_segments: Vec<String> = segments.to_vec();
            let mut shares: Vec<PathBuf> = folders.to_vec();
            for (names, body) in &members {
                for name in names {
                    if let Some(segment) = self.network(name).and_then(|n| n["Id"].as_str().map(String::from))
                        && !all_segments.contains(&segment)
                    {
                        all_segments.push(segment);
                    }
                }
                for folder in bind_dirs(body) {
                    if !shares.contains(&folder) {
                        shares.push(folder);
                    }
                }
            }
            let (memory_mb, memory_source) = stack_ceiling(project, members.iter().map(|(_, body)| body));
            let cpus = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 8);
            let dir = stack_dir(project);
            std::fs::create_dir_all(&dir).map_err(|e| (500, format!("{}: {e}", dir.display())))?;
            let mut folders_in_vm = vec![json!({ "host": dir, "guest": STACK_IN_VM })];
            folders_in_vm.extend(
                shares
                    .iter()
                    .enumerate()
                    .map(|(n, host)| json!({ "host": host, "guest": format!("/run/portal-share/{n}") })),
            );
            self.inner.lock().unwrap().pods.insert(
                project.to_string(),
                Pod {
                    vm: String::new(),
                    segments: all_segments.clone(),
                    shares: shares.clone(),
                    cells: vec![(id.to_string(), 1)],
                    last_used: Instant::now(),
                    hosts_stale: false,
                    memory_mb,
                    memory_source: memory_source.to_string(),
                },
            );
            eprintln!(
                "[docker] {project}: starting the stack's VM ({} networks, {} folders, up to {memory_mb} MB: {memory_source})",
                all_segments.len(),
                shares.len()
            );
            let created = daemon::handle(
                &self.daemon,
                &json!({
                    "op": "create", "image": "minimal", "pool": false, "elastic_memory": true, "keep": true,
                    "net": "nat", "cpus": cpus, "mem_mb": memory_mb, "mounts": folders_in_vm,
                    // Any of its containers may be amd64, now or later.
                    "rosetta": crate::vm::rosetta().is_ok(),
                    // All its networks on one device: a VM can have only a few.
                    "l2": if all_segments.is_empty() { vec![] } else { vec![crate::switch::trunk(&all_segments)] },
                }),
            );
            let mut inner = self.inner.lock().unwrap();
            let outcome = match created.as_ref().map(|reply| reply["id"].as_str().unwrap_or("").to_string()) {
                Ok(vm) if !vm.is_empty() => {
                    if let Some(pod) = inner.pods.get_mut(project) {
                        pod.vm = vm.clone();
                    }
                    inner.save_pods();
                    Ok(Some(Joined { vm, index: 1, segments: all_segments, shares }))
                }
                _ => {
                    inner.pods.remove(project);
                    Err((500, format!("cannot start the stack's VM: {}", created.err().unwrap_or_default())))
                }
            };
            drop(inner);
            self.changed.notify_all();
            return outcome;
        }
    }

    /// The rest of `start_in_stack`: the container's cell, then its main
    /// process. Published ports go into `ports` as they are made.
    #[allow(clippy::too_many_arguments)]
    fn start_cell(
        self: &Arc<Self>,
        id: &str,
        project: &str,
        pod: &Joined,
        links: &[Link],
        mounts: &Mounts,
        body: &Value,
        ports: &mut Vec<(String, u16)>,
    ) -> Reply {
        let (image_id, image_config, argv, env, cwd, hostname, user, caps, arch, image) = {
            let inner = self.inner.lock().unwrap();
            let c = inner.containers.get(id).ok_or(not_found(id))?;
            let (argv, env, cwd) = process_of(c);
            (
                c.image_id.clone(),
                c.image_config.clone(),
                argv,
                env,
                cwd,
                hostname_of(c),
                user_of(c),
                caps_of(c),
                c.arch.clone(),
                c.image.clone(),
            )
        };
        if argv.is_empty() {
            return Err((400, "no command specified".into()));
        }
        let host_config = &body["HostConfig"];
        let (cell, vm) = (&id[..12], pod.vm.as_str());
        let target = format!("{vm}@{cell}");
        // The VM reaches the Mac's files through the stack's folder, where
        // each gets a second name.
        let dir = stack_dir(project);
        let link_in = |from: &Path, name: &str| -> Result<String, Fail> {
            let to = dir.join(name);
            let _ = std::fs::remove_file(&to);
            std::fs::hard_link(from, &to).map_err(|e| (500, format!("{}: {e}", from.display())))?;
            Ok(format!("{STACK_IN_VM}/{name}"))
        };
        let plain = |path: &str| !path.contains(['\t', '\n']);
        // Its own root disk, as with a VM of its own.
        let disk = container_dir(id).join("rootfs.img");
        if !disk.exists() {
            self.rootfs(&image_id, &arch, &image)
                .and_then(|image_disk| daemon::clone_file(&image_disk, &disk))
                .map_err(|e| (500, e))?;
        }
        if !plain(&hostname) {
            return Err((400, "invalid host name".into()));
        }
        let mut plan = format!(
            "cell-start\t{cell}\ndisk\t{}\nindex\t{}\nhostname\t{hostname}\n",
            link_in(&disk, &format!("{cell}.img"))?,
            pod.index
        );
        if let Some(size) = shm_size(body) {
            plan += &format!("shm\t{size}\n");
        }
        for link in links {
            let device = pod
                .segments
                .iter()
                .position(|segment| *segment == link.segment)
                .ok_or((500, format!("the stack's VM is not on {}", link.network)))?;
            // VLAN n on the trunk, eth1 (see `switch`).
            plan += &format!("net\teth1.{}\t{}\n", device + 1, link.address);
        }

        // Volumes. One that no VM has yet is mounted in this one, from its
        // disk; one this VM has is shared with it; one another VM has comes
        // from there (see `Attached`).
        if let Some(twice) =
            mounts.names.iter().enumerate().find_map(|(n, name)| mounts.names[..n].contains(name).then_some(name))
        {
            return Err((
                400,
                format!("volume {twice} is mounted at two paths in one container, which Portal does not support"),
            ));
        }
        let (mut fresh, mut remotes) = (Vec::new(), Vec::new());
        {
            let mut inner = self.inner.lock().unwrap();
            while mounts
                .names
                .iter()
                .any(|name| inner.attached.get(name).is_some_and(|volume| volume.sandbox.is_empty() || volume.closing))
            {
                inner = self.changed.wait(inner).unwrap();
            }
            for (n, (name, spec)) in mounts.names.iter().zip(&mounts.volumes).enumerate() {
                let (target, read_only) = (spec["guest"].as_str().unwrap_or(""), spec["ro"] == true);
                if !plain(target) {
                    return Err((400, format!("invalid mount path: {target}")));
                }
                let mode = if read_only { "ro" } else { "rw" };
                let source = match inner.attached.get_mut(name) {
                    Some(volume) if volume.sandbox == vm => {
                        volume.users.push(id.to_string());
                        volume.path.clone()
                    }
                    Some(volume) => {
                        volume.users.push(id.to_string());
                        let at = format!("/run/cells/{cell}/vol/{n}");
                        remotes.push(Remote {
                            sandbox: volume.sandbox.clone(),
                            source: volume.path.clone(),
                            target: at.clone(),
                            read_only,
                        });
                        at
                    }
                    None => {
                        let at = format!("/run/portal-vol/{name}");
                        inner.attached.insert(
                            name.clone(),
                            Attached {
                                sandbox: String::new(),
                                path: at.clone(),
                                users: vec![id.to_string()],
                                closing: false,
                            },
                        );
                        fresh.push((name.clone(), PathBuf::from(spec["disk"].as_str().unwrap_or(""))));
                        at
                    }
                };
                plan += &format!("volume\t{source}\t{target}\t{mode}\n");
            }
        }
        for (name, disk) in &fresh {
            let attached = link_in(disk, &format!("vol-{name}.img")).and_then(|file| {
                client::control(vm, &format!("volume-attach\n{file}\n/run/portal-vol/{name}")).map_err(|e| (500, e))
            });
            let mut inner = self.inner.lock().unwrap();
            if let (Ok(()), Some(volume)) = (&attached, inner.attached.get_mut(name)) {
                volume.sandbox = vm.to_string();
            }
            inner.save_volumes();
            drop(inner);
            self.changed.notify_all();
            attached?;
        }
        for remote in &remotes {
            remote_volume(remote, vm).map_err(|e| (500, e))?;
        }
        // Mac folders, through the VM's shares of them; single files and
        // memory-backed folders.
        for share in &mounts.shares {
            let (host, guest) = (share["host"].as_str().unwrap_or(""), share["guest"].as_str().unwrap_or(""));
            if guest.starts_with("/run/portal-files/") {
                continue;
            }
            let n = pod
                .shares
                .iter()
                .position(|folder| folder.as_os_str() == host)
                .ok_or((500, format!("the stack's VM does not have {host}")))?;
            let mode = if share["ro"] == true { "ro" } else { "rw" };
            if !plain(guest) {
                return Err((400, format!("invalid mount path: {guest}")));
            }
            plan += &format!("bind\t/run/portal-share/{n}\t{guest}\t{mode}\n");
        }
        for bind in &mounts.binds {
            let (source, guest) = (bind["source"].as_str().unwrap_or(""), bind["guest"].as_str().unwrap_or(""));
            let Some(file) = source.strip_prefix("/run/portal-files/") else { continue };
            let mode = if bind["ro"] == true { "ro" } else { "rw" };
            if !plain(guest) {
                return Err((400, format!("invalid mount path: {guest}")));
            }
            let in_vm =
                link_in(&container_dir(id).join("files").join(file), &format!("{cell}-{}", file.replace('/', "-")))?;
            plan += &format!("bind\t{in_vm}\t{guest}\t{mode}\n");
        }
        for path in mounts.tmpfs.iter().filter_map(Value::as_str) {
            if !plain(path) {
                return Err((400, format!("invalid mount path: {path}")));
            }
            plan += &format!("tmpfs\t{path}\n");
        }
        if host_config["ReadonlyRootfs"].as_bool() == Some(true) {
            plan += "readonly\n";
        }
        if let Some(bytes) = host_config["Memory"].as_u64().filter(|&m| m > 0) {
            plan += &format!("memory\t{bytes}\n");
        }
        if let Some(nanos) = host_config["NanoCpus"].as_u64().filter(|&n| n > 0) {
            plan += &format!("cpus\t{}\n", nanos / 1_000_000);
        }
        client::control(vm, &plan).map_err(|e| (500, e))?;
        let gateway = client::control_reply(vm, "gateway")
            .map(|g| String::from_utf8_lossy(&g).trim().to_string())
            .unwrap_or_default();

        // Published ports appear on localhost.
        for (port, host) in wanted_ports(body, &image_config).map_err(|e| (400, e))? {
            self.publish(vm, &format!("@{cell}/"), port, host, ports).map_err(|e| (500, e))?;
        }
        self.refresh_hosts_with(Some((id, &target, &gateway)));

        // The container's main process.
        let request = proto::ExecRequest {
            argv,
            env,
            cwd: Some(cwd),
            user,
            no_new_privileges: no_new_privileges(host_config),
            tty: (body["Tty"].as_bool() == Some(true)).then(|| console_size(&host_config["ConsoleSize"])),
            caps,
            keep: true,
        };
        let mut session = client::connect(&target).map_err(|e| (500, e))?;
        let mut hello = Vec::new();
        proto::write_frame(&mut hello, proto::EXEC, &request.encode()).unwrap();
        if body["OpenStdin"].as_bool() != Some(true) {
            proto::write_frame(&mut hello, proto::STDIN, &[]).unwrap();
        }
        session.write_all(&hello).map_err(|e| (500, e.to_string()))?;
        let reader = session.try_clone().map_err(|e| (500, e.to_string()))?;
        let log = {
            let mut inner = self.inner.lock().unwrap();
            let c = inner.containers.get_mut(id).ok_or((500, "the container was removed".to_string()))?;
            c.status = Status::Running;
            c.exit_code = 0;
            c.oom_killed = false;
            c.started = Some(SystemTime::now());
            c.finished = None;
            c.sandbox = Some(target.clone());
            c.session = Some(session);
            c.ports = std::mem::take(ports);
            c.gateway = gateway;
            c.failing = 0;
            c.health = if probe_of(c).is_some() { "starting".into() } else { String::new() };
            c.log.chunks.lock().unwrap().1 = false;
            c.save();
            let log = c.log.clone();
            let inner = &mut *inner;
            emit(&mut inner.events, "start", &inner.containers[id]);
            log
        };
        self.changed.notify_all();
        self.refresh_hosts();
        log.compact();
        self.clone().watch_health(id.to_string());
        let keeps_data = body["HostConfig"]["AutoRemove"].as_bool() != Some(true) || !mounts.names.is_empty();
        self.watch(id.to_string(), target, reader, log, keeps_data);
        Ok((204, Value::Null))
    }

    /// Publish a container's port on localhost, on `host` or any free port,
    /// and note it in `ports`. `inside` is the container's cell in a stack's
    /// VM (`@<cell>/`), or empty.
    fn publish(
        &self,
        vm: &str,
        inside: &str,
        port: String,
        host: Option<u16>,
        ports: &mut Vec<(String, u16)>,
    ) -> Result<(), String> {
        let (number, kind) = port.split_once('/').unwrap_or((&port, "tcp"));
        let host = match host {
            Some(host) => host,
            None => match kind {
                "udp" => std::net::UdpSocket::bind("127.0.0.1:0").and_then(|s| s.local_addr()),
                _ => std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()),
            }
            .map_err(|e| e.to_string())?
            .port(),
        };
        let guest = format!("{inside}{kind}:127.0.0.1:{number}");
        daemon::handle(
            &self.daemon,
            &json!({ "op": "forward", "id": vm, "host": published_at(&port, host), "guest": guest }),
        )
        .map_err(|e| format!("cannot publish port {host}: {e}"))?;
        ports.push((port, host));
        Ok(())
    }

    /// A container's cell is done with, or never got going: end what runs
    /// in it, give back its ports, addresses and volumes. The VM goes when
    /// nothing needs it any more.
    fn close_cell(&self, id: &str, target: &str, ports: &[(String, u16)], vm_gone: bool) {
        let Some((vm, cell)) = target.split_once('@') else { return };
        if !vm_gone {
            let _ = client::control(vm, &format!("cell-stop {cell}"));
            for (port, host) in ports {
                let _ = daemon::handle(
                    &self.daemon,
                    &json!({ "op": "unforward", "id": vm, "host": published_at(port, *host) }),
                );
            }
        }
        let (destroy, idle) = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(c) = inner.containers.get_mut(id) {
                c.links.clear();
            }
            let project = inner.pods.iter().find(|(_, pod)| pod.vm == vm).map(|(project, _)| project.clone());
            // Its links in the stack's folder, before the stack may go with
            // its folder.
            if let Some(project) = &project {
                for entry in std::fs::read_dir(stack_dir(project)).into_iter().flatten().flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name == format!("{cell}.img") || name.starts_with(&format!("{cell}-")) {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
            if vm_gone {
                inner.lose_vm(vm);
            }
            let unneeded = inner.leave_pod(id, vm);
            let idle = inner.leave_volumes(id);
            inner.closing.retain(|other| other != id);
            // A VM with volumes is destroyed by `retire`, once they are written out.
            (unneeded && !vm_gone && !idle.iter().any(|(sandbox, _)| sandbox == vm), idle)
        };
        self.changed.notify_all();
        if destroy {
            let _ = daemon::handle(&self.daemon, &json!({ "op": "destroy", "id": vm }));
            self.inner.lock().unwrap().lose_vm(vm);
            self.changed.notify_all();
        }
        self.retire(idle);
    }

    /// Someone uses a container through Docker: its stack stays awake.
    fn touch(&self, key: &str) {
        let mut inner = self.inner.lock().unwrap();
        let Some(vm) = inner.resolve(key).and_then(|id| inner.containers.get(&id)?.sandbox.clone()) else { return };
        if let Some(pod) = inner.pods.values_mut().find(|pod| pod.vm == client::vm_of(&vm)) {
            pod.last_used = Instant::now();
        }
    }

    /// Put a stack's VM to sleep: it stops, using no CPU, and gives back
    /// the memory it does not use. It wakes by itself for the next request
    /// to a published port, or anything done to its containers.
    fn sleep_stack(&self, project: &str) -> Result<(), String> {
        let vm = self
            .inner
            .lock()
            .unwrap()
            .pods
            .get(project)
            .map(|pod| pod.vm.clone())
            .filter(|vm| !vm.is_empty())
            .ok_or(format!("no stack {project} runs"))?;
        if asleep(&vm) {
            return Ok(());
        }
        client::control(&vm, "trim")?;
        // The memory manager asks for less on its next round; the Mac takes
        // the memory back once the balloon has it.
        std::thread::sleep(Duration::from_millis(1500));
        daemon::handle(&self.daemon, &json!({ "op": "sleep", "id": vm }))?;
        eprintln!("[docker] {project}: asleep");
        {
            let inner = &mut *self.inner.lock().unwrap();
            let ids: Vec<String> = inner
                .pods
                .get(project)
                .map(|pod| pod.cells.iter().map(|(id, _)| id.clone()).collect())
                .unwrap_or_default();
            for id in ids {
                if let Some(c) = inner.containers.get(&id) {
                    emit(&mut inner.events, "sleep", c);
                }
            }
        }
        self.changed.notify_all();
        Ok(())
    }

    /// Give the Mac back the disk space VMs freed: a deleted file, image or
    /// build layer keeps its blocks in the disk's file until the VM says
    /// they are free. Sleeping VMs are left be (they trimmed going to sleep).
    fn discard_all(&self) {
        let Ok(list) = daemon::handle(&self.daemon, &json!({ "op": "list" })) else { return };
        let running: Vec<String> = list["sandboxes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s["state"] == "running")
            .filter_map(|s| s["id"].as_str().map(String::from))
            .filter(|id| !asleep(id))
            .collect();
        let mut freed = 0u64;
        for id in running {
            if let Ok(answer) = client::control_reply(&id, "discard") {
                freed += String::from_utf8_lossy(&answer).trim().parse::<u64>().unwrap_or(0);
            }
        }
        if freed >= 64 << 20 {
            eprintln!("[docker] disks trimmed: up to {} MB back to the Mac", freed >> 20);
        }
    }

    /// `docker start`, `docker compose up`: whoever starts it is now who it
    /// is running for.
    fn started_by(&self, key: &str, origin: Option<Origin>) {
        let Some(origin) = origin else { return };
        let mut inner = self.inner.lock().unwrap();
        let Some(id) = inner.resolve(key) else { return };
        if let Some(c) = inner.containers.get_mut(&id)
            && c.origin.as_ref() != Some(&origin)
        {
            c.origin = Some(origin);
            c.save();
        }
    }

    fn wake_stack(&self, project: &str) -> Result<(), String> {
        let vm = self
            .inner
            .lock()
            .unwrap()
            .pods
            .get(project)
            .map(|pod| pod.vm.clone())
            .filter(|vm| !vm.is_empty())
            .ok_or(format!("no stack {project} runs"))?;
        daemon::handle(&self.daemon, &json!({ "op": "wake", "id": vm })).map(drop)
    }

    /// Portal's settings (see `settings`), with what they fall back on:
    /// `DefaultStackMemoryMB`, Portal's own, and `MacMemoryMB`, the most.
    fn settings_view(&self) -> Value {
        let mut view = settings();
        view["DefaultStackMemoryMB"] = json!(STACK_MEMORY_MB);
        view["MacMemoryMB"] = json!(mac_memory_mb());
        view
    }

    /// `PUT /portal/settings` and `/portal/stacks/<project>/settings`: the
    /// fields given change, a null one goes back to its default. Only
    /// `StackMemoryMB`, and a stack's `MemoryMB`, so far. A stack's VM
    /// keeps its ceiling until it starts again.
    fn change_settings(&self, project: Option<&str>, body: &Value) -> Reply {
        let key = if project.is_some() { "MemoryMB" } else { "StackMemoryMB" };
        let value = &body[key];
        let mb = match value {
            Value::Null => None,
            v => Some(
                v.as_u64()
                    .filter(|mb| (512..=mac_memory_mb()).contains(mb))
                    .ok_or((400, format!("{key}: a number of MB from 512 to {}", mac_memory_mb())))?,
            ),
        };
        static SAVING: Mutex<()> = Mutex::new(());
        let _saving = SAVING.lock().unwrap();
        let mut saved = settings();
        let place = match project {
            Some(project) => {
                if !saved["Stacks"].is_object() {
                    saved["Stacks"] = json!({});
                }
                let stacks = saved["Stacks"].as_object_mut().unwrap();
                stacks.entry(project.to_string()).or_insert_with(|| json!({}))
            }
            None => &mut saved,
        };
        match mb {
            Some(mb) => place[key] = json!(mb),
            None => drop(place.as_object_mut().and_then(|o| o.remove(key))),
        }
        if let Some(stacks) = saved["Stacks"].as_object_mut() {
            stacks.retain(|_, stack| stack.as_object().is_some_and(|o| !o.is_empty()));
        }
        write_json(&paths::home().join("settings.json"), &saved);
        Ok((200, self.settings_view()))
    }

    /// Stop the containers in a stack's VM, so that it goes, and start them
    /// again in the order they started before: a new VM, with what the
    /// settings say now (its memory ceiling).
    fn restart_stack(self: &Arc<Self>, project: &str) -> Result<(), Fail> {
        let mut members: Vec<(Option<SystemTime>, String)> = {
            let inner = self.inner.lock().unwrap();
            let pod = inner
                .pods
                .get(project)
                .filter(|pod| !pod.vm.is_empty())
                .ok_or((404, format!("no stack {project} runs")))?;
            pod.cells.iter().filter_map(|(id, _)| inner.containers.get(id)).map(|c| (c.started, c.id.clone())).collect()
        };
        members.sort();
        std::thread::scope(|scope| {
            for (_, id) in &members {
                scope.spawn(|| self.stop_to_restart(id, &HashMap::new()));
            }
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut inner = self.inner.lock().unwrap();
        while inner.pods.contains_key(project) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err((500, format!("the {project} stack's VM did not stop")));
            }
            inner = self.changed.wait_timeout(inner, left).unwrap().0;
        }
        drop(inner);
        for (_, id) in &members {
            self.start(id)?;
        }
        Ok(())
    }

    /// The stacks, for the app: project, VM, asleep, seconds idle, and who
    /// started it (as for the member started last; see `labels`).
    fn stacks(&self) -> Value {
        let pods: Vec<(String, String, Instant, Option<Origin>)> = {
            let inner = self.inner.lock().unwrap();
            inner
                .pods
                .iter()
                .filter(|(_, pod)| !pod.vm.is_empty())
                .map(|(project, pod)| {
                    let latest = pod
                        .cells
                        .iter()
                        .filter_map(|(id, _)| inner.containers.get(id))
                        .filter(|c| c.origin.is_some())
                        .max_by_key(|c| c.started);
                    (project.clone(), pod.vm.clone(), pod.last_used, latest.and_then(|c| c.origin.clone()))
                })
                .collect()
        };
        let rows: Vec<Value> = pods
            .into_iter()
            .map(|(project, vm, used, origin)| {
                let traffic = daemon::handle(&self.daemon, &json!({ "op": "idle", "id": vm })).ok().and_then(|r| r["seconds"].as_u64()).unwrap_or(0);
                let agent_running = origin.as_ref().and_then(|o| o.agent.as_ref()).map(origin::alive);
                json!({
                    "Project": project, "Vm": vm, "Asleep": asleep(&vm), "IdleSeconds": traffic.min(used.elapsed().as_secs()),
                    "StartedBy": origin.as_ref().map(Origin::describe), "Origin": origin.as_ref().map(Origin::to_json), "AgentRunning": agent_running,
                })
            })
            .collect();
        json!(rows)
    }

    /// Stacks nobody uses go to sleep: those that publish ports, after
    /// `PORTAL_SLEEP_MINUTES` (10; 0 never) without traffic on them or use
    /// through Docker. A stack with the label `dev.portal.sleep=never` on
    /// any of its services stays awake. One that woke gets the /etc/hosts
    /// it missed.
    fn watch_sleep(self: Arc<Self>) {
        std::thread::spawn(move || {
            let mut round = 0u64;
            loop {
                std::thread::sleep(Duration::from_secs(5));
                round += 1;
                let stale = {
                    let mut inner = self.inner.lock().unwrap();
                    let mut stale = false;
                    for pod in inner.pods.values_mut().filter(|pod| pod.hosts_stale && !asleep(&pod.vm)) {
                        pod.hosts_stale = false;
                        stale = true;
                    }
                    stale
                };
                if stale {
                    self.refresh_hosts();
                }
                // Every 10 minutes, the disk space freed meanwhile goes back.
                if round.is_multiple_of(120) {
                    let api = self.clone();
                    std::thread::spawn(move || api.discard_all());
                }
                let minutes =
                    std::env::var("PORTAL_SLEEP_MINUTES").ok().and_then(|m| m.parse::<u64>().ok()).unwrap_or(10);
                if minutes == 0 || !round.is_multiple_of(6) {
                    continue;
                }
                let limit = Duration::from_secs(minutes * 60);
                let candidates: Vec<(String, String)> = {
                    let inner = self.inner.lock().unwrap();
                    inner
                        .pods
                        .iter()
                        .filter(|(_, pod)| {
                            !pod.vm.is_empty()
                                && !pod.cells.is_empty()
                                && pod.last_used.elapsed() >= limit
                                && !asleep(&pod.vm)
                        })
                        .filter(|(_, pod)| {
                            let members = || pod.cells.iter().filter_map(|(id, _)| inner.containers.get(id));
                            members().any(|c| !c.ports.is_empty())
                                && !members().any(|c| {
                                    c.body["Labels"]["dev.portal.sleep"] == "never"
                                        || c.paused
                                        || c.status != Status::Running
                                })
                        })
                        .map(|(project, pod)| (project.clone(), pod.vm.clone()))
                        .collect()
                };
                for (project, vm) in candidates {
                    let idle = daemon::handle(&self.daemon, &json!({ "op": "idle", "id": vm }))
                        .ok()
                        .and_then(|r| r["seconds"].as_u64());
                    if idle.is_some_and(|secs| secs >= limit.as_secs())
                        && let Err(e) = self.sleep_stack(&project)
                    {
                        eprintln!("[docker] {project}: cannot sleep: {e}");
                    }
                }
            }
        });
    }

    /// A container's place on each Docker network it names: an address on
    /// that network's private segment, reserved in its `links` at once so a
    /// concurrent start picks another.
    fn take_links(&self, id: &str) -> Result<Vec<Link>, Fail> {
        let wanted: Vec<(String, Vec<String>)> = {
            let inner = self.inner.lock().unwrap();
            networks_of(&inner.containers[id])
                .into_iter()
                .filter(|(name, _)| name != "none" && name != "host")
                .map(|(name, endpoint)| {
                    let aliases = endpoint["Aliases"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|a| a.as_str().map(String::from))
                        .collect();
                    (name, aliases)
                })
                .collect()
        };
        let mut links: Vec<Link> = Vec::new();
        for (name, aliases) in wanted {
            let Some(network) = self.network(&name) else { continue };
            let segment = network["Id"].as_str().unwrap_or("bridge").to_string();
            if links.iter().any(|link| link.segment == segment) {
                continue;
            }
            match self.reserve_link(id, &network, name, aliases) {
                Ok(link) => links.push(link),
                Err(e) => {
                    if let Some(c) = self.inner.lock().unwrap().containers.get_mut(id) {
                        c.links.clear();
                    }
                    return Err(e);
                }
            }
        }
        Ok(links)
    }

    /// A free address for the container on `network`, reserved at once (in
    /// its links), so a concurrent start or connect picks another.
    fn reserve_link(&self, id: &str, network: &Value, name: String, aliases: Vec<String>) -> Result<Link, Fail> {
        let segment = network["Id"].as_str().unwrap_or("bridge").to_string();
        let range = network["IPAM"]["Config"][0]["Subnet"].as_str().unwrap_or("10.88.0.0/24");
        let prefix = range.rsplit_once('.').map_or("10.88.0", |(p, _)| p).to_string();
        let mut inner = self.inner.lock().unwrap();
        let taken: Vec<&str> = inner
            .containers
            .values()
            .flat_map(|c| &c.links)
            .filter(|link| link.segment == segment)
            .map(|link| link.address.as_str())
            .collect();
        let Some(address) = (2..255).map(|host| format!("{prefix}.{host}")).find(|a| !taken.contains(&a.as_str()))
        else {
            return Err((500, format!("network {name} has no free addresses")));
        };
        let link = Link { network: name, segment, address, aliases };
        inner.containers.get_mut(id).ok_or(not_found(id))?.links.push(link.clone());
        Ok(link)
    }

    /// `docker network connect` or `disconnect` while the container runs:
    /// its VM's trunk joins the network's segment, or its VLAN there goes
    /// (see `switch`), and the container gets or loses its interface on it.
    /// In a Compose stack's VM the trunk is the stack's, which keeps the
    /// segment for the others; the cell gets or loses its link to it.
    fn network_live(&self, id: &str, network: &Value, connect: bool, endpoint: &Value) -> Reply {
        let name = network["Name"].as_str().unwrap_or("").to_string();
        let segment = network["Id"].as_str().unwrap_or("bridge").to_string();
        let (container, sandbox, paused, none, linked) = {
            let inner = self.inner.lock().unwrap();
            let c = inner.containers.get(id).ok_or(not_found(id))?;
            let linked = c.links.iter().find(|link| link.segment == segment).cloned();
            (
                c.name.clone(),
                c.sandbox.clone().unwrap_or_default(),
                c.paused,
                c.body["HostConfig"]["NetworkMode"] == "none",
                linked,
            )
        };
        if paused {
            return Err((
                409,
                format!("Container {container} is paused, unpause the container before changing its networks"),
            ));
        }
        if none {
            return Err((409, format!("container {container} runs with --network none, which cannot join a network")));
        }
        let (vm, cell) = match sandbox.split_once('@') {
            Some((vm, cell)) => (vm.to_string(), Some(cell.to_string())),
            None => (sandbox.clone(), None),
        };
        let mut endpoints = {
            let inner = self.inner.lock().unwrap();
            networks_of(&inner.containers[id])
        };
        endpoints.retain(|existing, _| *existing != name && *existing != segment);
        if connect {
            if linked.is_some() {
                return Err((403, format!("endpoint with name {container} already exists in network {name}")));
            }
            let aliases = endpoint["Aliases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a.as_str().map(String::from))
                .collect();
            let link = self.reserve_link(id, network, name.clone(), aliases)?;
            let undo = |why: String| -> Fail {
                if let Some(c) = self.inner.lock().unwrap().containers.get_mut(id) {
                    c.links.retain(|other| other.segment != link.segment);
                }
                (500, why)
            };
            let Some(vlan) = crate::switch::join(&vm, &segment) else {
                return Err(undo(format!(
                    "container {container} started before Portal could change a running container's networks; restart it once, then connect it"
                )));
            };
            let done = match &cell {
                Some(_) => {
                    // The stack's trunk: the next VLAN on it, for every cell.
                    let mut inner = self.inner.lock().unwrap();
                    if let Some(pod) = inner.pods.values_mut().find(|pod| pod.vm == vm)
                        && !pod.segments.contains(&segment)
                    {
                        pod.segments.push(segment.clone());
                    }
                    drop(inner);
                    client::control(&sandbox, &format!("net-add eth1.{vlan} {}", link.address))
                }
                None => client::control(&vm, &format!("vlan eth1 {vlan} {} 255.255.255.0", link.address)),
            };
            if let Err(e) = done {
                if cell.is_none() {
                    crate::switch::leave(&vm, &segment);
                }
                return Err(undo(e));
            }
            endpoints.insert(name, if endpoint.is_object() { endpoint.clone() } else { json!({}) });
        } else {
            if linked.is_none() {
                return Err((403, format!("container {container} is not connected to network {name}")));
            }
            if let Some(vlan) = crate::switch::vlan(&vm, &segment) {
                match &cell {
                    Some(_) => {
                        client::control(&sandbox, &format!("net-del eth1.{vlan}")).map_err(|e| (500, e))?;
                    }
                    None => {
                        client::control(&vm, &format!("unvlan eth1.{vlan}")).map_err(|e| (500, e))?;
                        crate::switch::leave(&vm, &segment);
                    }
                }
            }
            if let Some(c) = self.inner.lock().unwrap().containers.get_mut(id) {
                c.links.retain(|other| other.segment != segment);
            }
        }
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(c) = inner.containers.get_mut(id) {
                c.body["NetworkingConfig"]["EndpointsConfig"] = Value::Object(endpoints);
                c.save();
            }
        }
        self.changed.notify_all();
        // Everyone's /etc/hosts: the name arrives on the network, or goes.
        self.refresh_hosts();
        Ok((200, Value::Null))
    }

    /// Follow a container's main process on its session: output goes to the
    /// log, and its end is the container's.
    fn watch(self: &Arc<Self>, id: String, sandbox: String, mut reader: UnixStream, log: Arc<Log>, keeps_data: bool) {
        let api = self.clone();
        std::thread::spawn(move || {
            let mut payload = Vec::new();
            let mut vm_gone = false;
            let code = loop {
                match proto::read_frame(&mut reader, &mut payload) {
                    Ok(kind @ (proto::STDOUT | proto::STDERR)) => log.push(kind, &payload),
                    Ok(proto::EXIT) if payload.len() >= 4 => {
                        break i64::from(i32::from_le_bytes(payload[..4].try_into().unwrap()));
                    }
                    Ok(proto::ERROR) => {
                        log.push(proto::STDERR, format!("portal: {}\n", String::from_utf8_lossy(&payload)).as_bytes());
                        break 127;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        // The VM went away under the process.
                        vm_gone = true;
                        break 137;
                    }
                }
            };
            // The VM is about to be destroyed, and its disks outlive it: have
            // the guest write out what it still holds in memory.
            // Killed (SIGKILL): by the kernel, for want of memory?
            if code == 137 && !vm_gone {
                let report = client::control_reply(&sandbox, "stats")
                    .map(|r| String::from_utf8_lossy(&r).into_owned())
                    .unwrap_or_default();
                if oom_kills(&report) > 0
                    && let Some(c) = api.inner.lock().unwrap().containers.get_mut(&id)
                {
                    c.oom_killed = true;
                }
            }
            let restarting = api.inner.lock().unwrap().containers.get(&id).is_some_and(|c| c.restarting);
            if (keeps_data || restarting) && !vm_gone {
                let _ = client::control(&sandbox, "freeze");
            }
            api.finished(&id, code, vm_gone);
        });
    }

    /// Take over what an earlier daemon left running. A container's VM
    /// outlives the daemon, and so does its main process, whose output and
    /// exit code the guest holds back until someone attaches again.
    fn resume(self: &Arc<Self>) {
        let listed = daemon::handle(&self.daemon, &json!({ "op": "list" })).unwrap_or_default();
        let mut unclaimed: Vec<String> = listed["sandboxes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|sandbox| sandbox["kept"] == true && sandbox["state"] == "running")
            .filter_map(|sandbox| sandbox["id"].as_str().map(String::from))
            .collect();
        let alive = unclaimed.clone();
        let mut watches = Vec::new();
        let mut repause = Vec::new();
        let idle = {
            let mut inner = self.inner.lock().unwrap();
            let left: Vec<(String, Value)> =
                inner.containers.values_mut().filter_map(|c| Some((c.id.clone(), c.left_running.take()?))).collect();
            for (id, run) in left {
                let c = inner.containers.get_mut(&id).unwrap();
                let sandbox = run["Sandbox"].as_str().unwrap_or("").to_string();
                let vm = client::vm_of(&sandbox).to_string();
                let in_cell = sandbox.contains('@');
                // A paused VM cannot be attached to: it goes on for the
                // moment that takes, and is paused again below. A paused
                // cell can: only its processes stand still.
                if run["Paused"] == true && alive.contains(&vm) && !in_cell {
                    let _ = daemon::handle(&self.daemon, &json!({ "op": "resume", "id": sandbox }));
                    repause.push(id.clone());
                }
                let session = alive.contains(&vm).then_some(&sandbox).and_then(|sandbox| {
                    let mut session = client::connect(sandbox).ok()?;
                    let mut hello = Vec::new();
                    proto::write_frame(&mut hello, proto::ATTACH, &[]).unwrap();
                    session.write_all(&hello).ok()?;
                    Some((session.try_clone().ok()?, session))
                });
                let Some((reader, session)) = session else {
                    // Its VM went with the daemon, or since.
                    c.exit_code = 255;
                    c.finished = Some(SystemTime::now());
                    c.log.finish();
                    c.save();
                    continue;
                };
                eprintln!("[docker] container {} is still running", c.name);
                unclaimed.retain(|other| *other != vm);
                c.status = Status::Running;
                c.paused = in_cell && run["Paused"] == true;
                c.sandbox = Some(sandbox.clone());
                c.session = Some(session);
                c.ports = run["Ports"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|port| Some((port[0].as_str()?.to_string(), port[1].as_u64()? as u16)))
                    .collect();
                c.gateway = run["Gateway"].as_str().unwrap_or("").to_string();
                c.restarts = run["Restarts"].as_u64().unwrap_or(0);
                let text = |v: &Value| v.as_str().unwrap_or("").to_string();
                c.links = run["Links"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|link| Link {
                        network: text(&link["Network"]),
                        segment: text(&link["Segment"]),
                        address: text(&link["Address"]),
                        aliases: link["Aliases"].as_array().into_iter().flatten().map(text).collect(),
                    })
                    .collect();
                c.health = if probe_of(c).is_some() { "starting".into() } else { String::new() };
                watches.push((id, sandbox, reader, c.log.clone()));
            }
            // The volumes those VMs have, for the containers still there.
            let saved: Value = std::fs::read(paths::home().join("attached.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            for (name, volume) in saved.as_object().into_iter().flatten() {
                let sandbox = volume["Sandbox"].as_str().unwrap_or("").to_string();
                if !alive.contains(&sandbox) {
                    continue;
                }
                let users = volume["Users"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|user| user.as_str().map(String::from))
                    .filter(|user| inner.containers.get(user).is_some_and(|c| c.status == Status::Running))
                    .collect();
                unclaimed.retain(|other| *other != sandbox);
                let path = volume["Path"].as_str().unwrap_or("").to_string();
                inner.attached.insert(name.clone(), Attached { sandbox, path, users, closing: false });
            }
            // The stacks' VMs, with the containers still in them.
            let saved: Value = std::fs::read(paths::home().join("pods.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            for (project, pod) in saved.as_object().into_iter().flatten() {
                let vm = pod["Vm"].as_str().unwrap_or("").to_string();
                let text = |v: &Value| v.as_str().map(String::from);
                let cells: Vec<(String, u32)> = pod["Cells"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|cell| Some((text(&cell[0])?, cell[1].as_u64()? as u32)))
                    .filter(|(id, _)| {
                        inner.containers.get(id).is_some_and(|c| {
                            c.status == Status::Running && c.sandbox.as_deref().map(client::vm_of) == Some(vm.as_str())
                        })
                    })
                    .collect();
                if !alive.contains(&vm) || cells.is_empty() {
                    continue;
                }
                unclaimed.retain(|other| *other != vm);
                inner.pods.insert(
                    project.clone(),
                    Pod {
                        vm,
                        segments: pod["Segments"].as_array().into_iter().flatten().filter_map(text).collect(),
                        shares: pod["Shares"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(text)
                            .map(PathBuf::from)
                            .collect(),
                        cells,
                        last_used: Instant::now(),
                        hosts_stale: false,
                        memory_mb: pod["MemoryMB"].as_u64().unwrap_or(0),
                        memory_source: pod["MemorySource"].as_str().unwrap_or("").to_string(),
                    },
                );
            }
            inner.save_pods();
            // A VM that only passed volumes on, to containers now gone.
            inner.leave_volumes("")
        };
        for (id, sandbox, reader, log) in watches {
            self.watch(id.clone(), sandbox, reader, log, true);
            self.clone().watch_health(id);
        }
        self.retire(idle);
        // VMs of containers that never got as far as running.
        for sandbox in unclaimed {
            let _ = daemon::handle(&self.daemon, &json!({ "op": "destroy", "id": sandbox }));
        }
        self.refresh_hosts();
        // Once their agents have heard all of the above.
        if !repause.is_empty() {
            std::thread::sleep(Duration::from_millis(500));
        }
        for id in repause {
            if let Err((_, why)) = self.pause(&id, true) {
                eprintln!("[docker] container {id} could not be paused again: {why}");
            }
        }
    }

    /// Destroy VMs whose volumes nothing uses any more (see `Attached`),
    /// once each has written out what it holds of them. Only then are the
    /// volumes free for another VM to attach.
    /// Whether no VM has a volume's disk. One that no container uses any
    /// more may still be let go of, or written out by its VM (see
    /// `retire`), as after `docker compose down -v`: that is waited for.
    fn released(&self, name: &str) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut inner = self.inner.lock().unwrap();
        loop {
            // A user that is removed, or whose cell is being ended, is on
            // its way out.
            let leaving = |user: &String| !inner.containers.contains_key(user) || inner.closing.contains(user);
            match inner.attached.get(name) {
                None => return true,
                Some(volume) if !volume.users.iter().all(leaving) => return false,
                Some(_) => {}
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            inner = self.changed.wait_timeout(inner, left).unwrap().0;
        }
    }

    fn retire(&self, idle: Vec<(String, Vec<String>)>) {
        for (sandbox, paths) in idle {
            for path in paths {
                let _ = client::control(&sandbox, &format!("flush\n{path}"));
            }
            let _ = daemon::handle(&self.daemon, &json!({ "op": "destroy", "id": sandbox }));
            self.inner.lock().unwrap().lose_vm(&sandbox);
            self.changed.notify_all();
        }
    }

    /// The main process ended: record it, give the VM (and its memory) back.
    /// `vm_gone` says the VM went first.
    fn finished(self: &Arc<Self>, id: &str, code: i64, vm_gone: bool) {
        let mut again = None;
        let mut closing = None;
        let (sandbox, log, remove, idle) = {
            let mut inner = self.inner.lock().unwrap();
            let Some(c) = inner.containers.get_mut(id) else { return };
            c.status = Status::Exited;
            c.paused = false;
            c.exit_code = code;
            c.finished = Some(SystemTime::now());
            c.session = None;
            let ports = std::mem::take(&mut c.ports);
            c.links.clear();
            c.gateway.clear();
            c.health.clear();
            let policy = &c.body["HostConfig"]["RestartPolicy"];
            let limit = policy["MaximumRetryCount"].as_u64().unwrap_or(0);
            let wanted = match policy["Name"].as_str() {
                Some("always" | "unless-stopped") => true,
                Some("on-failure") => code != 0 && (limit == 0 || c.restarts < limit),
                _ => false,
            };
            if wanted && !c.asked_to_stop {
                // Docker's pacing: 100 ms, doubling, starting over once a run has lasted.
                let lasted = c.started.and_then(|at| at.elapsed().ok()).unwrap_or_default();
                let tries = if lasted >= Duration::from_secs(10) { 0 } else { c.restarts.min(7) };
                again = Some(Duration::from_millis(100 << tries));
            }
            let (mut sandbox, log, remove) = (
                c.sandbox.take(),
                c.log.clone(),
                c.body["HostConfig"]["AutoRemove"].as_bool() == Some(true) && !c.restarting,
            );
            if !remove {
                c.save();
            }
            let inner = &mut *inner;
            emit(&mut inner.events, "die", &inner.containers[id]);
            // A container in a stack's VM: its cell goes, not the VM.
            if let Some(target) = sandbox.clone().filter(|target| target.contains('@')) {
                inner.closing.push(id.to_string());
                closing = Some((target, ports));
                (None, log, remove, Vec::new())
            } else {
                if let (true, Some(sandbox)) = (vm_gone, &sandbox) {
                    inner.lose_vm(sandbox);
                }
                let idle = inner.leave_volumes(id);
                if idle.iter().any(|(other, _)| Some(other) == sandbox.as_ref()) {
                    // Its VM had volumes: `retire` destroys it.
                    sandbox = None;
                } else if sandbox
                    .as_ref()
                    .is_some_and(|own| inner.attached.values().any(|volume| volume.sandbox == *own))
                {
                    // Other containers still get a volume from this VM, so it
                    // stays. Its root disk is at rest (frozen, above) but still
                    // attached, and the next start of this container must not
                    // write to it as well: that start gets a copy.
                    let disk = container_dir(id).join("rootfs.img");
                    let copy = disk.with_extension("next");
                    if !remove
                        && daemon::clone_file(&disk, &copy)
                            .and_then(|()| std::fs::rename(&copy, &disk).map_err(|e| e.to_string()))
                            .is_err()
                    {
                        let _ = std::fs::remove_file(&copy);
                    }
                    sandbox = None;
                }
                (sandbox, log, remove, idle)
            }
        };
        if let Some((target, ports)) = closing {
            self.close_cell(id, &target, &ports, vm_gone);
        }
        if let Some(sandbox) = sandbox {
            let _ = daemon::handle(&self.daemon, &json!({ "op": "destroy", "id": sandbox }));
        }
        self.retire(idle);
        log.finish();
        if remove {
            let mut inner = self.inner.lock().unwrap();
            if let Some(c) = inner.containers.remove(id) {
                if inner.gone.len() > 4096 {
                    inner.gone.clear();
                }
                inner.gone.insert(c.id.clone(), c.exit_code);
                emit(&mut inner.events, "destroy", &c);
                forget(&c.id);
            }
        }
        self.changed.notify_all();
        self.refresh_hosts();
        if let (Some(delay), false) = (again, remove) {
            let (api, id) = (self.clone(), id.to_string());
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                {
                    let mut inner = api.inner.lock().unwrap();
                    let Some(c) = inner.containers.get_mut(&id) else { return };
                    if c.asked_to_stop || c.status != Status::Exited {
                        return;
                    }
                    c.restarts += 1;
                }
                if let Err((_, why)) = api.start_once(&id) {
                    eprintln!("[docker] cannot restart {id}: {why}");
                }
            });
        }
    }

    /// Run a container's health check for as long as this run of it lasts,
    /// keeping `health` current. Docker's rules: failures during the start
    /// period do not count, and `retries` failures in a row mean unhealthy.
    fn watch_health(self: Arc<Self>, id: String) {
        let found = {
            let inner = self.inner.lock().unwrap();
            inner.containers.get(&id).and_then(|c| Some((probe_of(c)?, c.started?)))
        };
        let Some((probe, started)) = found else { return };
        std::thread::spawn(move || {
            loop {
                let starting = self.inner.lock().unwrap().containers.get(&id).is_some_and(|c| c.health == "starting");
                let early = starting && started.elapsed().is_ok_and(|run| run < probe.start_period);
                std::thread::sleep(if early { probe.start_interval.min(probe.interval) } else { probe.interval });
                let this_run = |c: &Container| c.status == Status::Running && c.started == Some(started);
                // A paused container cannot answer, nor is a sleeping one woken
                // to: its health stays as it was.
                if self
                    .inner
                    .lock()
                    .unwrap()
                    .containers
                    .get(&id)
                    .is_some_and(|c| this_run(c) && (c.paused || c.sandbox.as_deref().is_some_and(asleep)))
                {
                    continue;
                }
                let found = {
                    let inner = self.inner.lock().unwrap();
                    inner.containers.get(&id).filter(|c| this_run(c)).and_then(|c| {
                        let (_, env, cwd) = process_of(c);
                        Some((
                            c.sandbox.clone()?,
                            env,
                            cwd,
                            user_of(c),
                            caps_of(c),
                            no_new_privileges(&c.body["HostConfig"]),
                        ))
                    })
                };
                let Some((sandbox, env, cwd, user, caps, no_new_privileges)) = found else { return };
                let request = proto::ExecRequest {
                    argv: probe.argv.clone(),
                    env,
                    cwd: Some(cwd),
                    user,
                    tty: None,
                    caps,
                    no_new_privileges,
                    keep: false,
                };
                let passed = client::exec(&sandbox, &request, None, Some(probe.timeout), |_, _| {}) == Ok(0);
                let mut inner = self.inner.lock().unwrap();
                let Some(c) = inner.containers.get_mut(&id).filter(|c| this_run(c)) else { return };
                let before = c.health.clone();
                if passed {
                    (c.health, c.failing) = ("healthy".into(), 0);
                } else if !early {
                    c.failing += 1;
                    if c.failing >= probe.retries {
                        c.health = "unhealthy".into();
                    }
                }
                if c.health != before {
                    let action = format!("health_status: {}", c.health);
                    let inner = &mut *inner;
                    emit(&mut inner.events, &action, &inner.containers[&id]);
                    self.changed.notify_all();
                }
            }
        });
    }

    /// Give every running container an /etc/hosts naming all the others, so
    /// services find each other by container name, service name or alias.
    fn refresh_hosts(&self) {
        self.refresh_hosts_with(None);
    }

    /// The same, counting in a container that is about to run its command:
    /// `(id, VM, gateway)`. Its names must be in place before its first
    /// instruction, and the others should know it by then too.
    fn refresh_hosts_with(&self, starting: Option<(&str, &str, &str)>) {
        // (VM, links, names, lines of its own) of every running container.
        let running: Vec<(String, Vec<Link>, Vec<String>, String)> = {
            let inner = self.inner.lock().unwrap();
            inner
                .containers
                .values()
                .filter_map(|c| {
                    let (sandbox, gateway) = match starting {
                        Some((id, sandbox, gateway)) if id == c.id => (sandbox.to_string(), gateway),
                        _ if c.status == Status::Running => (c.sandbox.clone()?, c.gateway.as_str()),
                        _ => return None,
                    };
                    let mut names = vec![c.name.clone(), hostname_of(c), c.id[..12].to_string()];
                    names.extend(c.body["Labels"]["com.docker.compose.service"].as_str().map(String::from));
                    names.sort();
                    names.dedup();
                    // The Mac, under the names Docker Desktop gives it, and
                    // the container's `--add-host` entries (`name:address`,
                    // where `host-gateway` stands for the Mac).
                    let mut own = String::new();
                    if !gateway.is_empty() {
                        own.push_str(&format!("{gateway} host.docker.internal gateway.docker.internal\n"));
                    }
                    for entry in
                        c.body["HostConfig"]["ExtraHosts"].as_array().into_iter().flatten().filter_map(Value::as_str)
                    {
                        let Some((name, address)) = entry.split_once([':', '=']) else { continue };
                        let address = if address == "host-gateway" { gateway } else { address };
                        let plain = |word: &str| !word.is_empty() && !word.contains(char::is_whitespace);
                        if plain(name) && plain(address) {
                            own.push_str(&format!("{address} {name}\n"));
                        }
                    }
                    Some((sandbox, c.links.clone(), names, own))
                })
                .collect()
        };
        for (sandbox, links, _, own) in &running {
            let mut hosts = String::from("hosts\n127.0.0.1 localhost\n::1 localhost\n");
            // Everyone it shares a segment with, itself included, at their
            // address on that segment.
            for link in links {
                for (_, theirs, names, _) in &running {
                    for peer in theirs.iter().filter(|peer| peer.segment == link.segment) {
                        let mut known: Vec<&str> = names.iter().chain(&peer.aliases).map(String::as_str).collect();
                        known.sort();
                        known.dedup();
                        hosts.push_str(&format!("{} {}\n", peer.address, known.join(" ")));
                    }
                }
            }
            hosts.push_str(own);
            // A sleeping stack gets its hosts when it wakes.
            if sandbox.contains('@') && asleep(sandbox) {
                let mut inner = self.inner.lock().unwrap();
                if let Some(pod) = inner.pods.values_mut().find(|pod| pod.vm == client::vm_of(sandbox)) {
                    pod.hosts_stale = true;
                }
                continue;
            }
            let _ = client::control(sandbox, &hosts);
        }
    }

    /// Send a signal to the main process; KILL takes the whole VM down.
    /// `docker pause` and `unpause`: the container's VM stops where it
    /// stands, using no CPU, and later goes on from there.
    fn pause(&self, key: &str, on: bool) -> Reply {
        let (id, sandbox) = {
            let inner = self.inner.lock().unwrap();
            let id = inner.resolve(key).ok_or(not_found(key))?;
            let c = &inner.containers[&id];
            let sandbox = c
                .sandbox
                .clone()
                .filter(|_| c.status == Status::Running)
                .ok_or((409, format!("Container {id} is not running")))?;
            if c.paused == on {
                return Err((409, format!("Container {id} is {}", if on { "already paused" } else { "not paused" })));
            }
            (id, sandbox)
        };
        match sandbox.contains('@') {
            // A container in a stack's VM: its processes stop, not the VM.
            true => client::control(&sandbox, if on { "pause" } else { "unpause" }).map(drop),
            false => daemon::handle(&self.daemon, &json!({ "op": if on { "pause" } else { "resume" }, "id": sandbox }))
                .map(drop),
        }
        .map_err(|e| (500, e))?;
        let mut inner = self.inner.lock().unwrap();
        let inner = &mut *inner;
        if let Some(c) = inner.containers.get_mut(&id).filter(|c| c.status == Status::Running) {
            c.paused = on;
            c.save();
            emit(&mut inner.events, if on { "pause" } else { "unpause" }, c);
        }
        self.changed.notify_all();
        Ok((204, Value::Null))
    }

    fn signal(&self, key: &str, signal: i32) -> Reply {
        let (id, sandbox, session) = {
            let mut inner = self.inner.lock().unwrap();
            let id = inner.resolve(key).ok_or(not_found(key))?;
            let c = inner.containers.get_mut(&id).unwrap();
            c.asked_to_stop = true;
            if c.status != Status::Running {
                return Err((409, format!("Container {id} is not running")));
            }
            (id.clone(), c.sandbox.clone(), c.session.as_ref().and_then(|s| s.try_clone().ok()))
        };
        // A paused container has to run again to take a signal.
        let _ = self.pause(&id, false);
        if let Some(mut session) = session {
            let _ = proto::write_frame(&mut session, proto::SIGNAL, &[signal as u8]);
        }
        // A kill is answered once the container has exited, as Docker does.
        // It must work even when the guest no longer answers: after a
        // moment, the VM itself goes.
        if let (libc::SIGKILL, Some(sandbox)) = (signal, sandbox)
            && !self.wait_exit(&id, Some(Duration::from_secs(3)))
        {
            match sandbox.split_once('@') {
                Some((vm, cell)) => drop(client::control(vm, &format!("cell-stop {cell}"))),
                None => drop(daemon::handle(&self.daemon, &json!({ "op": "destroy", "id": sandbox }))),
            }
            self.wait_exit(&id, Some(Duration::from_secs(5)));
        }
        Ok((204, Value::Null))
    }

    /// Wait until a container is no longer running; false on timeout.
    fn wait_exit(&self, id: &str, timeout: Option<Duration>) -> bool {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut inner = self.inner.lock().unwrap();
        loop {
            if inner.containers.get(id).is_none_or(|c| c.status != Status::Running) {
                return true;
            }
            inner = match deadline {
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    self.changed.wait_timeout(inner, left).unwrap().0
                }
                None => self.changed.wait(inner).unwrap(),
            };
        }
    }

    fn stop(&self, key: &str, query: &HashMap<String, String>) -> Reply {
        let id = self.inner.lock().unwrap().resolve(key).ok_or(not_found(key))?;
        let grace = query.get("t").and_then(|t| t.parse::<u64>().ok()).unwrap_or(10);
        match self.signal(&id, query.get("signal").map_or(libc::SIGTERM, |s| signal_number(s))) {
            Err((409, _)) => return Ok((304, Value::Null)),
            other => other?,
        };
        if !self.wait_exit(&id, Some(Duration::from_secs(grace))) {
            self.signal(&id, libc::SIGKILL).ok();
            self.wait_exit(&id, Some(Duration::from_secs(10)));
        }
        Ok((204, Value::Null))
    }

    /// `docker restart`. One made with `--rm` is not removed by it.
    fn restart(self: &Arc<Self>, key: &str, query: &HashMap<String, String>) -> Reply {
        let id = self.inner.lock().unwrap().resolve(key).ok_or(not_found(key))?;
        self.stop_to_restart(&id, query)?;
        self.start(&id)
    }

    fn stop_to_restart(&self, id: &str, query: &HashMap<String, String>) -> Reply {
        let restarting = |on: bool| {
            if let Some(c) = self.inner.lock().unwrap().containers.get_mut(id) {
                c.restarting = on;
            }
        };
        restarting(true);
        let stopped = self.stop(id, query);
        restarting(false);
        stopped
    }

    fn remove(&self, key: &str, query: &HashMap<String, String>) -> Reply {
        let id = self.inner.lock().unwrap().resolve(key).ok_or(not_found(key))?;
        {
            let mut inner = self.inner.lock().unwrap();
            while inner.busy.contains(&id) {
                inner = self.changed.wait(inner).unwrap();
            }
        }
        let force = query.get("force").is_some_and(|f| f == "1" || f == "true");
        let running = self.inner.lock().unwrap().containers.get(&id).is_some_and(|c| c.status == Status::Running);
        if running {
            if !force {
                return Err((
                    409,
                    format!(
                        "cannot remove container \"{key}\": container is running: stop the container before removing or force remove"
                    ),
                ));
            }
            self.signal(&id, libc::SIGKILL).ok();
            self.wait_exit(&id, Some(Duration::from_secs(10)));
        }
        let mut inner = self.inner.lock().unwrap();
        if let Some(c) = inner.containers.remove(&id) {
            emit(&mut inner.events, "destroy", &c);
            forget(&c.id);
        }
        drop(inner);
        self.changed.notify_all();
        Ok((204, Value::Null))
    }

    /// Block until the container has exited (or, with condition=removed, is
    /// gone). The response head goes out at once: the Docker CLI sends this
    /// before `start` and waits for the head before going on.
    fn wait(&self, id: &str, query: &HashMap<String, String>, mut out: &UnixStream) {
        if !respond_stream(out, false, "application/json") {
            return;
        }
        let until_removed = query.get("condition").is_some_and(|c| c == "removed");
        let mut code = 0;
        let mut inner = self.inner.lock().unwrap();
        loop {
            match inner.containers.get(id) {
                None => {
                    code = inner.gone.get(id).copied().unwrap_or(code);
                    break;
                }
                Some(c) if c.status == Status::Exited => {
                    code = c.exit_code;
                    if !until_removed {
                        break;
                    }
                }
                Some(_) => {}
            }
            inner = self.changed.wait(inner).unwrap();
        }
        drop(inner);
        let _ = out.write_all(json!({ "StatusCode": code }).to_string().as_bytes());
    }

    fn list(&self, query: &HashMap<String, String>) -> Reply {
        let filters: Value = query.get("filters").and_then(|f| serde_json::from_str(f).ok()).unwrap_or(json!({}));
        only_filters(
            &filters,
            &[
                "label", "label!", "name", "id", "status", "network", "ancestor", "exited", "health", "volume",
                "publish", "expose", "before", "since",
            ],
        )?;
        // The newest so many (`docker ps -n`, `-l`), whatever their state.
        let limit = query.get("limit").and_then(|n| n.parse::<usize>().ok()).filter(|&n| n > 0);
        let all = query.get("all").is_some_and(|a| a == "1" || a == "true") || limit.is_some();
        let inner = self.inner.lock().unwrap();
        // `before` and `since` name a container to compare with.
        let created = |key: &str| -> Result<Option<SystemTime>, Fail> {
            let Some(other) = filter_values(&filters, key).into_iter().next() else { return Ok(None) };
            Ok(Some(inner.containers[&inner.resolve(&other).ok_or(not_found(&other))?].created))
        };
        let (before, since) = (created("before")?, created("since")?);
        let mut rows: Vec<&Container> = inner
            .containers
            .values()
            .filter(|c| all || c.status == Status::Running || filters.get("status").is_some())
            .filter(|c| {
                passes(&filters, |key, value| match key {
                    "label" => label_matches(&Value::Object(labels(c)), value),
                    "name" => name_matches(&c.name, value),
                    "id" => c.id.starts_with(value),
                    "status" => state_name(c) == value,
                    "network" => networks_of(c).contains_key(value),
                    "ancestor" => c.image == value || c.image_id.contains(value),
                    "exited" => c.status == Status::Exited && c.exit_code.to_string() == value,
                    "health" => value == if c.health.is_empty() { "none" } else { &c.health },
                    "volume" => mount_list(&c.body)
                        .iter()
                        .any(|m| [&m["Name"], &m["Source"], &m["Destination"]].contains(&&json!(value))),
                    "publish" => c.ports.iter().any(|(port, host)| {
                        port_matches(*host, port.split_once('/').map_or("tcp", |(_, kind)| kind), value)
                    }),
                    "expose" => port_map(c).as_object().into_iter().flatten().any(|(port, _)| {
                        let (number, kind) = port.split_once('/').unwrap_or((port, "tcp"));
                        number.parse().is_ok_and(|number| port_matches(number, kind, value))
                    }),
                    "before" => before.is_some_and(|at| c.created < at),
                    "since" => since.is_some_and(|at| c.created > at),
                    _ => false,
                })
            })
            .collect();
        rows.sort_by_key(|c| std::cmp::Reverse(c.created));
        rows.truncate(limit.unwrap_or(usize::MAX));
        Ok((200, Value::Array(rows.into_iter().map(|c| inner.with_network_ids(summary(c))).collect())))
    }
}

/// Delete a removed container's files: its settings, log and root disk.
fn forget(id: &str) {
    if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        let _ = std::fs::remove_dir_all(container_dir(id));
    }
}

/// The memory, in MB, of the VM of a container that names no limit
/// (`docker run -m`). A VM cannot grow past the size it starts with, and a
/// larger one costs the Mac more even while idle: about 22 MB for each GB.
/// PORTAL_MEMORY, set where the daemon starts, changes it.
fn default_memory() -> u64 {
    std::env::var("PORTAL_MEMORY").ok().and_then(|mb| mb.parse().ok()).unwrap_or(1024).max(128)
}

/// Docker's statistics for a container, from what its VM's agent reported
/// (see `usage` in the guest); all zeros for an empty report.
fn usage(report: &str) -> Value {
    let (mut cpu, mut memory, mut pids, mut held) = ([0u64; 5], [0u64; 3], 0, None);
    let (mut networks, mut disks) = (serde_json::Map::new(), Vec::new());
    for line in report.lines() {
        let mut words = line.split(' ');
        let kind = words.next().unwrap_or("");
        let name = if kind == "net" { words.next().unwrap_or("") } else { "" };
        let n: Vec<u64> = words.map(|w| w.parse().unwrap_or(0)).collect();
        match (kind, n.len()) {
            ("cpu", 5) => cpu.copy_from_slice(&n),
            ("mem", 3) => memory.copy_from_slice(&n),
            ("pids", 1) => pids = n[0],
            ("held", 1) => held = Some(n[0]),
            ("net", 8) => drop(networks.insert(
                name.to_string(),
                json!({
                    "rx_bytes": n[0], "rx_packets": n[1], "rx_errors": n[2], "rx_dropped": n[3],
                    "tx_bytes": n[4], "tx_packets": n[5], "tx_errors": n[6], "tx_dropped": n[7],
                }),
            )),
            ("disk", 4) => {
                disks.push(json!({ "major": n[0], "minor": n[1], "op": "read", "value": n[2] }));
                disks.push(json!({ "major": n[0], "minor": n[1], "op": "write", "value": n[3] }));
            }
            _ => {}
        }
    }
    json!({
        "cpu_stats": {
            "cpu_usage": { "total_usage": cpu[0], "usage_in_usermode": cpu[2], "usage_in_kernelmode": cpu[3] },
            "system_cpu_usage": cpu[1], "online_cpus": cpu[4],
            "throttling_data": { "periods": 0, "throttled_periods": 0, "throttled_time": 0 },
        },
        // In use leaves out what the VM holds only as a cache of files.
        // Portal's own: processes its kernel killed for want of memory, and
        // what an elastic VM holds of the Mac's memory now.
        "memory_stats": {
            "usage": memory[1], "limit": memory[0], "stats": { "file": memory[2], "inactive_file": 0 },
            "oom_kills": oom_kills(report), "held": held,
        },
        "pids_stats": { "current": pids },
        "blkio_stats": { "io_service_bytes_recursive": disks },
        "networks": networks, "num_procs": 0, "storage_stats": {},
    })
}

/// How many processes the kernel killed for want of memory, by the
/// "oom" line of a report (see `usage` in the guest).
fn oom_kills(report: &str) -> u64 {
    report.lines().find_map(|l| l.strip_prefix("oom ")?.trim().parse().ok()).unwrap_or(0)
}

/// When a process started, as `ps` writes it in the Mac's time zone: the
/// time today, the date before that.
fn started(secs: u64) -> String {
    let local = |secs: u64| {
        let (at, mut parts) = (secs as libc::time_t, unsafe { std::mem::zeroed::<libc::tm>() });
        unsafe { libc::localtime_r(&at, &mut parts) };
        parts
    };
    let (then, now) = (local(secs), local(unix_secs(SystemTime::now())));
    if (then.tm_year, then.tm_yday) == (now.tm_year, now.tm_yday) {
        return format!("{:02}:{:02}", then.tm_hour, then.tm_min);
    }
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{}{:02}", months[then.tm_mon.clamp(0, 11) as usize], then.tm_mday)
}

/// A terminal's name from Linux's device number for it.
fn terminal(device: u64) -> String {
    let (major, minor) = (device >> 8 & 0xfff, device & 0xff | device >> 12 & 0xfff00);
    match major {
        0 => "?".into(),
        4 => format!("tty{minor}"),
        136..=143 => format!("pts/{}", (major - 136) * 256 + minor),
        229 => format!("hvc{minor}"),
        _ => format!("{major},{minor}"),
    }
}

fn signal_number(name: &str) -> i32 {
    match name.trim_start_matches("SIG") {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        "TERM" => libc::SIGTERM,
        other => other.parse().unwrap_or(libc::SIGTERM),
    }
}

// ---------------------------------------------------------------- volumes, networks

/// Give the VM `sandbox` a volume that another VM has: join a connection
/// to the file server in that VM with one that this VM's kernel mounts.
/// Neither end is ever read here.
fn remote_volume(remote: &Remote, sandbox: &str) -> Result<(), String> {
    let why = |e: String| format!("cannot mount the volume at {}: {e}", remote.target);
    let serving = client::tunnel(&remote.sandbox, &format!("volume:{}", remote.source)).map_err(why)?;
    let mode = if remote.read_only { "ro" } else { "rw" };
    let mounting = client::tunnel(sandbox, &format!("mount:{mode}:{}", remote.target)).map_err(why)?;
    // The two are joined by a process of their own, which a daemon that
    // goes away leaves behind: the mount lasts as long as both VMs do.
    use std::os::unix::process::CommandExt;
    let mut join = std::process::Command::new(std::env::current_exe().map_err(|e| why(e.to_string()))?);
    // The home in its arguments says, in a process list, whose it is.
    join.arg("pipe")
        .arg(format!("home={}", crate::paths::home().display()))
        .stdin(OwnedFd::from(mounting))
        .stdout(OwnedFd::from(serving))
        .stderr(std::process::Stdio::null());
    unsafe {
        join.pre_exec(|| {
            libc::setsid();
            Ok(())
        })
    };
    let mut join = join.spawn().map_err(|e| why(e.to_string()))?;
    std::thread::spawn(move || join.wait());
    client::control(sandbox, &format!("mounted\n{}", remote.target))
}

fn volume_dir(name: &str) -> PathBuf {
    paths::home().join("volumes").join(name)
}

fn volume(name: &str) -> Option<Value> {
    let dir = volume_dir(name);
    if !paths::is_safe_name(name) || !dir.is_dir() {
        return None;
    }
    let meta: Value =
        std::fs::read(dir.join("meta.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(json!({}));
    let created = dir.metadata().and_then(|m| m.created()).unwrap_or(UNIX_EPOCH);
    // What its files take on the Mac's disk, which is what they hold: the
    // volume's disk is as large as it may ever grow, but mostly holes.
    use std::os::unix::fs::MetadataExt;
    let size: u64 = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.blocks() * 512)
        .sum();
    Some(json!({
        "Name": name, "Driver": "local", "Mountpoint": dir, "Scope": "local",
        "Labels": meta["Labels"].as_object().cloned().unwrap_or_default(), "Options": null, "CreatedAt": rfc3339(created),
        "UsageData": { "Size": size, "RefCount": -1 },
    }))
}

/// The named volumes a container mounts, whether it runs or not.
fn volumes_of(c: &Container) -> Vec<String> {
    mount_list(&c.body).iter().filter_map(|m| m["Name"].as_str().map(String::from)).collect()
}

fn builtin_network(name: &str) -> Value {
    json!({
        "Name": name, "Id": name, "Created": "2026-01-01T00:00:00Z", "Scope": "local",
        "Driver": if name == "bridge" { "bridge" } else if name == "host" { "host" } else { "null" },
        "EnableIPv6": false,
        "IPAM": { "Driver": "default", "Config": if name == "bridge" { json!([{ "Subnet": "10.88.0.0/24" }]) } else { json!([]) } },
        "Internal": false, "Attachable": false,
        "Ingress": false, "Containers": {}, "Options": {}, "Labels": {},
    })
}

impl Api {
    fn networks(&self, filters: &Value) -> Vec<Value> {
        let inner = self.inner.lock().unwrap();
        let mut all: Vec<Value> = ["bridge", "host", "none"].iter().map(|n| builtin_network(n)).collect();
        all.extend(inner.networks.values().cloned());
        let used: Vec<String> =
            inner.containers.values().flat_map(|c| networks_of(c).into_iter().map(|(name, _)| name)).collect();
        let builtin = |n: &Value| ["bridge", "host", "none"].iter().any(|name| n["Name"] == *name);
        all.retain(|n| {
            passes(filters, |key, value| match key {
                "name" => n["Name"].as_str().is_some_and(|name| name.contains(value)),
                "id" => n["Id"].as_str().is_some_and(|id| id.starts_with(value)),
                "label" => label_matches(&n["Labels"], value),
                "driver" => n["Driver"] == value,
                "scope" => n["Scope"] == value,
                "type" => value == if builtin(n) { "builtin" } else { "custom" },
                "dangling" => {
                    is_true(value)
                        == (!builtin(n) && !used.iter().any(|u| n["Id"] == u.as_str() || n["Name"] == u.as_str()))
                }
                _ => false,
            })
        });
        all
    }

    fn network(&self, key: &str) -> Option<Value> {
        self.networks(&json!({})).into_iter().find(|n| {
            n["Name"] == key
                || n["Id"] == key
                || n["Id"].as_str().is_some_and(|id| key.len() >= 12 && id.starts_with(key))
        })
    }
}

// ---------------------------------------------------------------- HTTP

struct Request {
    /// The process that sent it (see `origin`).
    peer: Option<i32>,
    method: String,
    /// Path without the `/v1.xx` prefix or the query.
    path: String,
    query: HashMap<String, String>,
    headers: Vec<(String, String)>,
    /// The request head exactly as received.
    head: Vec<u8>,
}

impl Request {
    /// Where it came from; looked up only when it is wanted.
    fn origin(&self) -> Option<Origin> {
        origin::of(self.peer?)
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn read_request(reader: &mut BufReader<UnixStream>) -> Option<Request> {
    let mut head = Vec::new();
    loop {
        let before = head.len();
        if reader.read_until(b'\n', &mut head).ok()? == 0 || head.len() > 256 * 1024 {
            return None;
        }
        if head.len() - before <= 2 && head.len() > 2 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target) = (first.next()?.to_string(), first.next()?);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let path = match path.strip_prefix("/v") {
        Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => rest.find('/').map_or("/", |i| &rest[i..]),
        _ => path,
    };
    let query = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .map(|(k, v)| (percent_decode(k), percent_decode(v)))
        .collect();
    let headers =
        lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    Some(Request { peer: None, method, path: percent_decode(path), query, headers, head })
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        501 => "Not Implemented",
        _ => "Internal Server Error",
    }
}

fn respond(mut out: &UnixStream, status: u16, content_type: &str, body: &[u8], head_only: bool) -> bool {
    let mut reply = format!(
        "HTTP/1.1 {status} {}\r\nApi-Version: {API_VERSION}\r\nServer: Docker/portal (linux)\r\nDocker-Experimental: false\r\nOstype: linux\r\nBuilder-Version: 2\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
        reason(status),
        body.len()
    )
    .into_bytes();
    if !head_only && !matches!(status, 204 | 304) {
        reply.extend_from_slice(body);
    }
    out.write_all(&reply).is_ok()
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            match i <= chunk.len() {
                true => out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char),
                false => out.push('='),
            }
        }
    }
    out
}

/// The body of a request, whichever way its length was given, up to `limit`.
fn read_body(req: &Request, reader: &mut BufReader<UnixStream>, limit: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    if req.header("Transfer-Encoding").is_some_and(|t| t.to_ascii_lowercase().contains("chunked")) {
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).ok()?;
            let size = usize::from_str_radix(line.trim().split(';').next()?, 16).ok()?;
            if body.len() + size > limit {
                return None;
            }
            let start = body.len();
            body.resize(start + size, 0);
            reader.read_exact(&mut body[start..]).ok()?;
            let mut end = [0u8; 2];
            reader.read_exact(&mut end).ok()?;
            if size == 0 {
                return Some(body);
            }
        }
    }
    let length = req.header("Content-Length").and_then(|l| l.parse::<usize>().ok()).unwrap_or(0);
    if length > limit {
        return None;
    }
    body.resize(length, 0);
    reader.read_exact(&mut body).ok()?;
    Some(body)
}

/// Head of a response whose body is a stream that ends when we close.
fn respond_stream(mut out: &UnixStream, upgrade: bool, content_type: &str) -> bool {
    let head = if upgrade {
        format!("HTTP/1.1 101 UPGRADED\r\nContent-Type: {content_type}\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n")
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nApi-Version: {API_VERSION}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n"
        )
    };
    out.write_all(head.as_bytes()).is_ok()
}

/// A client's input on an upgraded connection (`exec -i`, `attach` with
/// stdin), which can be cut off when the command ends: `read` waits in short
/// slices, and once `stop` is set it lets go of the connection and reports
/// the end. The client learns the stream is over only when every copy of
/// the socket here is closed, as macOS refuses `shutdown` on such a
/// connection ("Socket is not connected"); a plain blocking read would keep
/// its copy open for as long as the client's input stays open, forever if
/// nothing more is typed, and the client would wait as long.
struct Input {
    reader: Option<BufReader<UnixStream>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Input {
    fn new(reader: BufReader<UnixStream>) -> (Self, Arc<std::sync::atomic::AtomicBool>) {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        (Input { reader: Some(reader), stop: stop.clone() }, stop)
    }
}

impl Read for Input {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::fd::AsRawFd;
        loop {
            let Some(reader) = self.reader.as_mut() else { return Ok(0) };
            if !reader.buffer().is_empty() {
                return reader.read(buf);
            }
            if self.stop.load(std::sync::atomic::Ordering::SeqCst) {
                self.reader = None;
                return Ok(0);
            }
            let mut ready = libc::pollfd { fd: reader.get_ref().as_raw_fd(), events: libc::POLLIN, revents: 0 };
            match unsafe { libc::poll(&mut ready, 1, 100) } {
                // Input, its end, or an error: the read says which.
                1.. => return reader.read(buf),
                0 => {}
                _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
                _ => return Err(std::io::Error::last_os_error()),
            }
        }
    }
}

/// What a handler did with the connection.
enum Done {
    /// Answered; the connection can carry another request.
    Reply(u16, Value),
    /// The connection was used up (stream, upgrade, pass-through).
    Closed,
}

impl Api {
    /// Hand the whole connection to the image engine.
    fn pass_through(&self, req: &Request, reader: BufReader<UnixStream>) -> Done {
        let fail = |stream: &UnixStream, e: String| {
            let body = json!({ "message": e }).to_string();
            respond(stream, 500, "application/json", body.as_bytes(), false);
            Done::Closed
        };
        let id = match self.engine_acquire() {
            Ok(id) => id,
            Err(e) => return fail(reader.get_ref(), e),
        };
        if req.method == "POST"
            && req.path.trim_matches('/') == "build"
            && let Some(origin) = req.origin()
        {
            record_build(&origin, build_tags(req));
        }
        // BuildKit's builds go over gRPC, tags and all; which images it
        // tagged meanwhile, the engine's events say afterwards.
        let kit =
            (req.method == "POST" && req.path.trim_matches('/') == "grpc").then(|| (req.origin(), SystemTime::now()));
        // Anything that is not a plain read may add, change or remove images.
        if req.method != "GET" && req.method != "HEAD" {
            self.inner.lock().unwrap().refs.clear();
        }
        let done = match client::tunnel(&id, &format!("unix:{ENGINE_SOCKET}")) {
            Ok(mut engine) => {
                // One request per connection, so the next one is routed afresh.
                let mut head = req.head.clone();
                if req.header("Upgrade").is_none() {
                    head.truncate(head.len() - 2);
                    head.extend_from_slice(b"Connection: close\r\n\r\n");
                }
                let buffered = reader.buffer().to_vec();
                if engine.write_all(&head).and_then(|()| engine.write_all(&buffered)).is_ok() {
                    let client = reader.into_inner();
                    crate::runner::pipe(File::from(OwnedFd::from(client)), File::from(OwnedFd::from(engine)));
                    if let Some((Some(origin), since)) = &kit {
                        self.record_kit_build(origin, *since);
                    }
                    // docker rmi, docker builder prune: what they freed goes back to the Mac.
                    let path = req.path.trim_matches('/');
                    if (req.method == "DELETE" && path.starts_with("images/")) || path == "build/prune" {
                        self.engine_discard();
                    }
                }
                Done::Closed
            }
            Err(e) => fail(reader.get_ref(), e),
        };
        self.engine_release();
        done
    }

    /// Wait, for up to a minute, until a container that was not running is
    /// started (its start time moves on from `since`) or is removed.
    fn await_start(&self, id: &str, since: Option<SystemTime>) {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut inner = self.inner.lock().unwrap();
        while inner.containers.get(id).is_some_and(|c| c.started == since) && Instant::now() < deadline {
            inner = self.changed.wait_timeout(inner, Duration::from_secs(1)).unwrap().0;
        }
    }

    /// Stream a container's output, and feed it the client's input.
    fn attach(&self, id: &str, req: &Request, reader: BufReader<UnixStream>) -> Done {
        self.touch(id);
        let flag = |name: &str| req.query.get(name).is_some_and(|v| v == "1" || v == "true");
        let (log, tty, since) = {
            let inner = self.inner.lock().unwrap();
            let c = &inner.containers[id];
            (c.log.clone(), c.body["Tty"].as_bool() == Some(true), (c.status != Status::Running).then_some(c.started))
        };
        let from = if flag("logs") { 0 } else { log.len() };
        if !respond_stream(reader.get_ref(), req.header("Upgrade").is_some(), "application/vnd.docker.raw-stream") {
            return Done::Closed;
        }
        let Ok(output) = reader.get_ref().try_clone() else { return Done::Closed };
        let (mut reader, stop) = Input::new(reader);
        if flag("stdin") {
            let api = API.get().unwrap().clone();
            let id = id.to_string();
            std::thread::spawn(move || {
                // Input may arrive before the container starts.
                if let Some(since) = since {
                    api.await_start(&id, since);
                }
                let session = {
                    let inner = api.inner.lock().unwrap();
                    inner
                        .containers
                        .get(&id)
                        .filter(|c| c.status == Status::Running)
                        .and_then(|c| c.session.as_ref()?.try_clone().ok())
                };
                let Some(mut session) = session else { return };
                let mut buf = vec![0u8; 32 * 1024];
                loop {
                    let n = reader.read(&mut buf).unwrap_or(0);
                    if proto::write_frame(&mut session, proto::STDIN, &buf[..n]).is_err() || n == 0 {
                        break;
                    }
                }
            });
        }
        if flag("stream") {
            // Attached to a container that is not running: `docker run` and
            // `docker start -a` do this just before they start it.
            if let Some(since) = since {
                self.await_start(id, since);
            }
            log.stream(from, true, tty, (flag("stdout"), flag("stderr")), &output);
        }
        // The input side lets go of the connection too (see `Input`).
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = output.shutdown(std::net::Shutdown::Both);
        Done::Closed
    }

    /// Run a command in a running container's VM, streaming both ways.
    fn exec_start(&self, exec_id: &str, body: &Value, req: &Request, reader: BufReader<UnixStream>) -> Done {
        let container = self.inner.lock().unwrap().execs.get(exec_id).map(|e| e.container.clone());
        if let Some(container) = container {
            self.touch(&container);
        }
        let found = {
            let mut inner = self.inner.lock().unwrap();
            let exec = inner.execs.get(exec_id).map(|e| (e.container.clone(), e.body.clone()));
            exec.and_then(|(container, config)| {
                let c = inner.containers.get(&container)?;
                let (_, env, cwd) = process_of(c);
                let found = (
                    c.sandbox.clone()?,
                    env,
                    cwd,
                    config,
                    user_of(c),
                    caps_of(c),
                    no_new_privileges(&c.body["HostConfig"]),
                );
                inner.execs.get_mut(exec_id)?.running = true;
                Some(found)
            })
        };
        let Some((sandbox, mut env, cwd, config, user, caps, no_new_privileges)) = found else {
            let body = json!({ "message": "exec: the container is not running" }).to_string();
            respond(reader.get_ref(), 409, "application/json", body.as_bytes(), false);
            return Done::Closed;
        };
        for entry in config["Env"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let (key, value) = entry.split_once('=').unwrap_or((entry, ""));
            env.retain(|(k, _)| k != key);
            env.push((key.to_string(), value.to_string()));
        }
        let tty = config["Tty"].as_bool() == Some(true);
        let request = proto::ExecRequest {
            argv: config["Cmd"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(String::from)).collect(),
            env,
            cwd: Some(config["WorkingDir"].as_str().filter(|w| !w.is_empty()).map_or(cwd, String::from)),
            user: config["User"].as_str().filter(|u| !u.is_empty()).map(String::from).or(user),
            tty: tty.then(|| console_size(&config["ConsoleSize"])),
            no_new_privileges,
            // `exec --privileged` lifts the container's limits for one command.
            caps: caps.filter(|_| config["Privileged"].as_bool() != Some(true)),
            keep: false,
        };
        let detach = body["Detach"].as_bool() == Some(true);
        let wants_input = config["AttachStdin"].as_bool() == Some(true) && !detach;
        let client_out = reader.get_ref().try_clone().ok();
        // Open the session before answering: the client may send a window
        // size the moment it has the answer.
        let session = client::start(&sandbox, &request, wants_input);
        if let (Ok(session), Some(exec)) = (&session, self.inner.lock().unwrap().execs.get_mut(exec_id)) {
            exec.session = session.try_clone().ok();
        }
        if detach {
            respond(reader.get_ref(), 200, "application/json", b"", false);
        } else if !respond_stream(
            reader.get_ref(),
            req.header("Upgrade").is_some(),
            "application/vnd.docker.raw-stream",
        ) {
            return Done::Closed;
        }
        let (input, stop) = Input::new(reader);
        let stdin: Option<Box<dyn Read + Send>> = if wants_input { Some(Box::new(input)) } else { None };
        let code = session.and_then(|session| {
            client::follow(session, stdin, None, |kind, data| {
                if let (false, Some(mut out)) = (detach, client_out.as_ref()) {
                    let mut frame = Vec::with_capacity(data.len() + 8);
                    if !tty {
                        frame.extend_from_slice(&[if kind == proto::STDERR { 2 } else { 1 }, 0, 0, 0]);
                        frame.extend_from_slice(&(data.len() as u32).to_be_bytes());
                    }
                    frame.extend_from_slice(data);
                    let _ = out.write_all(&frame);
                }
            })
        });
        if let (Err(e), false, Some(mut out)) = (&code, detach, client_out.as_ref()) {
            let message = format!("portal: {e}\n");
            let mut frame = vec![2, 0, 0, 0];
            frame.extend_from_slice(&(message.len() as u32).to_be_bytes());
            let _ = out.write_all(&[&frame[..], message.as_bytes()].concat());
        }
        if let Some(exec) = self.inner.lock().unwrap().execs.get_mut(exec_id) {
            exec.running = false;
            exec.session = None;
            exec.exit_code = code.map_or(126, i64::from);
        }
        // The input side lets go of the connection too (see `Input`).
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(out) = client_out {
            let _ = out.shutdown(std::net::Shutdown::Both);
        }
        Done::Closed
    }

    /// `docker stats`: what a container's VM is using, once or every second
    /// until the client leaves or the container is removed. A container
    /// that is not running reports zeros.
    fn stats(
        &self,
        id: &str,
        query: &HashMap<String, String>,
        reader: BufReader<UnixStream>,
    ) -> (Done, Option<BufReader<UnixStream>>) {
        self.measure(query, reader, || {
            let inner = self.inner.lock().unwrap();
            let c = inner.containers.get(id)?;
            // A sleeping stack is not woken to be measured.
            let sandbox =
                c.sandbox.clone().filter(|target| c.status == Status::Running && !c.paused && !asleep(target));
            Some((json!({ "id": id, "name": format!("/{}", c.name) }), sandbox))
        })
    }

    /// `GET /portal/stacks/<project>/stats`: a stack's VM as a whole, in
    /// the form of a container's stats, with what sets it apart: `Asleep`,
    /// `Vm`, and `Cells`, the containers that share it (a stack's container
    /// may have a VM of its own, which these figures leave out).
    fn stack_stats(
        &self,
        project: &str,
        query: &HashMap<String, String>,
        reader: BufReader<UnixStream>,
    ) -> (Done, Option<BufReader<UnixStream>>) {
        self.measure(query, reader, || {
            let inner = self.inner.lock().unwrap();
            let pod = inner.pods.get(project).filter(|pod| !pod.vm.is_empty())?;
            let cells: Vec<&str> = pod.cells.iter().map(|(id, _)| id.as_str()).collect();
            let sleeping = asleep(&pod.vm);
            // The ceiling it has, and the one it would get if it started now.
            let members = inner.containers.values().filter(|c| c.body["Labels"]["com.docker.compose.project"] == project && stack_of(c).is_some());
            let (next, next_source) = stack_ceiling(project, members.map(|c| &c.body));
            let extra = json!({
                "name": project, "Vm": pod.vm, "Asleep": sleeping, "Cells": cells,
                "Ceiling": { "MB": pod.memory_mb, "Source": pod.memory_source, "NextMB": next, "NextSource": next_source },
            });
            Some((extra, (!sleeping).then(|| pod.vm.clone())))
        })
    }

    /// Stats as Docker streams them, a sample a second (or one), of what
    /// `target` names: fields to add, and the sandbox to ask, when it can be
    /// asked. It ends when `target` names nothing.
    fn measure(
        &self,
        query: &HashMap<String, String>,
        reader: BufReader<UnixStream>,
        target: impl Fn() -> Option<(Value, Option<String>)>,
    ) -> (Done, Option<BufReader<UnixStream>>) {
        let flag = |name: &str, default: bool| query.get(name).map_or(default, |v| v == "1" || v == "true");
        let (stream, one_shot) = (flag("stream", true), flag("one-shot", false));
        // (CPU use, when it was read) of the sample before, which a client
        // needs to turn running totals into a percentage.
        let mut before: Option<(Value, String)> = None;
        let mut sample = || -> Option<Value> {
            let (extra, sandbox) = target()?;
            let used = sandbox
                .and_then(|sandbox| client::control_reply(&sandbox, "stats").ok())
                .map(|reply| String::from_utf8_lossy(&reply).into_owned());
            let mut now = usage(used.as_deref().unwrap_or(""));
            let read = rfc3339(SystemTime::now());
            let (cpu, at) = before.take().unwrap_or((usage("")["cpu_stats"].clone(), "0001-01-01T00:00:00Z".into()));
            before = used.is_some().then(|| (now["cpu_stats"].clone(), read.clone()));
            now["precpu_stats"] = cpu;
            now["preread"] = json!(at);
            now["read"] = json!(read);
            for (key, value) in extra.as_object().into_iter().flatten() {
                now[key] = value.clone();
            }
            Some(now)
        };
        if !stream {
            // One answer; unless asked not to wait, it follows a first
            // sample by a second so that it can carry a CPU percentage.
            let mut first = sample();
            if !one_shot && first.is_some() {
                std::thread::sleep(Duration::from_secs(1));
                first = sample();
            }
            return match first {
                Some(value) => (Done::Reply(200, value), Some(reader)),
                None => (Done::Reply(404, json!({ "message": "No such container or stack" })), Some(reader)),
            };
        }
        let mut out = reader.get_ref();
        if respond_stream(out, false, "application/json") {
            while let Some(value) = sample() {
                if out.write_all(format!("{value}\n").as_bytes()).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        (Done::Closed, None)
    }

    /// `docker top`: the processes in a container's VM, in the columns of
    /// `ps -ef`. Other `ps` options are not followed.
    fn top(&self, key: &str) -> Reply {
        let sandbox = {
            let inner = self.inner.lock().unwrap();
            let id = inner.resolve(key).ok_or(not_found(key))?;
            let c = &inner.containers[&id];
            if c.paused {
                return Err((409, format!("container {key} is paused")));
            }
            c.sandbox
                .clone()
                .filter(|_| c.status == Status::Running)
                .ok_or((409, format!("container {key} is not running")))?
        };
        let listed = client::control_reply(&sandbox, "top").map_err(|e| (500, e))?;
        let rows: Vec<Value> = String::from_utf8_lossy(&listed)
            .lines()
            .filter_map(|line| {
                let f: Vec<&str> = line.splitn(8, '\t').collect();
                let number = |i: usize| f[i].parse::<u64>().unwrap_or(0);
                (f.len() == 8).then(|| {
                    let spent = number(6);
                    let time = format!("{:02}:{:02}:{:02}", spent / 3600, spent / 60 % 60, spent % 60);
                    json!([f[0], f[1], f[2], f[3], started(number(4)), terminal(number(5)), time, f[7]])
                })
            })
            .collect();
        Ok((200, json!({ "Titles": ["UID", "PID", "PPID", "C", "STIME", "TTY", "TIME", "CMD"], "Processes": rows })))
    }

    fn events(&self, reader: BufReader<UnixStream>) -> Done {
        let (tx, rx) = mpsc::channel::<String>();
        self.inner.lock().unwrap().events.push(tx);
        let mut out = reader.get_ref();
        if respond_stream(out, false, "application/json") {
            for line in rx {
                if out.write_all(line.as_bytes()).is_err() {
                    break;
                }
            }
        }
        Done::Closed
    }

    /// Reach a stopped container's files for `docker cp`: its VM, booted
    /// from a copy of its root disk with its folders, files and volumes, but
    /// no network, tmpfs (empty once it stopped, as with Docker) or command.
    /// A start or removal of the container waits until the visit ends.
    /// None: it is running after all, started while the copy was on its way.
    fn visit(self: &Arc<Self>, id: &str) -> Result<Option<Visit>, Fail> {
        let (body, image_id, arch, image) = {
            let mut inner = self.inner.lock().unwrap();
            while inner.busy.contains(&id.to_string()) {
                inner = self.changed.wait(inner).unwrap();
            }
            let c = inner.containers.get(id).ok_or(not_found(id))?;
            if c.status == Status::Running {
                return Ok(None);
            }
            let found = (c.body.clone(), c.image_id.clone(), c.arch.clone(), c.image.clone());
            inner.busy.push(id.to_string());
            found
        };
        let done = |why: Fail| {
            self.inner.lock().unwrap().busy.retain(|other| other != id);
            self.changed.notify_all();
            why
        };
        // One that never ran gets its root disk now, as a start would.
        let disk = container_dir(id).join("rootfs.img");
        if !disk.exists() {
            self.rootfs(&image_id, &arch, &image)
                .and_then(|image_disk| daemon::clone_file(&image_disk, &disk))
                .map_err(|e| done((500, e)))?;
        }
        let copy = disk.with_extension("cp");
        let _ = std::fs::remove_file(&copy);
        daemon::clone_file(&disk, &copy).map_err(|e| done((500, e)))?;
        let (sandbox, _) = self.boot(id, &body, &copy, &arch, false, &[], false).map_err(|e| {
            let _ = std::fs::remove_file(&copy);
            done(e)
        })?;
        let visit = Visit { api: self.clone(), id: id.to_string(), sandbox, disk: copy, keep: false };
        if body["HostConfig"]["ReadonlyRootfs"].as_bool() == Some(true) {
            client::control(&visit.sandbox, "readonly").map_err(|e| (500, e))?;
        }
        Ok(Some(visit))
    }

    /// `docker cp`: describe a path in a running container (HEAD), send it
    /// as a tar archive (GET), or unpack one into a folder (PUT). The
    /// archive is made and unpacked by the container's own `tar`, run as
    /// root, so an image without one cannot be copied to or from.
    fn archive(
        &self,
        req: &Request,
        key: &str,
        mut reader: BufReader<UnixStream>,
    ) -> (Done, Option<BufReader<UnixStream>>) {
        self.touch(key);
        let fail = |status: u16, why: String, reader| (Done::Reply(status, json!({ "message": why })), Some(reader));
        let path = req.query.get("path").cloned().unwrap_or_default();
        // The body of a PUT has to be taken off the connection whatever happens next.
        let sent = match req.method.as_str() {
            "PUT" => match read_body(req, &mut reader, 512 << 20) {
                Some(body) => body,
                None => return (Done::Closed, None),
            },
            _ => Vec::new(),
        };
        let found = {
            let inner = self.inner.lock().unwrap();
            inner.resolve(key).map(|id| {
                let c = &inner.containers[&id];
                (
                    id.clone(),
                    c.sandbox.clone().filter(|_| c.status == Status::Running),
                    c.paused,
                    caps_of(c),
                    no_new_privileges(&c.body["HostConfig"]),
                )
            })
        };
        let (id, running, caps, no_new_privileges) = match found {
            None => return fail(404, format!("No such container: {key}"), reader),
            Some((_, _, true, _, _)) => {
                return fail(
                    409,
                    format!("Container {key} is paused, unpause the container before copying files"),
                    reader,
                );
            }
            Some((id, running, false, caps, nnp)) => (id, running, caps, nnp),
        };
        if !path.starts_with('/') || path.contains('\n') {
            return fail(400, format!("invalid path: {path}"), reader);
        }
        // A stopped container's files are reached through its VM, booted
        // for the copy; dropping the visit takes that VM down.
        let mut visit = None;
        let sandbox = match running {
            Some(sandbox) => sandbox,
            None => match API.get().unwrap().visit(&id) {
                Ok(Some(found)) => visit.insert(found).sandbox.clone(),
                // It started meanwhile: the copy goes to it as it runs.
                Ok(None) => match self
                    .inner
                    .lock()
                    .unwrap()
                    .containers
                    .get(&id)
                    .and_then(|c| c.sandbox.clone().filter(|_| c.status == Status::Running && !c.paused))
                {
                    Some(sandbox) => sandbox,
                    None => {
                        return fail(409, format!("Container {key} changed state during the copy; try again"), reader);
                    }
                },
                Err((status, why)) => return fail(status, why, reader),
            },
        };
        let stat = |path: &str| {
            client::control_reply(&sandbox, &format!("stat\n{path}"))
                .map(|reply| String::from_utf8_lossy(&reply).into_owned())
        };
        let described = match stat(&path) {
            Ok(text) if !text.is_empty() => text,
            Ok(_) => return fail(404, format!("Could not find the file {path} in container {key}"), reader),
            Err(e) => return fail(500, e, reader),
        };
        if !["/bin/tar", "/usr/bin/tar", "/usr/local/bin/tar", "/sbin/tar"]
            .iter()
            .any(|tar| stat(tar).is_ok_and(|t| !t.is_empty()))
        {
            return fail(
                501,
                "this container's image has no tar program, which Portal needs to copy files".into(),
                reader,
            );
        }
        let run = |argv: &[&str], input: Option<Vec<u8>>, mut output: &UnixStream| {
            // The container's own tar, with no more rights than the container has.
            let request = proto::ExecRequest {
                argv: argv.iter().map(|word| word.to_string()).collect(),
                caps,
                no_new_privileges,
                ..Default::default()
            };
            let input = input.map(|bytes| Box::new(std::io::Cursor::new(bytes)) as Box<dyn Read + Send>);
            let mut errors = Vec::new();
            let code =
                client::exec(&sandbox, &request, input, Some(Duration::from_secs(600)), |kind, data| match kind {
                    proto::STDOUT => drop(output.write_all(data)),
                    _ => errors.extend_from_slice(&data[..data.len().min(4096usize.saturating_sub(errors.len()))]),
                });
            (code, String::from_utf8_lossy(&errors).trim().to_string())
        };
        if req.method == "PUT" {
            return match run(&["tar", "-xf", "-", "-C", &path], Some(sent), reader.get_ref()) {
                (Ok(0), _) => {
                    // What was copied into a stopped container stays.
                    if let Some(visit) = visit.as_mut() {
                        visit.keep = true;
                    }
                    (Done::Reply(200, Value::Null), Some(reader))
                }
                (Ok(_), why) => fail(400, format!("cannot unpack into {path}: {why}"), reader),
                (Err(e), _) => fail(500, e, reader),
            };
        }
        // Docker's description of the path: Go's file mode, which keeps the
        // permission bits and flags folders and links in its top bits.
        let mut fields = described.splitn(4, ' ');
        let mut number = |radix| fields.next().and_then(|field| u64::from_str_radix(field, radix).ok()).unwrap_or(0);
        let (size, unix_mode, modified) = (number(10), number(8), number(10));
        let link = fields.next().unwrap_or("");
        let trimmed = path.trim_end_matches('/');
        let (parent, name) = match trimmed.rsplit_once('/') {
            Some((parent, name)) if !name.is_empty() => (if parent.is_empty() { "/" } else { parent }, name),
            _ => ("/", "."),
        };
        let kind = match unix_mode & 0o170000 {
            0o040000 => 1u64 << 31,
            0o120000 => 1 << 27,
            _ => 0,
        };
        let description = json!({
            "name": if name == "." { "/" } else { name }, "size": size, "mode": (unix_mode & 0o777) | kind,
            "mtime": rfc3339(UNIX_EPOCH + Duration::from_secs(modified)), "linkTarget": link,
        });
        let head = format!(
            "HTTP/1.1 200 OK\r\nApi-Version: {API_VERSION}\r\nContent-Type: application/x-tar\r\nX-Docker-Container-Path-Stat: {}\r\n{}\r\n",
            base64(description.to_string().as_bytes()),
            if req.method == "HEAD" { "Content-Length: 0\r\n" } else { "Connection: close\r\n" },
        );
        if reader.get_ref().write_all(head.as_bytes()).is_err() {
            return (Done::Closed, None);
        }
        if req.method == "HEAD" {
            return (Done::Reply(0, Value::Null), Some(reader));
        }
        let (code, why) = run(&["tar", "-cf", "-", "-C", parent, name], None, reader.get_ref());
        if code != Ok(0) {
            eprintln!("[docker] archive of {path}: {code:?} {why}");
        }
        (Done::Closed, None)
    }

    fn route(
        self: &Arc<Self>,
        req: &Request,
        body: Value,
        reader: BufReader<UnixStream>,
    ) -> (Done, Option<BufReader<UnixStream>>) {
        let segments: Vec<&str> = req.path.trim_matches('/').split('/').collect();
        let method = req.method.as_str();
        let filters =
            || -> Value { req.query.get("filters").and_then(|f| serde_json::from_str(f).ok()).unwrap_or(json!({})) };
        let resolve = |key: &str| self.inner.lock().unwrap().resolve(key).ok_or(not_found(key));
        let reply: Reply = match (method, &segments[..]) {
            ("GET" | "HEAD", ["_ping"]) => {
                respond(reader.get_ref(), 200, "text/plain; charset=utf-8", b"OK", method == "HEAD");
                return (Done::Reply(0, Value::Null), Some(reader));
            }
            ("GET", ["version"]) => Ok((
                200,
                json!({
                    "Platform": { "Name": "Portal" }, "Version": "29.0.0", "ApiVersion": API_VERSION, "MinAPIVersion": "1.24",
                    "Os": "linux", "Arch": "arm64", "KernelVersion": "6.18", "GoVersion": "none", "GitCommit": "portal",
                    "Components": [{ "Name": "Engine", "Version": "29.0.0", "Details": { "ApiVersion": API_VERSION, "MinAPIVersion": "1.24", "Os": "linux", "Arch": "arm64" } }],
                }),
            )),
            ("GET", ["info"]) => {
                let inner = self.inner.lock().unwrap();
                let running = inner.containers.values().filter(|c| c.status == Status::Running).count();
                Ok((
                    200,
                    json!({
                        "ID": "portal", "Name": "portal", "Containers": inner.containers.len(), "ContainersRunning": running,
                        "ContainersPaused": inner.containers.values().filter(|c| c.paused).count(), "ContainersStopped": inner.containers.len() - running, "Images": 0,
                        "Driver": "portal-vm", "DriverStatus": [["Isolation", "one VM per container"]],
                        "OperatingSystem": "Portal", "OSType": "linux", "Architecture": "aarch64", "KernelVersion": "6.18",
                        "NCPU": std::thread::available_parallelism().map_or(1, |n| n.get()), "MemTotal": 0,
                        "ServerVersion": "29.0.0", "CgroupDriver": "none", "CgroupVersion": "2", "DockerRootDir": paths::home(),
                        "Plugins": { "Volume": ["local"], "Network": ["bridge", "host", "null"], "Log": ["json-file"] },
                        "SecurityOptions": [], "Runtimes": {}, "DefaultRuntime": "portal-vm", "Swarm": { "LocalNodeState": "inactive" },
                        "IndexServerAddress": "https://index.docker.io/v1/", "RegistryConfig": { "IndexConfigs": {} }, "Warnings": [],
                    }),
                ))
            }
            ("GET", ["events"]) => return (self.events(reader), None),
            // Portal's own: the stacks' VMs, and sleep on demand.
            ("GET", ["portal", "stacks"]) => Ok((200, self.stacks())),
            ("GET", ["portal", "builds"]) => Ok((200, builds())),
            ("GET", ["portal", "rules"]) => Ok((
                200,
                std::fs::read(paths::home().join("rules.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .map_or_else(rules::defaults, rules::with_new_kinds),
            )),
            ("PUT", ["portal", "rules"]) => match rules::Rules::parse(&body) {
                Ok(_) => {
                    write_json(&paths::home().join("rules.json"), &body);
                    Ok((200, body.clone()))
                }
                Err(e) => Err((400, e)),
            },
            // What the rules would do now; with images=1, the images too
            // (the engine is started for it).
            ("GET" | "POST", ["portal", "cleanup"]) => (|| {
                let images = req.query.get("images").is_some_and(|v| v == "1" || v == "true");
                if images {
                    self.engine_acquire().map_err(|e| (500, e))?;
                    self.engine_release();
                }
                if method == "POST" {
                    return Ok((200, json!(self.clean(images))));
                }
                let (steps, checked) = self.cleanup_plan(images);
                Ok((
                    200,
                    json!({ "Steps": steps.iter().map(rules::Step::to_json).collect::<Vec<_>>(), "ImagesChecked": checked }),
                ))
            })(),
            ("GET", ["portal", "cleanup", "log"]) => Ok((200, cleanup_log(200))),
            ("GET", ["portal", "stacks", project, "stats"]) => return self.stack_stats(project, &req.query, reader),
            ("GET", ["portal", "settings"]) => Ok((200, self.settings_view())),
            ("PUT", ["portal", "settings"]) => self.change_settings(None, &body),
            ("PUT", ["portal", "stacks", project, "settings"]) => self.change_settings(Some(project), &body),
            ("POST", ["portal", "stacks", project, "restart"]) => {
                self.restart_stack(project).map(|()| (204, Value::Null))
            }
            ("POST", ["portal", "stacks", project, op @ ("sleep" | "wake")]) => {
                let done = if *op == "sleep" { self.sleep_stack(project) } else { self.wake_stack(project) };
                done.map(|()| (204, Value::Null)).map_err(|e| (404, e))
            }

            ("POST", ["containers", "create"]) => self.create(&req.query, body, req.origin()),
            ("GET", ["containers", "json"]) => self.list(&req.query),
            ("POST", ["containers", "prune"]) => only_filters(&filters(), &["label", "label!"]).map(|()| {
                let wanted = filters();
                let stopped: Vec<String> = {
                    let inner = self.inner.lock().unwrap();
                    inner
                        .containers
                        .values()
                        .filter(|c| {
                            c.status != Status::Running
                                && passes(&wanted, |_, value| label_matches(&Value::Object(labels(c)), value))
                        })
                        .map(|c| c.id.clone())
                        .collect()
                };
                let deleted: Vec<&String> =
                    stopped.iter().filter(|id| self.remove(id, &HashMap::new()).is_ok()).collect();
                (200, json!({ "ContainersDeleted": deleted, "SpaceReclaimed": 0 }))
            }),
            ("GET", ["containers", key, "json"]) => resolve(key).map(|id| {
                let inner = self.inner.lock().unwrap();
                (200, inner.with_network_ids(inspect(&inner.containers[&id])))
            }),
            ("POST", ["containers", key, "start"]) => {
                self.started_by(key, req.origin());
                self.start(key)
            }
            ("POST", ["containers", key, "stop"]) => self.stop(key, &req.query),
            ("POST", ["containers", key, "restart"]) => self.restart(key, &req.query),
            ("POST", ["containers", key, "rename"]) => resolve(key).and_then(|id| {
                let name = req.query.get("name").map(|n| n.trim_start_matches('/').to_string()).unwrap_or_default();
                if name.is_empty() || !paths::is_safe_name(&name) {
                    return Err((400, format!("invalid container name: {name}")));
                }
                {
                    let mut inner = self.inner.lock().unwrap();
                    if inner.containers.values().any(|c| c.name == name && c.id != id) {
                        return Err((409, format!("Conflict. The container name \"/{name}\" is already in use.")));
                    }
                    let c = inner.containers.get_mut(&id).unwrap();
                    c.name = name;
                    c.save();
                    let inner = &mut *inner;
                    emit(&mut inner.events, "rename", &inner.containers[&id]);
                }
                self.refresh_hosts();
                Ok((204, Value::Null))
            }),
            ("HEAD" | "GET" | "PUT", ["containers", key, "archive"]) => return self.archive(req, key, reader),
            ("POST", ["containers", key, "kill"]) => {
                self.signal(key, req.query.get("signal").map_or(libc::SIGKILL, |s| signal_number(s)))
            }
            ("POST", ["containers", key, "wait"]) => match resolve(key) {
                Ok(id) => {
                    self.wait(&id, &req.query, reader.get_ref());
                    return (Done::Closed, None);
                }
                Err(e) => Err(e),
            },
            ("POST", [kind @ ("containers" | "exec"), key, "resize"]) => {
                let size = |name: &str| req.query.get(name).and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
                // Written after the lock is released: a guest that is slow to
                // read must not hold everyone else up.
                let session = {
                    let inner = self.inner.lock().unwrap();
                    match *kind {
                        "exec" => {
                            inner.execs.get(*key).and_then(|e| e.session.as_ref()).and_then(|s| s.try_clone().ok())
                        }
                        _ => inner
                            .resolve(key)
                            .and_then(|id| inner.containers[&id].session.as_ref().and_then(|s| s.try_clone().ok())),
                    }
                };
                if let (Some(mut session), true) = (session, size("h") > 0 && size("w") > 0) {
                    let _ =
                        proto::write_frame(&mut session, proto::RESIZE, &proto::resize_payload(size("h"), size("w")));
                }
                Ok((200, Value::Null))
            }
            ("DELETE", ["containers", key]) => self.remove(key, &req.query),
            ("POST", ["containers", key, "attach"]) => match resolve(key) {
                Ok(id) => return (self.attach(&id, req, reader), None),
                Err(e) => Err(e),
            },
            ("GET", ["containers", key, "logs"]) => match resolve(key) {
                Ok(id) => {
                    let flag = |name: &str| req.query.get(name).is_some_and(|v| v == "1" || v == "true");
                    let (log, tty) = {
                        let inner = self.inner.lock().unwrap();
                        (inner.containers[&id].log.clone(), inner.containers[&id].body["Tty"].as_bool() == Some(true))
                    };
                    let kinds = (flag("stdout"), flag("stderr"));
                    // `--tail N`: the last N lines; "all", or none given, is everything.
                    let start = match req
                        .query
                        .get("tail")
                        .map(String::as_str)
                        .filter(|t| *t != "all")
                        .map(str::parse::<i64>)
                    {
                        Some(Ok(lines)) if lines >= 0 => log.tail(lines as usize, kinds),
                        _ => (0, 0),
                    };
                    // `-t`, `--since` and `--until` (the CLI sends times as
                    // seconds since 1970; 0 means none).
                    let time = |name: &str| req.query.get(name).and_then(|t| unix_nanos(t)).filter(|t| *t > 0);
                    let window = Window {
                        timestamps: flag("timestamps"),
                        since: time("since").unwrap_or(0),
                        until: time("until"),
                    };
                    if respond_stream(reader.get_ref(), false, "application/vnd.docker.multiplexed-stream") {
                        log.stream_at(start, flag("follow"), tty, kinds, window, reader.get_ref());
                    }
                    return (Done::Closed, None);
                }
                Err(e) => Err(e),
            },
            ("GET", ["containers", key, "stats"]) => match resolve(key) {
                Ok(id) => return self.stats(&id, &req.query, reader),
                Err(e) => Err(e),
            },
            ("GET", ["containers", key, "top"]) => self.top(key),
            ("POST", ["containers", key, action @ ("pause" | "unpause")]) => self.pause(key, *action == "pause"),
            ("POST", ["containers", key, "exec"])
                if resolve(key).is_ok_and(|id| self.inner.lock().unwrap().containers[&id].paused) =>
            {
                Err((409, format!("Container {key} is paused, unpause the container before exec")))
            }
            ("POST", ["containers", key, "exec"]) => resolve(key).map(|container| {
                let id = random_hex(32);
                self.inner
                    .lock()
                    .unwrap()
                    .execs
                    .insert(id.clone(), ExecState { container, body, running: false, exit_code: 0, session: None });
                (201, json!({ "Id": id }))
            }),
            ("POST", ["exec", id, "start"]) => return (self.exec_start(id, &body, req, reader), None),
            ("GET", ["exec", id, "json"]) => match self.inner.lock().unwrap().execs.get(*id) {
                Some(exec) => Ok((
                    200,
                    json!({
                        "ID": id, "Running": exec.running, "ExitCode": exec.exit_code, "ContainerID": exec.container,
                        "ProcessConfig": { "tty": exec.body["Tty"], "entrypoint": exec.body["Cmd"][0], "arguments": [] },
                        "OpenStdin": exec.body["AttachStdin"], "OpenStdout": true, "OpenStderr": true, "Pid": 0,
                    }),
                )),
                None => Err((404, format!("No such exec instance: {id}"))),
            },

            ("GET", ["networks"]) => {
                only_filters(&filters(), &["name", "id", "label", "label!", "driver", "scope", "type", "dangling"])
                    .map(|()| (200, Value::Array(self.networks(&filters()))))
            }
            ("POST", ["networks", "create"]) => {
                let name = body["Name"].as_str().unwrap_or("").to_string();
                if self.network(&name).is_some() {
                    Err((409, format!("network with name {name} already exists")))
                } else {
                    let id = random_hex(32);
                    let mut network = builtin_network(&name);
                    network["Id"] = json!(id);
                    network["Driver"] = json!("bridge");
                    network["Created"] = json!(rfc3339(SystemTime::now()));
                    network["Labels"] = json!(body["Labels"].as_object().cloned().unwrap_or_default());
                    network["Attachable"] = json!(body["Attachable"].as_bool().unwrap_or(false));
                    network["Internal"] = json!(body["Internal"].as_bool().unwrap_or(false));
                    let mut inner = self.inner.lock().unwrap();
                    // Every network is its own segment with its own range:
                    // the first one no other network has.
                    let range = |n: u8| format!("10.89.{n}.0/24");
                    let free = (1..=255u8).find(|&n| {
                        inner.networks.values().all(|other| other["IPAM"]["Config"][0]["Subnet"] != range(n).as_str())
                    });
                    match free {
                        Some(n) => {
                            network["IPAM"]["Config"] = json!([{ "Subnet": range(n) }]);
                            inner.networks.insert(id.clone(), network);
                            inner.save_networks();
                            Ok((201, json!({ "Id": id, "Warning": "" })))
                        }
                        None => Err((500, "no address range left for another network".into())),
                    }
                }
            }
            // Networks made by the user that no container is on.
            ("POST", ["networks", "prune"]) => only_filters(&filters(), &["label", "label!"]).map(|()| {
                let wanted = filters();
                let mut inner = self.inner.lock().unwrap();
                let used: Vec<String> =
                    inner.containers.values().flat_map(|c| networks_of(c).into_iter().map(|(name, _)| name)).collect();
                let idle: Vec<(String, String)> = inner
                    .networks
                    .iter()
                    .filter(|(_, n)| passes(&wanted, |_, value| label_matches(&n["Labels"], value)))
                    .map(|(id, n)| (id.clone(), n["Name"].as_str().unwrap_or("").to_string()))
                    .filter(|(id, name)| !used.contains(id) && !used.contains(name))
                    .collect();
                for (id, _) in &idle {
                    inner.networks.remove(id);
                }
                inner.save_networks();
                (200, json!({ "NetworksDeleted": idle.into_iter().map(|(_, name)| name).collect::<Vec<_>>() }))
            }),
            ("GET", ["networks", key]) => {
                self.network(key).map(|n| (200, n)).ok_or((404, format!("network {key} not found")))
            }
            ("DELETE", ["networks", key]) => match self.network(key) {
                Some(n) => {
                    let mut inner = self.inner.lock().unwrap();
                    let on_it = |c: &Container| {
                        networks_of(c).keys().any(|name| n["Name"] == name.as_str() || n["Id"] == name.as_str())
                    };
                    if let Some(c) = inner.containers.values().find(|c| c.status == Status::Running && on_it(c)) {
                        return (
                            Done::Reply(
                                409,
                                json!({ "message": format!("network {key} is in use by container {}", c.name) }),
                            ),
                            Some(reader),
                        );
                    }
                    inner.networks.remove(n["Id"].as_str().unwrap_or(""));
                    inner.save_networks();
                    Ok((204, Value::Null))
                }
                None => Err((404, format!("network {key} not found"))),
            },
            // A stopped container's networks are what its next start joins;
            // a running one joins or leaves at once (see `network_live`).
            ("POST", ["networks", key, action @ ("connect" | "disconnect")]) => {
                let container = body["Container"].as_str().unwrap_or("");
                match (self.network(key), resolve(container)) {
                    (None, _) => Err((404, format!("network {key} not found"))),
                    (_, Err(e)) => Err(e),
                    (Some(network), Ok(id)) => {
                        let name = network["Name"].as_str().unwrap_or(key).to_string();
                        let mut inner = self.inner.lock().unwrap();
                        let c = inner.containers.get_mut(&id).unwrap();
                        if c.status == Status::Running {
                            drop(inner);
                            self.network_live(&id, &network, *action == "connect", &body["EndpointConfig"])
                        } else {
                            let mut endpoints = networks_of(c);
                            endpoints.retain(|existing, _| *existing != name && existing != key);
                            if *action == "connect" {
                                let endpoint = &body["EndpointConfig"];
                                endpoints.insert(name, if endpoint.is_object() { endpoint.clone() } else { json!({}) });
                            }
                            c.body["NetworkingConfig"]["EndpointsConfig"] = Value::Object(endpoints);
                            c.save();
                            Ok((200, Value::Null))
                        }
                    }
                }
            }

            ("GET", ["volumes"]) => {
                only_filters(&filters(), &["name", "label", "label!", "driver", "dangling"]).map(|()| {
                    let wanted = filters();
                    let used: Vec<String> =
                        self.inner.lock().unwrap().containers.values().flat_map(volumes_of).collect();
                    let volumes: Vec<Value> = std::fs::read_dir(paths::home().join("volumes"))
                        .into_iter()
                        .flatten()
                        .flatten()
                        .filter_map(|e| volume(&e.file_name().to_string_lossy()))
                        .map(|mut v| {
                            v["UsageData"]["RefCount"] =
                                json!(used.iter().filter(|name| v["Name"] == name.as_str()).count());
                            v
                        })
                        .filter(|v| {
                            passes(&wanted, |key, value| match key {
                                "name" => v["Name"].as_str().is_some_and(|n| n.contains(value)),
                                "label" => label_matches(&v["Labels"], value),
                                "driver" => v["Driver"] == value,
                                "dangling" => is_true(value) == (v["UsageData"]["RefCount"] == 0),
                                _ => false,
                            })
                        })
                        .collect();
                    (200, json!({ "Volumes": volumes, "Warnings": [] }))
                })
            }
            ("POST", ["volumes", "create"]) => {
                let name = body["Name"].as_str().filter(|n| !n.is_empty()).map_or(random_hex(32), String::from);
                if !paths::is_safe_name(&name) {
                    Err((400, format!("invalid volume name: {name}")))
                } else {
                    let dir = volume_dir(&name);
                    let made = std::fs::create_dir_all(&dir).and_then(|()| {
                        if dir.join("meta.json").exists() {
                            return Ok(());
                        }
                        let by = req.origin();
                        std::fs::write(
                            dir.join("meta.json"),
                            json!({ "Labels": body["Labels"], "CreatedBy": by.as_ref().map(Origin::to_json) })
                                .to_string(),
                        )
                    });
                    match made {
                        Ok(()) => Ok((201, volume(&name).unwrap_or(Value::Null))),
                        Err(e) => Err((500, e.to_string())),
                    }
                }
            }
            // Volumes no container mounts: those Docker named itself, or
            // with the filter all=true the named ones too.
            ("POST", ["volumes", "prune"]) => only_filters(&filters(), &["all", "label", "label!"]).map(|()| {
                let wanted = filters();
                let all = filter_values(&wanted, "all").iter().any(|v| is_true(v));
                let used: Vec<String> = self.inner.lock().unwrap().containers.values().flat_map(volumes_of).collect();
                let (mut deleted, mut reclaimed) = (Vec::new(), 0);
                for entry in std::fs::read_dir(paths::home().join("volumes")).into_iter().flatten().flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let anonymous = name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit());
                    let Some(v) = volume(&name).filter(|v| {
                        (all || anonymous)
                            && !used.contains(&name)
                            && passes(&wanted, |key, value| key != "label" || label_matches(&v["Labels"], value))
                    }) else {
                        continue;
                    };
                    if std::fs::remove_dir_all(volume_dir(&name)).is_ok() {
                        reclaimed += v["UsageData"]["Size"].as_u64().unwrap_or(0);
                        deleted.push(name);
                    }
                }
                (200, json!({ "VolumesDeleted": deleted, "SpaceReclaimed": reclaimed }))
            }),
            ("GET", ["volumes", name]) => {
                volume(name).map(|v| (200, v)).ok_or((404, format!("get {name}: no such volume")))
            }
            ("DELETE", ["volumes", name]) if !self.released(name) => {
                Err((409, format!("remove {name}: volume is in use")))
            }
            ("DELETE", ["volumes", name]) => match volume(name) {
                Some(_) => std::fs::remove_dir_all(volume_dir(name))
                    .map(|()| (204, Value::Null))
                    .map_err(|e| (500, e.to_string())),
                None => Err((404, format!("get {name}: no such volume"))),
            },

            // The image engine knows of no containers, so what is in use
            // is decided here: by its own lights every image is unused.
            ("POST", ["images", "prune"]) => self.prune_images(&filters()),
            ("DELETE", ["images", reference @ ..])
                if !req.query.get("force").is_some_and(|v| v == "1" || v == "true")
                    && self.image_user(&reference.join("/")).is_some() =>
            {
                let reference = reference.join("/");
                Err((
                    409,
                    format!(
                        "conflict: unable to remove {reference}: image is being used by container {}",
                        self.image_user(&reference).unwrap_or_default()
                    ),
                ))
            }
            ("GET" | "POST" | "DELETE" | "PUT", ["containers", ..]) | (_, ["exec", ..]) => {
                Err((501, format!("{method} {} is not supported by Portal yet", req.path)))
            }
            // Images, builds, registries and the rest belong to the image engine.
            _ => return (self.pass_through(req, reader), None),
        };
        match reply {
            Ok((status, value)) => (Done::Reply(status, value), Some(reader)),
            Err((status, message)) => (Done::Reply(status, json!({ "message": message })), Some(reader)),
        }
    }
}

fn connection(api: Arc<Api>, stream: UnixStream) {
    let peer = origin::peer_pid(&stream);
    let mut reader = BufReader::new(stream);
    loop {
        let Some(mut req) = read_request(&mut reader) else { return };
        req.peer = peer;
        // Bodies of requests answered here are small JSON documents; anything
        // passed through is streamed, body and all, without being read.
        let local = !matches!(
            req.path.trim_matches('/').split('/').next(),
            Some(
                "images"
                    | "build"
                    | "session"
                    | "grpc"
                    | "auth"
                    | "distribution"
                    | "commit"
                    | "system"
                    | "plugins"
                    | "swarm"
                    | "nodes"
                    | "services"
                    | "tasks"
                    | "secrets"
                    | "configs"
            )
        );
        let mut body = Value::Null;
        if local && !req.path.ends_with("/archive") {
            let length = req.header("Content-Length").and_then(|l| l.parse::<usize>().ok()).unwrap_or(0);
            if length > 16 << 20 {
                return;
            }
            let mut raw = vec![0u8; length];
            if reader.read_exact(&mut raw).is_err() {
                return;
            }
            body = serde_json::from_slice(&raw).unwrap_or(Value::Null);
        }
        let trace = std::env::var_os("PORTAL_API_TRACE").is_some();
        if trace {
            eprintln!("[api] {} {} {:?}", req.method, req.path, req.query);
        }
        let began = Instant::now();
        let routed = api.route(&req, body, reader);
        if trace {
            let ms = began.elapsed().as_millis();
            match &routed.0 {
                Done::Reply(status, _) => eprintln!("[api]   -> {status} for {} {} ({ms} ms)", req.method, req.path),
                Done::Closed => eprintln!("[api]   -> closed after {} {} ({ms} ms)", req.method, req.path),
            }
        }
        match routed {
            (Done::Reply(0, _), Some(back)) => reader = back,
            (Done::Reply(status, value), Some(back)) => {
                let text = if value.is_null() { String::new() } else { value.to_string() };
                if !respond(back.get_ref(), status, "application/json", text.as_bytes(), req.method == "HEAD") {
                    return;
                }
                reader = back;
            }
            _ => return,
        }
    }
}

/// Start answering the Docker API on `$PORTAL_HOME/docker.sock`.
pub fn serve(daemon: &daemon::Shared) -> Result<Value, String> {
    let api = API
        .get_or_init(|| {
            let api = Arc::new(Api {
                daemon: daemon.clone(),
                inner: Mutex::default(),
                changed: Condvar::new(),
                engine: Mutex::new(Engine { id: None, users: 0, last_used: Instant::now() }),
                creating: RwLock::new(()),
                converting: Mutex::new(()),
                pod_boot: Mutex::new(()),
                agents_gone: Mutex::default(),
            });
            api.inner.lock().unwrap().load();
            api.resume();
            api.clone().watch_sleep();
            api.clone().watch_rules();
            // Stop the image engine once nothing has used it for a while.
            let idle = api.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(5));
                    let limit = std::env::var("PORTAL_ENGINE_IDLE").ok().and_then(|s| s.parse().ok()).unwrap_or(30);
                    let due = {
                        let engine = idle.engine.lock().unwrap();
                        engine.id.is_some()
                            && engine.users == 0
                            && engine.last_used.elapsed() > Duration::from_secs(limit)
                    };
                    if due {
                        // Image rules want the engine: now, while it is still up.
                        idle.clean(true);
                        idle.engine_stop(true);
                    }
                }
            });
            api
        })
        .clone();
    let path = socket_path();
    if UnixStream::connect(&path).is_ok() {
        return Ok(json!({ "socket": path }));
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let generation = api.inner.lock().unwrap().generation;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if api.inner.lock().unwrap().generation != generation {
                return;
            }
            let api = api.clone();
            std::thread::spawn(move || connection(api, stream));
        }
    });
    Ok(json!({ "socket": path }))
}

/// Stop every container and the image engine, and stop listening. The
/// containers stay, stopped, for the next `up`.
pub fn stop() -> Value {
    let Some(api) = API.get() else { return json!({}) };
    let running: Vec<String> = {
        let mut inner = api.inner.lock().unwrap();
        inner.generation += 1;
        inner.containers.values().filter(|c| c.status == Status::Running).map(|c| c.id.clone()).collect()
    };
    // All at once, each with a moment to finish what it is writing.
    let stops: Vec<_> = running
        .iter()
        .map(|id| {
            let (api, id) = (api.clone(), id.clone());
            std::thread::spawn(move || api.stop(&id, &HashMap::from([("t".to_string(), "3".to_string())])))
        })
        .collect();
    for stop in stops {
        let _ = stop.join();
    }
    // Normally none is left: the last container to stop takes the VM that
    // served it a volume along.
    let kept: Vec<Attached> = api.inner.lock().unwrap().attached.drain().map(|(_, volume)| volume).collect();
    api.inner.lock().unwrap().save_volumes();
    api.retire(
        kept.into_iter()
            .filter(|volume| !volume.sandbox.is_empty())
            .map(|volume| (volume.sandbox, vec![volume.path]))
            .collect(),
    );
    api.engine_stop(false);
    // End every open event stream, after the stops above have been reported
    // on it: a client following events (the desktop app, `docker events`)
    // learns from the closed stream that Portal is no longer serving.
    api.inner.lock().unwrap().events.clear();
    let path = socket_path();
    // Wake the listener so it sees the new generation and exits.
    let _ = UnixStream::connect(&path);
    let _ = std::fs::remove_file(&path);
    json!({ "stopped": running.len() })
}

/// Clean-up rules (see `rules`): the facts they go by, and carrying out
/// what they say.
impl Api {
    /// The rules in `rules.json`, or the defaults. A file that does not
    /// parse turns clean-up off rather than guess.
    fn rules(&self) -> rules::Rules {
        let path = paths::home().join("rules.json");
        let value = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map(rules::with_new_kinds).unwrap_or(Value::Null),
            Err(_) => rules::defaults(),
        };
        rules::Rules::parse(&value).unwrap_or_else(|e| {
            eprintln!("[rules] {}: {e}; nothing is cleaned up until it is fixed", path.display());
            rules::Rules { enabled: false, rules: Vec::new() }
        })
    }

    fn container_facts(&self, with_idle: bool) -> Vec<rules::ContainerFacts> {
        let since = |t: Option<SystemTime>| t.and_then(|t| t.elapsed().ok());
        let mut gone = self.agents_gone.lock().unwrap();
        let rows: Vec<(rules::ContainerFacts, Option<String>, Option<Instant>)> = {
            let inner = self.inner.lock().unwrap();
            inner
                .containers
                .values()
                .map(|c| {
                    let running = c.status == Status::Running;
                    // The run that started it last; a person starting it
                    // takes it over.
                    let agent_gone =
                        c.origin.as_ref().and_then(|o| o.agent.as_ref()).filter(|_| running).and_then(|agent| {
                            let key = (agent.pid, agent.started);
                            if origin::alive(agent) {
                                gone.remove(&key);
                                None
                            } else {
                                Some(gone.entry(key).or_insert_with(Instant::now).elapsed())
                            }
                        });
                    let vm = c
                        .sandbox
                        .as_deref()
                        .map(client::vm_of)
                        .map(String::from)
                        .filter(|_| running && !c.ports.is_empty());
                    let pod_used =
                        inner.pods.values().find(|pod| vm.as_deref() == Some(pod.vm.as_str())).map(|pod| pod.last_used);
                    let facts = rules::ContainerFacts {
                        id: c.id.clone(),
                        name: c.name.clone(),
                        project: c.body["Labels"]["com.docker.compose.project"].as_str().map(String::from),
                        created_by: c.created_by.as_ref().and_then(|o| o.agent.as_ref()).map(|a| a.name.clone()),
                        running,
                        agent_gone,
                        stopped_for: if running { None } else { since(c.finished.or(Some(c.created))) },
                        running_for: if running { since(c.started) } else { None },
                        idle_for: None,
                        keep: c.body["Labels"]["dev.portal.keep"] == "true",
                    };
                    (facts, vm, pod_used)
                })
                .collect()
        };
        drop(gone);
        rows.into_iter()
            .map(|(mut facts, vm, pod_used)| {
                if let Some(vm) = vm.filter(|_| with_idle) {
                    let traffic = daemon::handle(&self.daemon, &json!({ "op": "idle", "id": vm }))
                        .ok()
                        .and_then(|r| r["seconds"].as_u64());
                    facts.idle_for = traffic.map(|secs| {
                        let traffic = Duration::from_secs(secs);
                        pod_used.map_or(traffic, |used| traffic.min(used.elapsed()))
                    });
                }
                facts
            })
            .collect()
    }

    /// The images and the build cache's size, when the engine is up (it is
    /// not started for this). Also forgets builds of tags that are gone.
    fn image_facts(&self) -> Option<(Vec<rules::ImageFacts>, Option<u64>)> {
        self.engine.lock().unwrap().id.as_ref()?;
        let (status, body) = self.engine_request("GET", "/images/json").ok()?;
        let listed: Vec<Value> = serde_json::from_slice(&body).ok().filter(|_| status == 200)?;
        let used: Vec<String> = self.inner.lock().unwrap().containers.values().map(|c| c.image_id.clone()).collect();
        let mut built = builds();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mut images = Vec::new();
        let mut tags_seen: Vec<String> = Vec::new();
        for image in listed {
            let id = image["Id"].as_str().unwrap_or("").to_string();
            let tags: Vec<String> = image["RepoTags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|t| *t != "<none>:<none>")
                .map(String::from)
                .collect();
            tags_seen.extend(tags.iter().cloned());
            // The latest build that tagged it.
            let build = tags.iter().filter_map(|t| built.get(t)).max_by_key(|b| b["At"].as_u64().unwrap_or(0));
            let built_by = build.and_then(|b| b["Origin"]["Agent"]["Name"].as_str()).map(String::from);
            let built_ago = build.and_then(|b| b["At"].as_u64()).map(|at| Duration::from_secs(now.saturating_sub(at)));
            images.push(rules::ImageFacts {
                age: Duration::from_secs(now.saturating_sub(image["Created"].as_u64().unwrap_or(now))),
                used: used.contains(&id),
                keep: image["Labels"]["dev.portal.keep"] == "true",
                tags,
                built_by,
                built_ago,
                id,
            });
        }
        if let Some(all) = built.as_object_mut() {
            let before = all.len();
            all.retain(|tag, _| tags_seen.contains(tag));
            if all.len() != before {
                write_json(&paths::home().join("builds.json"), &built);
            }
        }
        let cache = self
            .engine_request("GET", "/system/df?type=build-cache")
            .ok()
            .filter(|(status, _)| *status == 200)
            .and_then(|(_, body)| serde_json::from_slice::<Value>(&body).ok())
            .map(|df| {
                df["BuildCache"].as_array().into_iter().flatten().filter_map(|entry| entry["Size"].as_u64()).sum()
            });
        Some((images, cache))
    }

    /// The volumes, who made each and how long none has used it: since the
    /// later of its last start (`LastUsed`, written as a container mounts
    /// it) and the moment it was first seen with no container referring to
    /// it (`UnusedSince`, kept across restarts, dropped once one does).
    fn volume_facts(&self) -> Vec<rules::VolumeFacts> {
        let used: Vec<String> = {
            let inner = self.inner.lock().unwrap();
            inner.containers.values().flat_map(volumes_of).chain(inner.attached.keys().cloned()).collect()
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mut facts = Vec::new();
        for entry in std::fs::read_dir(paths::home().join("volumes")).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(v) = volume(&name) else { continue };
            let path = volume_dir(&name).join("meta.json");
            let mut meta: Value =
                std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(json!({}));
            if !meta.is_object() {
                meta = json!({});
            }
            let in_use = used.contains(&name);
            let since = meta["UnusedSince"].as_u64();
            match (in_use, since) {
                (true, Some(_)) => {
                    meta.as_object_mut().unwrap().remove("UnusedSince");
                    write_json(&path, &meta);
                }
                (false, None) => {
                    meta["UnusedSince"] = json!(now);
                    write_json(&path, &meta);
                }
                _ => {}
            }
            facts.push(rules::VolumeFacts {
                created_by: meta["CreatedBy"]["Agent"]["Name"].as_str().map(String::from),
                unused_for: (!in_use).then(|| {
                    let last = since.unwrap_or(now).max(meta["LastUsed"].as_u64().unwrap_or(0));
                    Duration::from_secs(now.saturating_sub(last))
                }),
                bytes: v["UsageData"]["Size"].as_u64().unwrap_or(0),
                keep: meta["Labels"]["dev.portal.keep"] == "true",
                name,
            });
        }
        facts
    }

    /// Removes a volume a rule chose, if still no container uses it.
    fn remove_unused_volume(&self, name: &str) -> Result<(), String> {
        // Held while removing: a container made meanwhile would want it.
        let inner = self.inner.lock().unwrap();
        if inner.attached.contains_key(name)
            || inner.containers.values().any(|c| volumes_of(c).iter().any(|v| v == name))
        {
            return Err("a container uses it now".into());
        }
        if volume(name).is_none() {
            return Err("no such volume".into());
        }
        std::fs::remove_dir_all(volume_dir(name)).map_err(|e| e.to_string())
    }

    /// What the rules say to do now; images only when `images` and the
    /// engine is up.
    fn cleanup_plan(&self, images: bool) -> (Vec<rules::Step>, bool) {
        let rules = self.rules();
        let with_idle = rules.rules.iter().any(|r| matches!(r.when, rules::When::Idle(_)));
        let containers = self.container_facts(with_idle);
        let wants_images =
            rules.rules.iter().any(|r| matches!(r.target, rules::Target::Images(_) | rules::Target::BuildCache { .. }));
        // Kept current whether or not a volume rule is on, so turning one
        // on never acts on an old record.
        let volumes = self.volume_facts();
        let (found, cache, checked) = match (images && wants_images).then(|| self.image_facts()).flatten() {
            Some((found, cache)) => (found, cache, true),
            None => (Vec::new(), None, false),
        };
        (rules::plan(&rules, &containers, &found, &volumes, cache), checked)
    }

    /// Check the rules and do what they say; `images` too when the engine
    /// is up.
    fn clean(&self, images: bool) -> Vec<Value> {
        let (steps, _) = self.cleanup_plan(images);
        let mut slept: Vec<String> = Vec::new();
        let mut done = Vec::new();
        let mut freed_images = false;
        for step in steps {
            let none = HashMap::new();
            let result: Result<(), String> = match (step.kind, step.action) {
                ("container", rules::Action::Stop) => self.stop(&step.id, &none).map(drop).map_err(|(_, e)| e),
                ("container", rules::Action::Remove) => self.remove(&step.id, &none).map(drop).map_err(|(_, e)| e),
                ("container", rules::Action::Sleep) => {
                    let project = self.inner.lock().unwrap().containers.get(&step.id).and_then(stack_of);
                    match project {
                        Some(project) if slept.contains(&project) => continue,
                        Some(project) => {
                            slept.push(project.clone());
                            self.sleep_stack(&project)
                        }
                        None => Err("only a Compose stack's containers can sleep".into()),
                    }
                }
                ("image", _) => {
                    freed_images = true;
                    match self.engine_request("DELETE", &format!("/images/{}", step.id)) {
                        Ok((200, _)) => Ok(()),
                        Ok((status, body)) => Err(format!("{status}: {}", String::from_utf8_lossy(&body).trim())),
                        Err(e) => Err(e),
                    }
                }
                ("volume", rules::Action::Remove) => self.remove_unused_volume(&step.what),
                ("build-cache", _) => {
                    freed_images = true;
                    // keep-storage before API 1.48, reserved-space since.
                    let keep = &step.id;
                    match self
                        .engine_request("POST", &format!("/build/prune?keep-storage={keep}&reserved-space={keep}"))
                    {
                        Ok((200, _)) => Ok(()),
                        Ok((status, body)) => Err(format!("{status}: {}", String::from_utf8_lossy(&body).trim())),
                        Err(e) => Err(e),
                    }
                }
                _ => Err("not a step this can take".into()),
            };
            let mut entry = step.to_json();
            entry["Time"] = json!(rfc3339(SystemTime::now()));
            entry["Result"] = json!(match &result {
                Ok(()) => "done".to_string(),
                Err(e) => format!("failed: {e}"),
            });
            eprintln!(
                "[rules] {} {} {}: {} ({})",
                step.action.name(),
                step.kind,
                step.what,
                entry["Result"].as_str().unwrap_or(""),
                step.why
            );
            let mut log =
                std::fs::OpenOptions::new().create(true).append(true).open(paths::home().join("cleanup.log")).ok();
            if let Some(log) = log.as_mut() {
                let _ = writeln!(log, "{entry}");
            }
            done.push(entry);
        }
        if freed_images {
            self.engine_discard();
        }
        done
    }

    /// The rules for containers are checked every minute; for images, as
    /// the engine stops (see `serve`).
    fn watch_rules(self: Arc<Self>) {
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(60));
                self.clean(false);
            }
        });
    }
}

/// The last `n` things clean-up did, newest last.
fn cleanup_log(n: usize) -> Value {
    let text = std::fs::read_to_string(paths::home().join("cleanup.log")).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    json!(
        lines[lines.len().saturating_sub(n)..]
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect::<Vec<_>>()
    )
}

#[cfg(test)]
mod tests {
    use super::arch_of;

    #[test]
    fn filters_in_either_form() {
        use super::{filter_values, only_filters, passes};
        use serde_json::json;
        for filters in
            [json!({"all": ["true"], "label": ["a=b"]}), json!({"all": {"true": true}, "label": {"a=b": true}})]
        {
            assert_eq!(filter_values(&filters, "all"), ["true"]);
            assert!(passes(&filters, |key, value| key == "all" || value == "a=b"));
            assert!(!passes(&filters, |key, _| key == "all"));
        }
        assert!(!passes(&json!({"label!": ["a=b"]}), |_, value| value == "a=b"));
        assert!(passes(&json!({"label!": ["a=b"]}), |_, _| false));
        assert!(only_filters(&json!({}), &["label"]).is_ok());
        assert_eq!(only_filters(&json!({"until": ["24h"]}), &["label"]).unwrap_err().0, 400);
    }

    #[test]
    fn an_empty_command_is_no_command() {
        use super::command_of;
        use serde_json::{Value::Null, json};
        let (entry, cmd) = (json!(["/entry"]), json!(["serve"]));
        let run = |asked_entry, asked_cmd| {
            let (mut entrypoint, rest) = command_of([&asked_entry, &asked_cmd], [&entry, &cmd]);
            entrypoint.extend(rest);
            entrypoint.join(" ")
        };
        assert_eq!(run(Null, Null), "/entry serve");
        assert_eq!(run(Null, json!([])), "/entry serve");
        assert_eq!(run(Null, json!(["x"])), "/entry x");
        assert_eq!(run(json!([]), Null), "serve");
        assert_eq!(run(json!(["sh"]), Null), "sh");
        assert_eq!(run(json!([""]), json!(["x"])), "x");
    }

    #[test]
    fn ports_to_publish() {
        use super::{port_matches, published_at, wanted_ports};
        use serde_json::json;
        let image = json!({"ExposedPorts": {"80/tcp": {}, "53/udp": {}}});
        let named = json!({"HostConfig": {"PortBindings": {"80/tcp": [{"HostPort": "8080"}]}}});
        assert_eq!(wanted_ports(&named, &image).unwrap(), [("80/tcp".to_string(), Some(8080))]);
        let mut all = named.clone();
        all["HostConfig"]["PublishAllPorts"] = json!(true);
        assert_eq!(
            wanted_ports(&all, &image).unwrap(),
            [("80/tcp".to_string(), Some(8080)), ("53/udp".to_string(), None)]
        );
        assert!(wanted_ports(&json!({"HostConfig": {"PortBindings": {"9/sctp": [{}]}}}), &image).is_err());
        assert_eq!(published_at("53/udp", 5300), "udp:127.0.0.1:5300");
        assert!(port_matches(80, "tcp", "80") && port_matches(85, "udp", "80-90/udp"));
        assert!(!port_matches(80, "udp", "80") && !port_matches(80, "tcp", "x"));
    }

    #[test]
    fn no_new_privileges_security_option() {
        use super::no_new_privileges;
        use serde_json::json;

        for option in ["no-new-privileges", "no-new-privileges:true", "no-new-privileges=true"] {
            assert!(no_new_privileges(&json!({"SecurityOpt": [option]})));
        }
        assert!(!no_new_privileges(&json!({"SecurityOpt": ["no-new-privileges=false"]})));
        assert!(!no_new_privileges(&json!({})));
        assert!(!no_new_privileges(&json!({"SecurityOpt": ["no-new-privileges:false", "label=disable"]})));
    }

    #[test]
    fn only_namespaced_capabilities_share_a_vm() {
        use super::{CAPABILITIES, shareable};
        let bit = |name: &str| 1u64 << CAPABILITIES.iter().position(|c| *c == name).unwrap();
        for name in ["CHOWN", "NET_RAW", "SETUID", "NET_ADMIN", "IPC_LOCK"] {
            assert_ne!(shareable() & bit(name), 0, "{name}");
        }
        for name in
            ["SYS_ADMIN", "DAC_READ_SEARCH", "SYS_PTRACE", "SYS_MODULE", "SYS_NICE", "BPF", "CHECKPOINT_RESTORE"]
        {
            assert_eq!(shareable() & bit(name), 0, "{name}");
        }
        // A capability past the known ones (CapAdd ALL) is never shareable.
        assert_eq!(shareable() >> super::CAPABILITIES.len(), 0);
    }

    #[test]
    fn platforms() {
        for (platform, arch) in [
            ("linux/amd64", "amd64"),
            ("amd64", "amd64"),
            ("linux/x86_64", "amd64"),
            ("linux/arm64/v8", "arm64"),
            ("aarch64", "arm64"),
        ] {
            assert_eq!(arch_of(platform).as_deref(), Ok(arch), "{platform}");
        }
        for platform in ["linux/arm/v7", "linux/386", "linux/s390x", "windows/amd64"] {
            assert!(arch_of(platform).is_err(), "{platform}");
        }
    }

    /// `--tail`: lines counted across the chosen streams, from inside a
    /// chunk, with a last line that has no newline yet counting as one.
    #[test]
    fn tail_counts_lines_across_chunks() {
        use super::{Log, proto};
        let log = Log::default();
        for (kind, text) in
            [(proto::STDOUT, "a\nb"), (proto::STDOUT, "\nc\n"), (proto::STDERR, "x\n"), (proto::STDOUT, "d\ne")]
        {
            log.push(kind, text.as_bytes());
        }
        let shown = |lines: usize, kinds: (bool, bool)| {
            let mut out = Vec::new();
            log.stream_at(log.tail(lines, kinds), false, true, kinds, super::Window::default(), &mut out);
            String::from_utf8(out).unwrap()
        };
        let both = (true, true);
        assert_eq!(shown(1, both), "e");
        assert_eq!(shown(2, both), "d\ne");
        assert_eq!(shown(3, both), "x\nd\ne");
        assert_eq!(shown(4, both), "c\nx\nd\ne");
        assert_eq!(shown(5, both), "b\nc\nx\nd\ne");
        assert_eq!(shown(99, both), "a\nb\nc\nx\nd\ne");
        assert_eq!(shown(0, both), "");
        assert_eq!(shown(3, (true, false)), "c\nd\ne");
        assert_eq!(shown(1, (false, true)), "x\n");
        // A last line that ends with its newline is still one line.
        log.push(proto::STDOUT, b"\n");
        assert_eq!(shown(1, both), "e\n");
        assert_eq!(shown(2, both), "d\ne\n");
    }

    /// `-t`, `--since` and `--until`, and times kept in the file.
    #[test]
    fn times_are_kept_and_shown() {
        use super::{Log, Window, proto};
        let log = Log::default();
        log.keep(proto::STDOUT, 1_000_000_000, b"a\nb");
        log.keep(proto::STDOUT, 2_000_000_000, b"c\n");
        log.keep(proto::STDERR, 3_000_000_000, b"x\n");
        let shown = |window: Window| {
            let mut out = Vec::new();
            log.stream_at((0, 0), false, true, (true, true), window, &mut out);
            String::from_utf8(out).unwrap()
        };
        let t = |s: u64| format!("1970-01-01T00:00:0{s}.000000000Z");
        // A line that runs over two chunks takes the time of its start.
        assert_eq!(
            shown(Window { timestamps: true, ..Window::default() }),
            format!("{} a\n{} bc\n{} x\n", t(1), t(1), t(3))
        );
        assert_eq!(shown(Window { since: 2_000_000_000, ..Window::default() }), "c\nx\n");
        assert_eq!(shown(Window { until: Some(2_000_000_000), ..Window::default() }), "a\nbc\n");
        assert_eq!(super::unix_nanos("2.5"), Some(2_500_000_000));
        assert_eq!(super::unix_nanos("7"), Some(7_000_000_000));

        // Written with times, read back with them; old frames have none.
        let dir = std::env::temp_dir().join(format!("portal-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log");
        let mut old = vec![proto::STDOUT];
        old.extend_from_slice(&3u32.to_le_bytes());
        old.extend_from_slice(b"old");
        old.extend_from_slice(&Log::frame(proto::STDERR, 5_000_000_000, b"new"));
        std::fs::write(&path, &old).unwrap();
        let read = Log::open(path);
        let chunks = read.chunks.lock().unwrap().0.clone();
        assert_eq!(chunks, vec![(proto::STDOUT, 0, b"old".to_vec()), (proto::STDERR, 5_000_000_000, b"new".to_vec())]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incomplete_image_lists_do_not_authorize_collection() {
        use super::image_prefixes;
        let id = format!("sha256:{}", "a".repeat(64));
        assert!(image_prefixes(b"[").is_none());
        assert!(image_prefixes(b"[]").unwrap().is_empty());
        for image in [
            serde_json::json!({"Id": id}),
            serde_json::json!({"Id": id, "Manifests": []}),
            serde_json::json!({"Id": id, "Manifests": [{"ID": id}, {"ID": "sha256:abc"}]}),
        ] {
            assert!(image_prefixes(&serde_json::to_vec(&[image]).unwrap()).is_none());
        }
    }

    #[test]
    fn collection_keeps_index_and_platform_disks_and_unrelated_files() {
        use std::fs;
        let digest = |c: &str| format!("sha256:{}", c.repeat(64));
        let images = serde_json::json!([{"Id": digest("a"), "Manifests": [{"ID": digest("b")}, {"ID": digest("c")}]}]);
        let keep = super::image_prefixes(&serde_json::to_vec(&images).unwrap()).unwrap();
        let root = std::env::temp_dir().join(format!("portal-oci-test-{}", super::random_hex(8)));
        let oci = root.join("oci");
        let index = oci.join("a".repeat(24));
        let arm = oci.join("b".repeat(24));
        let amd = oci.join(format!("{}-amd64", "c".repeat(24)));
        let old = oci.join("d".repeat(24));
        let other = oci.join("not-a-digest");
        let outside = root.join("outside");
        for dir in [&index, &arm, &amd, &old, &other, &outside] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("rootfs.img"), []).unwrap();
        }
        std::os::unix::fs::symlink(&outside, oci.join("e".repeat(24))).unwrap();
        fs::write(oci.join("volume.img"), []).unwrap();
        fs::write(arm.join("rootfs.tmp"), []).unwrap();
        fs::write(old.join("other"), []).unwrap();
        super::prune_disks(&oci, &keep);
        for dir in [&index, &arm, &amd, &other, &outside] {
            assert!(dir.join("rootfs.img").exists());
        }
        assert!(oci.join("volume.img").exists());
        assert!(old.join("other").exists());
        assert!(!old.join("rootfs.img").exists());
        assert!(!arm.join("rootfs.tmp").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
