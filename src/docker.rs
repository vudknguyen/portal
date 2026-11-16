//! `portal docker`: one sandbox running Podman's Docker-compatible API,
//! exposed on the host as `$PORTAL_HOME/docker.sock`. Docker, Docker Compose
//! and anything else that speaks the Docker API work against it:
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
//! Needs the `containers` image (scripts/mk-containers-image.sh), whose boot
//! hook starts the Podman service.

use std::time::Duration;

use portal_proto::ExecRequest;
use serde_json::json;

use crate::{client, paths};

const GUEST_SOCKET: &str = "/run/podman/podman.sock";

fn id_file() -> std::path::PathBuf {
    paths::home().join("docker.id")
}

fn socket() -> std::path::PathBuf {
    paths::home().join("docker.sock")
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
    if running().is_none() {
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
            "op": "create", "image": "containers", "net": "nat", "pool": false,
            "cpus": number("--cpus", 4), "mem_mb": number("--mem", 2048), "mounts": mounts,
        }))
        .map_err(|e| format!("{e}\nbuild the image first: scripts/mk-containers-image.sh"))?;
        let id = created["id"].as_str().unwrap_or("").to_string();
        // The image's boot hook starts the service; wait for its socket.
        let wait = format!("i=0; until [ -S {GUEST_SOCKET} ]; do i=$((i+1)); [ $i -gt 100 ] && exit 1; sleep 0.1; done");
        if sh(&id, &wait) != Ok(0) {
            let _ = client::request(&json!({ "op": "destroy", "id": id }));
            return Err("the container engine did not start in the sandbox".into());
        }
        client::request(&json!({
            "op": "forward", "id": id, "host": socket(), "guest": format!("unix:{GUEST_SOCKET}"),
        }))?;
        client::request(&json!({ "op": "watch_ports", "id": id, "engine_socket": GUEST_SOCKET }))?;
        std::fs::write(id_file(), &id).map_err(|e| e.to_string())?;
    }
    env();
    Ok(())
}

fn env() {
    println!("export DOCKER_HOST=unix://{}", socket().display());
}

pub fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("up") => up(&args[1..]),
        Some("env") => {
            running().ok_or("the container engine is not running (portal docker up)")?;
            env();
            Ok(())
        }
        Some("down") => {
            if let Some(id) = running() {
                client::request(&json!({ "op": "destroy", "id": id }))?;
            }
            let _ = std::fs::remove_file(id_file());
            Ok(())
        }
        _ => Err("usage: portal docker up [--cpus N] [--mem MB] [--mount DIR]... [--no-mount] | down | env".into()),
    }
}
