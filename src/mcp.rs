//! `portal mcp`: Model Context Protocol server over stdio (JSON-RPC lines).
//! This is the agent interface; it is a thin layer over `client`.

use std::io::{BufRead, Write};
use std::time::Duration;

use portal_proto::{self as proto, ExecRequest};
use serde_json::{Value, json};

use crate::client;

/// Sandboxes this server created (or forked from ones it created). An agent
/// may only touch these: other sandboxes on the machine can hold things it
/// was never granted, such as the container engine's share of the home folder.
static OWNED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn owned(args: &Value) -> Result<&str, String> {
    let id = args["id"].as_str().ok_or("missing id")?;
    match OWNED.lock().unwrap().iter().any(|o| o == id) {
        true => Ok(id),
        false => Err(format!("no such sandbox: {id}")),
    }
}

fn adopt(reply: Value) -> Value {
    if let Some(id) = reply["id"].as_str() {
        OWNED.lock().unwrap().push(id.to_string());
    }
    reply
}

/// Cap on captured stdout and stderr (each) returned to the agent.
const MAX_OUTPUT: usize = 256 * 1024;

fn tools() -> Value {
    json!([
        {
            "name": "sandbox_create",
            "description": "Start an isolated Linux micro-VM sandbox. Use sandbox_images to see available images. Returns its id. Usually ready in a few milliseconds.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "image": { "type": "string", "description": "Image name. Default: minimal (busybox userland)." },
                    "cpus": { "type": "integer", "description": "Virtual CPUs. Default 2." },
                    "mem_mb": { "type": "integer", "description": "Memory in MB. Default 512." },
                    "mounts": {
                        "type": "array",
                        "description": "Host folders to share into the sandbox. Only folders inside the directory this server was started in are allowed.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "host": { "type": "string", "description": "Folder on the host." },
                                "guest": { "type": "string", "description": "Absolute path in the sandbox." },
                                "ro": { "type": "boolean", "description": "Read-only. Default false." }
                            },
                            "required": ["host", "guest"]
                        }
                    },
                    "net": { "type": "string", "enum": ["none", "filtered", "nat"], "description": "Network access. Default none. Prefer filtered with an allow list of the hosts the task needs (HTTP and HTTPS through a proxy that package managers, git, curl and wget use automatically). Use nat only when filtered cannot work." },
                    "allow": { "type": "array", "items": { "type": "string" }, "description": "With net=filtered: hosts the sandbox may reach, as host, *.domain or host:port. Ports 80 and 443 unless a port is given." }
                }
            }
        },
        {
            "name": "sandbox_exec",
            "description": "Run a command inside a sandbox and return its exit code, stdout and stderr.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Sandbox id from sandbox_create." },
                    "command": { "type": "string", "description": "Shell command line, run with /bin/sh -c." },
                    "argv": { "type": "array", "items": { "type": "string" }, "description": "Alternative to command: exact argument vector, no shell." },
                    "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Extra environment variables." },
                    "cwd": { "type": "string", "description": "Working directory. Default /root." },
                    "stdin": { "type": "string", "description": "Text to feed to the command's standard input." },
                    "timeout_ms": { "type": "integer", "description": "Kill the command after this long. Default 120000." }
                },
                "required": ["id"]
            }
        },
        {
            "name": "sandbox_write_file",
            "description": "Write a text file inside a sandbox, creating parent directories.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "path": { "type": "string", "description": "Absolute path in the sandbox." },
                    "content": { "type": "string" }
                },
                "required": ["id", "path", "content"]
            }
        },
        {
            "name": "sandbox_read_file",
            "description": "Read a text file from a sandbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "path": { "type": "string", "description": "Absolute path in the sandbox." }
                },
                "required": ["id", "path"]
            }
        },
        {
            "name": "sandbox_fork",
            "description": "Create a new sandbox whose disk starts as a copy of an existing sandbox's disk (files carry over, running processes do not). Use it to try alternatives from the same starting point.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }
        },
        {
            "name": "sandbox_snapshot",
            "description": "Save a sandbox's disk as a named image that later sandbox_create calls can start from.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" }, "name": { "type": "string" } },
                "required": ["id", "name"]
            }
        },
        {
            "name": "sandbox_images",
            "description": "List available images, with what each contains and the hosts its package manager needs (for a filtered network allow list).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "sandbox_list",
            "description": "List the sandboxes this session created.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "sandbox_destroy",
            "description": "Stop a sandbox and discard everything in it.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }
        }
    ])
}

/// Folders an agent may share into a sandbox: `PORTAL_MCP_MOUNT_ROOTS`
/// (colon-separated), default the directory this server was started in.
/// Without this, an agent could mount any host folder and the sandbox would
/// protect nothing.
///
/// Each host path is replaced by the resolved absolute path that was checked,
/// so the daemon mounts exactly what was approved here.
fn check_mounts(mounts: &mut Value) -> Result<(), String> {
    let roots: Vec<std::path::PathBuf> = match std::env::var("PORTAL_MCP_MOUNT_ROOTS") {
        Ok(list) => list.split(':').filter(|r| !r.is_empty()).filter_map(|r| std::fs::canonicalize(r).ok()).collect(),
        Err(_) => std::env::current_dir().and_then(std::fs::canonicalize).into_iter().collect(),
    };
    for m in mounts.as_array_mut().into_iter().flatten() {
        let host = m["host"].as_str().ok_or("mount needs host")?.to_string();
        let real = std::fs::canonicalize(&host).map_err(|e| format!("mount {host}: {e}"))?;
        if !roots.iter().any(|root| real.starts_with(root)) {
            return Err(format!("mount {host}: outside the folders this server may share"));
        }
        m["host"] = json!(real);
    }
    Ok(())
}

fn sandbox_exec(args: &Value) -> Result<Value, String> {
    let id = owned(args)?;
    let argv: Vec<String> = match (args["command"].as_str(), args["argv"].as_array()) {
        (Some(command), _) => vec!["/bin/sh".into(), "-c".into(), command.into()],
        (None, Some(argv)) => argv.iter().filter_map(|a| a.as_str().map(String::from)).collect(),
        (None, None) => return Err("provide command or argv".into()),
    };
    if argv.is_empty() {
        return Err("argv is empty".into());
    }
    let env = args["env"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
        .collect();
    let req = ExecRequest { argv, env, cwd: args["cwd"].as_str().map(String::from), ..Default::default() };
    let stdin = args["stdin"]
        .as_str()
        .map(|s| Box::new(std::io::Cursor::new(s.as_bytes().to_vec())) as Box<dyn std::io::Read + Send>);
    let timeout = Duration::from_millis(args["timeout_ms"].as_u64().unwrap_or(120_000));

    let (mut out, mut err, mut truncated) = (Vec::new(), Vec::new(), false);
    let code = client::exec(id, &req, stdin, Some(timeout), |kind, data| {
        let buf = if kind == proto::STDOUT { &mut out } else { &mut err };
        let room = MAX_OUTPUT.saturating_sub(buf.len());
        truncated |= data.len() > room;
        buf.extend_from_slice(&data[..data.len().min(room)]);
    })?;
    Ok(json!({
        "exit_code": code,
        "stdout": String::from_utf8_lossy(&out),
        "stderr": String::from_utf8_lossy(&err),
        "truncated": truncated,
    }))
}

fn call(name: &str, args: &Value) -> Result<Value, String> {
    let strip = |mut v: Value| {
        v.as_object_mut().map(|o| o.remove("ok"));
        v
    };
    match name {
        "sandbox_create" => {
            let mut req = args.clone();
            if !req.is_object() {
                req = json!({});
            }
            req["op"] = json!("create");
            for key in ["raw_disk", "root_disk", "boot_disk", "data_disk", "volumes", "binds", "tmpfs", "l2"] {
                req.as_object_mut().map(|o| o.remove(key)); // host paths are not for agents
            }
            check_mounts(&mut req["mounts"])?;
            client::request(&req).map(strip).map(adopt)
        }
        "sandbox_exec" => sandbox_exec(args),
        "sandbox_write_file" => {
            let (id, path) = (owned(args)?, args["path"].as_str().ok_or("missing path")?);
            let content = args["content"].as_str().ok_or("missing content")?.as_bytes().to_vec();
            let bytes = content.len();
            client::write_file(id, path, Box::new(std::io::Cursor::new(content)))?;
            Ok(json!({ "bytes_written": bytes }))
        }
        "sandbox_read_file" => {
            let (id, path) = (owned(args)?, args["path"].as_str().ok_or("missing path")?);
            let data = client::read_file(id, path)?;
            let truncated = data.len() > MAX_OUTPUT;
            let text = String::from_utf8_lossy(&data[..data.len().min(MAX_OUTPUT)]).into_owned();
            Ok(json!({ "content": text, "truncated": truncated }))
        }
        "sandbox_fork" => client::request(&json!({ "op": "fork", "id": owned(args)? })).map(strip).map(adopt),
        "sandbox_snapshot" => {
            // Names Portal itself boots from are not an agent's to claim, even
            // while the real image is not installed yet.
            // The Mac's disk ignores case, so "Docker" would land on "docker".
            let name = args["name"].as_str().ok_or("name must be a string")?;
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
                return Err("image name must be lowercase letters, digits and dashes".into());
            }
            if ["minimal", "kernel-alpine", "alpine", "docker", "containers", "podman"].contains(&name)
                || name.starts_with("portal")
            {
                return Err(format!("image name '{name}' is reserved"));
            }
            client::request(&json!({ "op": "snapshot", "id": owned(args)?, "name": name })).map(strip)
        }
        "sandbox_images" => client::request(&json!({ "op": "images" })).map(strip),
        "sandbox_list" => {
            let mut reply = client::request(&json!({ "op": "list" })).map(strip)?;
            let mine = OWNED.lock().unwrap().clone();
            if let Some(rows) = reply["sandboxes"].as_array_mut() {
                rows.retain(|r| mine.iter().any(|id| r["id"] == id.as_str()));
            }
            reply.as_object_mut().map(|o| o.remove("warm"));
            Ok(reply)
        }
        "sandbox_destroy" => {
            let id = owned(args)?.to_string();
            let reply = client::request(&json!({ "op": "destroy", "id": id })).map(strip);
            OWNED.lock().unwrap().retain(|o| o != &id);
            reply
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}

fn respond(msg: &Value) -> Option<Value> {
    let id = msg.get("id")?.clone(); // notifications get no reply
    let result = match msg["method"].as_str().unwrap_or("") {
        "initialize" => Ok(json!({
            "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "portal", "version": env!("CARGO_PKG_VERSION") },
            "instructions": "Portal runs commands in disposable Linux micro-VMs. Create a sandbox, exec in it as often as needed (state persists between calls), destroy it when done."
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => {
            let params = &msg["params"];
            let outcome = call(params["name"].as_str().unwrap_or(""), &params["arguments"]);
            let (text, is_error) = match outcome {
                Ok(v) => (v.to_string(), false),
                Err(e) => (e, true),
            };
            Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }))
        }
        other => Err(json!({ "code": -32601, "message": format!("method not found: {other}") })),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
    })
}

pub fn run() -> ! {
    let mut stdout = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => respond(&msg),
            Err(e) => Some(json!({
                "jsonrpc": "2.0", "id": null,
                "error": { "code": -32700, "message": format!("parse error: {e}") }
            })),
        };
        if let Some(reply) = reply {
            if writeln!(stdout, "{reply}").and_then(|_| stdout.flush()).is_err() {
                break;
            }
        }
    }
    std::process::exit(0);
}
