//! Client side: talk to portald (starting it on demand) and run exec
//! sessions against a sandbox's socket.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use portal_proto::{self as proto, ExecRequest};
use serde_json::Value;

use crate::paths;

fn connect_daemon() -> Result<UnixStream, String> {
    let socket = paths::daemon_socket();
    if let Ok(stream) = UnixStream::connect(&socket) {
        return Ok(stream);
    }
    // Not running: start it detached, logging to portald.log.
    std::fs::create_dir_all(paths::home()).map_err(|e| e.to_string())?;
    let log = std::fs::File::options()
        .create(true)
        .append(true)
        .open(paths::daemon_log())
        .map_err(|e| e.to_string())?;
    Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
        .arg("daemon")
        // Not read: it says, in a process list, which home this daemon is
        // for, as two can run at once (the usual one and a test suite's).
        .arg(format!("home={}", paths::home().display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("start portald: {e}"))?;
    for _ in 0..500 {
        std::thread::sleep(Duration::from_millis(2));
        if let Ok(stream) = UnixStream::connect(&socket) {
            return Ok(stream);
        }
    }
    Err(format!("portald did not come up; see {}", paths::daemon_log().display()))
}

/// One request/reply with portald. `ok: false` replies become `Err`.
pub fn request(req: &Value) -> Result<Value, String> {
    let mut stream = connect_daemon()?;
    stream.write_all(format!("{req}\n").as_bytes()).map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).map_err(|e| e.to_string())?;
    let reply: Value = serde_json::from_str(&line).map_err(|_| "portald closed the connection")?;
    match reply["ok"].as_bool() {
        Some(true) => Ok(reply),
        _ => Err(reply["error"].as_str().unwrap_or("request failed").to_string()),
    }
}

/// Open a session with a sandbox. `id` may name a container sharing a VM
/// with others, as `<sandbox>@<cell>`: the session is then for that cell.
pub fn connect(id: &str) -> Result<UnixStream, String> {
    let (sandbox, cell) = match id.split_once('@') {
        Some((sandbox, cell)) => (sandbox, Some(cell)),
        None => (id, None),
    };
    if !paths::is_safe_name(sandbox) {
        return Err(format!("invalid sandbox id: {id}"));
    }
    let mut stream = UnixStream::connect(paths::sandbox_socket(sandbox)).map_err(|_| format!("no such sandbox: {sandbox}"))?;
    if let Some(cell) = cell {
        proto::write_frame(&mut stream, proto::CELL, cell.as_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(stream)
}

/// The VM part of a sandbox id (see `connect`).
pub fn vm_of(id: &str) -> &str {
    id.split('@').next().unwrap_or(id)
}

/// Open a session and send the command. `open_stdin` false tells the guest
/// straight away that no input follows.
pub fn start(id: &str, req: &ExecRequest, open_stdin: bool) -> Result<UnixStream, String> {
    let mut stream = connect(id)?;
    let mut hello = Vec::new();
    proto::write_frame(&mut hello, proto::EXEC, &req.encode()).unwrap();
    if !open_stdin {
        proto::write_frame(&mut hello, proto::STDIN, &[]).unwrap();
    }
    stream.write_all(&hello).map_err(|e| e.to_string())?;
    Ok(stream)
}

/// Run one command in a sandbox. Output chunks go to `on_output(kind, data)`
/// with kind `proto::STDOUT` or `proto::STDERR`. Returns the exit code.
/// Dropping the connection (timeout, error) makes the guest kill the command.
pub fn exec(
    id: &str,
    req: &ExecRequest,
    stdin: Option<Box<dyn Read + Send>>,
    timeout: Option<Duration>,
    on_output: impl FnMut(u8, &[u8]),
) -> Result<i32, String> {
    let stream = start(id, req, stdin.is_some())?;
    follow(stream, stdin, timeout, on_output)
}

/// The rest of a session opened with `start`: feed input, deliver output,
/// return the exit code.
pub fn follow(
    mut stream: UnixStream,
    stdin: Option<Box<dyn Read + Send>>,
    timeout: Option<Duration>,
    mut on_output: impl FnMut(u8, &[u8]),
) -> Result<i32, String> {
    let deadline = timeout.map(|t| Instant::now() + t);

    if let Some(mut input) = stdin {
        let mut up = stream.try_clone().map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let mut buf = vec![0u8; proto::CHUNK];
            loop {
                let n = input.read(&mut buf).unwrap_or(0);
                if proto::write_frame(&mut up, proto::STDIN, &buf[..n]).is_err() || n == 0 {
                    break;
                }
            }
        });
    }

    let mut payload = Vec::new();
    loop {
        if let Some(deadline) = deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("timed out after {:?}", timeout.unwrap()));
            }
            // macOS refuses socket options once the other side has closed,
            // even with the exit code still waiting to be read. Carry on: the
            // read below returns what is left, then end of stream.
            let _ = stream.set_read_timeout(Some(left));
        }
        match proto::read_frame(&mut stream, &mut payload) {
            Ok(kind @ (proto::STDOUT | proto::STDERR)) => on_output(kind, &payload),
            Ok(proto::EXIT) if payload.len() == 4 => {
                return Ok(i32::from_le_bytes(payload[..4].try_into().unwrap()));
            }
            Ok(proto::ERROR) => return Err(String::from_utf8_lossy(&payload).into_owned()),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                return Err(format!("timed out after {:?}", timeout.unwrap()));
            }
            Err(_) => return Err("sandbox closed the session".into()),
        }
    }
}

/// Run a command to completion, capturing output. Non-zero exit is an error
/// carrying the command's stderr.
fn run_captured(id: &str, argv: &[&str], stdin: Option<Box<dyn Read + Send>>) -> Result<Vec<u8>, String> {
    let req = ExecRequest { argv: argv.iter().map(|s| s.to_string()).collect(), ..Default::default() };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = exec(id, &req, stdin, None, |kind, data| {
        if kind == proto::STDOUT { out.extend_from_slice(data) } else { err.extend_from_slice(data) }
    })?;
    match code {
        0 => Ok(out),
        _ => Err(String::from_utf8_lossy(&err).trim().to_string()),
    }
}

/// Write `data` to `path` in the sandbox, creating parent directories.
pub fn write_file(id: &str, path: &str, data: Box<dyn Read + Send>) -> Result<(), String> {
    let script = r#"mkdir -p "$(dirname "$1")" && cat > "$1""#;
    run_captured(id, &["/bin/sh", "-c", script, "sh", path], Some(data)).map(drop)
}

pub fn read_file(id: &str, path: &str) -> Result<Vec<u8>, String> {
    run_captured(id, &["/bin/cat", "--", path], None)
}

/// Send an agent-level command (freeze, thaw, settime) to a sandbox. The
/// guest is not trusted to answer, so every step has a deadline.
pub fn control(id: &str, command: &str) -> Result<(), String> {
    control_reply(id, command).map(drop)
}

/// Like `control`, returning what the agent answered.
pub fn control_reply(id: &str, command: &str) -> Result<Vec<u8>, String> {
    let mut stream = connect(id)?;
    let limit = Some(Duration::from_secs(10));
    let _ = (stream.set_read_timeout(limit), stream.set_write_timeout(limit));
    proto::write_frame(&mut stream, proto::CONTROL, command.as_bytes()).map_err(|e| e.to_string())?;
    let mut payload = Vec::new();
    match proto::read_frame(&mut stream, &mut payload) {
        Ok(proto::EXIT) => Ok(payload.split_off(payload.len().min(4))),
        Ok(proto::ERROR) => Err(String::from_utf8_lossy(&payload).into_owned()),
        _ => Err(format!("sandbox did not answer '{}'", command.lines().next().unwrap_or(""))),
    }
}

/// Open a raw byte tunnel to a socket inside a sandbox (`unix:/path` or
/// `tcp:host:port`).
pub fn tunnel(id: &str, target: &str) -> Result<UnixStream, String> {
    let mut stream = connect(id)?;
    let limit = Some(Duration::from_secs(10));
    let _ = (stream.set_read_timeout(limit), stream.set_write_timeout(limit));
    proto::write_frame(&mut stream, proto::CONNECT, target.as_bytes()).map_err(|e| e.to_string())?;
    let mut payload = Vec::new();
    match proto::read_frame(&mut stream, &mut payload) {
        Ok(proto::EXIT) => {
            let _ = (stream.set_read_timeout(None), stream.set_write_timeout(None));
            Ok(stream)
        }
        Ok(proto::ERROR) => Err(String::from_utf8_lossy(&payload).into_owned()),
        _ => Err(format!("sandbox did not open {target}")),
    }
}
