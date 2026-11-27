//! Where Portal keeps its state: `$PORTAL_HOME`, default `~/.portal`.
//!
//!   portald.sock          daemon control socket
//!   portald.log           daemon and runner diagnostics
//!   images/<name>/        kernel + initramfs, and rootfs.img if disk-based
//!   run/<id>.disk         one sandbox's copy-on-write clone of rootfs.img
//!   run/<id>.sock         one sandbox's session socket
//!   run/<id>.console.log  that sandbox's guest console
//!   run/<id>.ctl          the socket its runner takes commands on
//!   run/<id>.json         a sandbox that outlives the daemon, for the next one
//!
//! The Docker API (dockerapi.rs) adds:
//!
//!   docker.sock           the Docker API socket
//!   containers/<id>/      one container's config.json, log and rootfs.img
//!   networks.json         user-defined networks
//!   volumes/<name>/       named volumes
//!   oci/<image id>/       bootable disks converted from container images
//!   engine/data.img       the image engine's persistent disk

use std::path::PathBuf;

pub fn home() -> PathBuf {
    match std::env::var_os("PORTAL_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".portal"),
    }
}

pub fn daemon_socket() -> PathBuf {
    home().join("portald.sock")
}

pub fn daemon_log() -> PathBuf {
    home().join("portald.log")
}

pub fn run_dir() -> PathBuf {
    home().join("run")
}

pub fn sandbox_socket(id: &str) -> PathBuf {
    run_dir().join(format!("{id}.sock"))
}

/// Where the daemon drives a sandbox's runner.
pub fn sandbox_control(id: &str) -> PathBuf {
    run_dir().join(format!("{id}.ctl"))
}

/// What the next daemon needs to know about a sandbox that outlives this one.
pub fn sandbox_record(id: &str) -> PathBuf {
    run_dir().join(format!("{id}.json"))
}

pub fn console_log(id: &str) -> PathBuf {
    run_dir().join(format!("{id}.console.log"))
}

pub fn sandbox_disk(id: &str) -> PathBuf {
    run_dir().join(format!("{id}.disk"))
}

pub fn image_dir(name: &str) -> PathBuf {
    home().join("images").join(name)
}

/// Sandbox ids and image names are used as file names, so only a plain
/// character set is accepted.
pub fn is_safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        && !s.starts_with('.')
}
