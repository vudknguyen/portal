//! `portal docker`: a Docker API for Docker, Docker Compose and anything else
//! that speaks it.
//!
//! By default (`portal docker up`) Portal answers the API itself on
//! `$PORTAL_HOME/docker.sock` and runs every container in its own VM; see
//! dockerapi.rs. Nothing of yours is shared into a container unless a
//! container asks for it with a bind mount.
//!
//! Docker tools find it through the `portal` Docker context (context.rs),
//! which `up` registers and `up --activate` or `activate` makes current, or
//! through `DOCKER_HOST` (`eval "$(portal docker env)"`).
//!
//! With `--shared`, all containers share one engine VM instead (dockerd, or
//! Podman with `--engine podman`), exposed as `$PORTAL_HOME/shared.sock`. The
//! rest of this comment describes that mode:
//!
//!   eval "$(portal docker up)"     # prints export DOCKER_HOST=unix://...
//!   docker run --rm alpine echo hi
//!
//! By default your home folder is shared into the engine at the same path,
//! read-write, so `-v` bind mounts of anything under it work as they do with
//! Docker Desktop; `--mount DIR` (repeatable) shares only those folders
//! instead and `--no-mount` shares nothing. Ports that containers publish
//! appear on localhost.
//!
//! Needs the engine's image (scripts/mk-containers-image.sh docker|podman),
//! whose boot hook starts the service.

use std::time::Duration;

use portal_proto::ExecRequest;
use serde_json::json;

use crate::{client, context, paths};

/// Image and API socket inside the guest for each engine.
fn engine(opts: &[String]) -> Result<(&'static str, &'static str), String> {
    match opts.iter().position(|a| a == "--engine").and_then(|i| opts.get(i + 1)).map(String::as_str) {
        None | Some("docker") => Ok(("docker", "/run/docker.sock")),
        Some("podman") => Ok(("containers", "/run/podman/podman.sock")),
        Some(other) => Err(format!("unknown engine {other} (docker or podman)")),
    }
}

fn id_file() -> std::path::PathBuf {
    paths::home().join("docker.id")
}

fn socket(shared: bool) -> std::path::PathBuf {
    paths::home().join(if shared { "shared.sock" } else { "docker.sock" })
}

/// Id of the engine sandbox, if it is still running.
fn running() -> Option<String> {
    let id = std::fs::read_to_string(id_file()).ok()?.trim().to_string();
    let list = client::request(&json!({ "op": "list" })).ok()?;
    let alive = list["sandboxes"].as_array()?.iter().any(|s| s["id"] == id.as_str() && s["state"] == "running");
    alive.then_some(id)
}

fn sh(id: &str, script: &str) -> Result<i32, String> {
    let req = ExecRequest { argv: vec!["/bin/sh".into(), "-c".into(), script.into()], ..Default::default() };
    client::exec(id, &req, None, Some(Duration::from_secs(30)), |_, _| {})
}

fn up(opts: &[String]) -> Result<(), String> {
    if !opts.iter().any(|a| a == "--shared") {
        client::request(&json!({ "op": "docker_serve" }))?;
        announce(false, opts);
        return Ok(());
    }
    if running().is_none() {
        let (image, guest_socket) = engine(opts)?;
        let number = |flag: &str, default: u64| {
            opts.iter().position(|a| a == flag).and_then(|i| opts.get(i + 1)?.parse().ok()).unwrap_or(default)
        };
        let mut shared: Vec<String> = opts
            .windows(2)
            .filter(|w| w[0] == "--mount")
            .map(|w| w[1].clone())
            .collect();
        if shared.is_empty() && !opts.iter().any(|a| a == "--no-mount") {
            shared.extend(std::env::var("HOME").ok());
        }
        // Same path inside as outside, so host paths in bind mounts resolve.
        let mounts: Vec<_> = shared
            .iter()
            .map(|dir| {
                let dir = std::fs::canonicalize(dir).map_err(|e| format!("{dir}: {e}"))?;
                Ok(json!({ "host": dir, "guest": dir }))
            })
            .collect::<Result<_, String>>()?;
        let created = client::request(&json!({
            "op": "create", "image": image, "net": "nat", "pool": false, "elastic_memory": true,
            "cpus": number("--cpus", 4), "mem_mb": number("--mem", 2048), "mounts": mounts,
        }))
        .map_err(|e| format!("{e}\nif the image is missing, build it: scripts/mk-containers-image.sh"))?;
        let id = created["id"].as_str().unwrap_or("").to_string();
        // The image's boot hook starts the service; wait for its socket.
        let wait = format!("i=0; until [ -S {guest_socket} ]; do i=$((i+1)); [ $i -gt 1000 ] && exit 1; sleep 0.01; done");
        if sh(&id, &wait) != Ok(0) {
            let _ = client::request(&json!({ "op": "destroy", "id": id }));
            return Err("the container engine did not start in the sandbox".into());
        }
        client::request(&json!({
            "op": "forward", "id": id, "host": socket(true), "guest": format!("unix:{guest_socket}"),
        }))?;
        client::request(&json!({ "op": "watch_ports", "id": id, "engine_socket": guest_socket }))?;
        std::fs::write(id_file(), &id).map_err(|e| e.to_string())?;
    }
    announce(true, opts);
    Ok(())
}

/// Tell Docker tools where Portal is: the `portal` context always, the
/// current context with `--activate`, and the `DOCKER_HOST` line for `eval`.
/// The engine is up either way, so a context that cannot be written is a
/// warning, not a failure.
fn announce(shared: bool, opts: &[String]) {
    let result = match opts.iter().any(|a| a == "--activate") {
        true => context::activate(&socket(shared)),
        false => context::register(&socket(shared)),
    };
    if let Err(e) = result {
        eprintln!("portal: Docker context not updated: {e}");
    }
    env(shared);
}

/// Which socket is answering, if either is.
fn serving() -> Option<bool> {
    if std::os::unix::net::UnixStream::connect(socket(false)).is_ok() {
        return Some(false);
    }
    running().map(|_| true)
}

fn env(shared: bool) {
    println!("export DOCKER_HOST=unix://{}", socket(shared).display());
}

pub fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("up") => up(&args[1..]),
        Some("env") => {
            let shared = args.iter().any(|a| a == "--shared");
            let up = if shared { running().is_some() } else { std::os::unix::net::UnixStream::connect(socket(false)).is_ok() };
            if !up {
                return Err("not running (portal docker up)".into());
            }
            env(shared);
            Ok(())
        }
        Some("activate") => match serving() {
            Some(shared) => context::activate(&socket(shared)),
            None => Err("not running (portal docker up)".into()),
        },
        Some("deactivate") => context::deactivate(),
        Some("down") => {
            context::deactivate()?;
            // Only talk to a daemon that is already there: asking one that
            // is not would start it.
            if std::os::unix::net::UnixStream::connect(paths::daemon_socket()).is_ok() {
                client::request(&json!({ "op": "docker_stop" }))?;
                if let Some(id) = running() {
                    client::request(&json!({ "op": "destroy", "id": id }))?;
                }
                // With no sandboxes left the daemon has nothing to do, and
                // its warm VMs only hold memory, so it stops too. It starts
                // again on demand. It exits without replying. The containers'
                // VMs go away just after they stop: give them a few seconds.
                for _ in 0..50 {
                    let list = client::request(&json!({ "op": "list" }))?;
                    if list["sandboxes"].as_array().is_some_and(|s| s.is_empty()) {
                        let _ = client::request(&json!({ "op": "shutdown" }));
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            let _ = std::fs::remove_file(id_file());
            Ok(())
        }
        _ => Err("usage: portal docker up [--activate] | down | env\n       portal docker activate | deactivate    make Portal the current Docker context, or undo it\n       portal docker up --shared [--engine docker|podman] [--cpus N] [--mem MB] [--mount DIR]... [--no-mount]".into()),
    }
}
