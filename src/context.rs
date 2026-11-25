//! The `portal` Docker context, so Docker tools find Portal without
//! `DOCKER_HOST`.
//!
//! `portal docker up` registers the context, which changes nothing for
//! anyone not asking for it (`docker --context portal ps`). Making it the
//! current context is a separate, explicit step, undone by `portal docker
//! down`: the user may rely on another engine's context day to day.
//!
//! The files are Docker's own: `contexts/meta/<sha256 of name>/meta.json`
//! and `currentContext` in `config.json`, under `$DOCKER_CONFIG` or
//! `~/.docker`. Writing them directly means the `docker` command does not
//! have to be installed or on the PATH of whatever started Portal.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::paths;

const NAME: &str = "portal";
/// SHA-256 of `NAME`, which is how Docker names a context's folder.
const NAME_DIGEST: &str = "d0960501f8971be812f2e5494426e08cdbb2cbc3b3190ba60075f14b8da7178a";

fn docker_dir() -> PathBuf {
    match std::env::var_os("DOCKER_CONFIG") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".docker"),
    }
}

/// Where the context that was current before Portal took over is kept.
fn previous_file() -> PathBuf {
    paths::home().join("docker-context.previous")
}

/// Replace a file in one step, so a reader never sees half of it. Docker's
/// settings can hold registry credentials, so the new copy has its final
/// permissions from the moment it exists.
fn replace(path: &Path, content: &str, mode: u32) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let describe = |e: std::io::Error| format!("{}: {e}", path.display());
    let temporary = path.with_extension(format!("portal-tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temporary)
        .and_then(|mut file| {
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            file.write_all(content.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.map_err(describe)
}

/// Create the context, or point it at `socket` if it exists already.
pub fn register(socket: &Path) -> Result<(), String> {
    let dir = docker_dir().join("contexts/meta").join(NAME_DIGEST);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let meta = json!({
        "Name": NAME,
        "Metadata": { "Description": "Portal" },
        "Endpoints": { "docker": { "Host": format!("unix://{}", socket.display()), "SkipTLSVerify": false } },
    });
    replace(&dir.join("meta.json"), &meta.to_string(), 0o644)
}

/// Docker's settings and the file's permissions. A missing file is an empty
/// one; a file that cannot be understood is an error, never overwritten.
fn settings() -> Result<(Value, u32), String> {
    let path = docker_dir().join("config.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((json!({}), 0o600)),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mode = std::fs::metadata(&path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o600);
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if value.is_object() => Ok((value, mode)),
        _ => Err(format!("{}: not a JSON object; left unchanged", path.display())),
    }
}

/// Make `name` the current context; `None` goes back to Docker's default.
fn select(name: Option<&str>) -> Result<(), String> {
    let (mut value, mode) = settings()?;
    let object = value.as_object_mut().expect("checked in settings()");
    match name {
        Some(name) => object.insert("currentContext".into(), json!(name)),
        None => object.remove("currentContext"),
    };
    // Indented with tabs, as Docker itself writes the file.
    let pretty = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    let mut text = String::new();
    for line in pretty.lines() {
        let body = line.trim_start_matches(' ');
        text.push_str(&"\t".repeat((line.len() - body.len()) / 2));
        text.push_str(body);
        text.push('\n');
    }
    std::fs::create_dir_all(docker_dir()).map_err(|e| e.to_string())?;
    replace(&docker_dir().join("config.json"), &text, mode)
}

fn current() -> Result<Option<String>, String> {
    Ok(settings()?.0["currentContext"].as_str().map(str::to_string))
}

/// Make Portal the current context, remembering the one it replaces.
pub fn activate(socket: &Path) -> Result<(), String> {
    register(socket)?;
    let before = current()?;
    if before.as_deref() == Some(NAME) {
        return Ok(());
    }
    std::fs::write(previous_file(), before.unwrap_or_default()).map_err(|e| e.to_string())?;
    select(Some(NAME))
}

/// Give the current context back to whatever had it before `activate`.
/// Does nothing if the user has since chosen another context themselves.
pub fn deactivate() -> Result<(), String> {
    if current()?.as_deref() != Some(NAME) {
        let _ = std::fs::remove_file(previous_file());
        return Ok(());
    }
    let before = std::fs::read_to_string(previous_file()).unwrap_or_default();
    let before = before.trim();
    select((!before.is_empty() && before != "default").then_some(before))?;
    let _ = std::fs::remove_file(previous_file());
    Ok(())
}
