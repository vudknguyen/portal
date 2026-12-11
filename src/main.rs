//! Portal: a container runtime for the Mac, built on Apple's
//! Virtualization.framework. Containers and sandboxes each run in their own
//! lightweight Linux VM.
//!
//! One binary, several roles: the CLI, `daemon` (portald), `runner` (one per
//! VM, spawned by the daemon) and `mcp` (the interface for AI agents).

use std::io::Write;
use std::time::Duration;

use portal_proto::{self as proto, ExecRequest};
use serde_json::{json, Value};

mod client;
mod context;
mod daemon;
mod docker;
mod dockerapi;
mod egress;
mod mcp;
mod origin;
mod rules;
mod paths;
mod runner;
mod spike;
mod switch;
mod vm;

const USAGE: &str = "\
usage:
  portal create [--image NAME] [--cpus N] [--mem MB] [--net none|nat|filtered]
                [--allow HOST]...   (filtered: host, *.domain or host:port)
                [--mount HOST_DIR:GUEST_DIR[:ro]]...       start a sandbox, print its id
  portal exec [-i] [-e K=V] [-w DIR] [--timeout SECS] ID [--] CMD [ARG...]
  portal run  [create and exec options] [--] CMD [ARG...]  create, exec, destroy
  portal fork ID                                           new sandbox from a copy of ID's disk
  portal snapshot ID NAME                                  save ID's disk as image NAME
  portal images                                            list images
  portal rmi NAME...                                       delete images
  portal forward ID HOST GUEST                             HOST: port on localhost, or a socket path
                                                           GUEST: port, unix:/path or tcp:host:port
  portal docker up [--activate] | down | env               Docker API for docker and docker compose;
                                                           --activate makes it the current Docker context
  portal docker activate | deactivate                      switch the current Docker context to Portal, or back
  portal cp SRC DST                                        copy one file; one side is ID:PATH
  portal ls                                                list sandboxes
  portal rm ID...                                          destroy sandboxes
  portal mcp                                               MCP server on stdio
  portal daemon | shutdown                                 run or stop portald
  portal --version                                         print the version";

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("portal: {msg}");
    std::process::exit(125);
}

#[derive(Default)]
struct Options {
    create: Value,
    env: Vec<(String, String)>,
    cwd: Option<String>,
    stdin: bool,
    timeout: Option<Duration>,
}

/// Parse leading flags; returns the options and the remaining arguments.
fn parse(args: &[String]) -> (Options, &[String]) {
    let mut opts = Options { create: json!({ "op": "create" }), ..Default::default() };
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let mut value = || {
            i += 1;
            args.get(i).cloned().unwrap_or_else(|| fail(format!("{flag} needs a value")))
        };
        let number = |s: String| s.parse::<u64>().unwrap_or_else(|_| fail(format!("{flag}: not a number: {s}")));
        match flag {
            "--image" => opts.create["image"] = json!(value()),
            "--cpus" => opts.create["cpus"] = json!(number(value())),
            "--mem" => opts.create["mem_mb"] = json!(number(value())),
            "--net" => opts.create["net"] = json!(value()),
            "--allow" => {
                let hosts: Vec<Value> = value().split(',').map(|h| json!(h)).collect();
                match opts.create["allow"].as_array_mut() {
                    Some(list) => list.extend(hosts),
                    None => opts.create["allow"] = json!(hosts),
                }
            }
            "--mount" => {
                let spec = value();
                let (spec, ro) = spec.strip_suffix(":ro").map_or((spec.as_str(), false), |s| (s, true));
                let (host, guest) = spec.rsplit_once(':').unwrap_or_else(|| fail("--mount expects HOST_DIR:GUEST_DIR[:ro]"));
                let host = std::fs::canonicalize(host).unwrap_or_else(|e| fail(format!("mount {host}: {e}")));
                let mount = json!({ "host": host, "guest": guest, "ro": ro });
                match opts.create["mounts"].as_array_mut() {
                    Some(list) => list.push(mount),
                    None => opts.create["mounts"] = json!([mount]),
                }
            }
            "--raw-disk" => opts.create["raw_disk"] = json!(value()),
            "-e" | "--env" => {
                let kv = value();
                let (k, v) = kv.split_once('=').unwrap_or_else(|| fail("-e expects KEY=VALUE"));
                opts.env.push((k.to_string(), v.to_string()));
            }
            "-w" | "--workdir" => opts.cwd = Some(value()),
            "-i" | "--interactive" => opts.stdin = true,
            "--timeout" => opts.timeout = Some(Duration::from_secs(number(value()))),
            "--" => {
                i += 1;
                break;
            }
            _ if flag.starts_with('-') => fail(format!("unknown option {flag}\n{USAGE}")),
            _ => break,
        }
        i += 1;
    }
    (opts, &args[i..])
}

fn exec(id: &str, opts: Options, command: &[String]) -> Result<i32, String> {
    let command = match command {
        [first, rest @ ..] if first == "--" => rest,
        other => other,
    };
    if command.is_empty() {
        fail(format!("missing command\n{USAGE}"));
    }
    let req = ExecRequest { argv: command.to_vec(), env: opts.env, cwd: opts.cwd, ..Default::default() };
    let stdin = opts.stdin.then(|| Box::new(std::io::stdin()) as Box<dyn std::io::Read + Send>);
    let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr().lock());
    client::exec(id, &req, stdin, opts.timeout, |kind, data| {
        let _ = if kind == proto::STDOUT {
            out.write_all(data).and_then(|_| out.flush())
        } else {
            err.write_all(data)
        };
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first() else { fail(USAGE) };
    let rest = &args[1..];
    let ok = |r: Result<Value, String>| r.unwrap_or_else(|e| fail(e));

    match command.as_str() {
        "daemon" => daemon::run(),
        "runner" => runner::run(rest),
        // Join standard input and output, both sockets, until either ends.
        "pipe" => {
            use std::os::fd::FromRawFd;
            runner::pipe(unsafe { std::fs::File::from_raw_fd(0) }, unsafe { std::fs::File::from_raw_fd(1) });
            std::process::exit(0);
        }
        "mcp" => mcp::run(),
        "spike" => spike::boot::run(args),
        "create" => {
            let (opts, _) = parse(rest);
            let created = ok(client::request(&opts.create));
            println!("{}", created["id"].as_str().unwrap_or(""));
            if std::env::var_os("PORTAL_VERBOSE").is_some() {
                eprintln!("create: {} ms, pooled: {}", created["create_ms"], created["pooled"]);
            }
        }
        "exec" => {
            let (opts, rest) = parse(rest);
            let Some((id, command)) = rest.split_first() else { fail(USAGE) };
            std::process::exit(exec(id, opts, command).unwrap_or_else(|e| fail(e)));
        }
        "run" => {
            let (opts, command) = parse(rest);
            let created = ok(client::request(&opts.create));
            let id = created["id"].as_str().unwrap_or("").to_string();
            let result = exec(&id, opts, command);
            let _ = client::request(&json!({ "op": "destroy", "id": id }));
            std::process::exit(result.unwrap_or_else(|e| fail(e)));
        }
        "ls" => {
            let reply = ok(client::request(&json!({ "op": "list" })));
            println!("{:<10} {:<12} {:>4} {:>7} {:>8}  STATE", "ID", "IMAGE", "CPUS", "MEM", "BOOT");
            for s in reply["sandboxes"].as_array().into_iter().flatten() {
                println!(
                    "{:<10} {:<12} {:>4} {:>5}MB {:>6}ms  {}",
                    s["id"].as_str().unwrap_or(""),
                    s["image"].as_str().unwrap_or(""),
                    s["cpus"],
                    s["mem_mb"],
                    s["boot_ms"],
                    s["state"].as_str().unwrap_or("")
                );
            }
            println!("warm pool: {}", reply["warm"]);
        }
        "fork" => {
            let [id] = rest else { fail(USAGE) };
            let forked = ok(client::request(&json!({ "op": "fork", "id": id })));
            println!("{}", forked["id"].as_str().unwrap_or(""));
            if std::env::var_os("PORTAL_VERBOSE").is_some() {
                eprintln!("fork: {} ms", forked["create_ms"]);
            }
        }
        "snapshot" => {
            let [id, name] = rest else { fail(USAGE) };
            ok(client::request(&json!({ "op": "snapshot", "id": id, "name": name })));
        }
        "images" => {
            let reply = ok(client::request(&json!({ "op": "images" })));
            for image in reply["images"].as_array().into_iter().flatten() {
                let disk = match image["disk_bytes"].as_u64() {
                    Some(bytes) => format!("disk, {} MB max", bytes >> 20),
                    None => "runs from memory".to_string(),
                };
                println!("{:<16} {disk}", image["name"].as_str().unwrap_or(""));
            }
        }
        "forward" => {
            let [id, host, guest] = rest else { fail(USAGE) };
            let host = match host.parse::<u16>() {
                Ok(port) => format!("tcp:127.0.0.1:{port}"),
                Err(_) => std::path::absolute(host).unwrap_or_else(|e| fail(e)).to_string_lossy().into_owned(),
            };
            let guest = match guest.parse::<u16>() {
                Ok(port) => format!("tcp:127.0.0.1:{port}"),
                Err(_) => guest.clone(),
            };
            ok(client::request(&json!({ "op": "forward", "id": id, "host": host, "guest": guest })));
        }
        "docker" => docker::run(rest).unwrap_or_else(|e| fail(e)),
        "rmi" => {
            for name in rest {
                ok(client::request(&json!({ "op": "remove_image", "name": name })));
            }
        }
        "cp" => {
            let [src, dst] = rest else { fail(USAGE) };
            let result = match (src.split_once(':'), dst.split_once(':')) {
                (None, Some((id, path))) => std::fs::File::open(src)
                    .map_err(|e| format!("{src}: {e}"))
                    .and_then(|f| client::write_file(id, path, Box::new(f))),
                (Some((id, path)), None) => client::read_file(id, path)
                    .and_then(|data| std::fs::write(dst, data).map_err(|e| format!("{dst}: {e}"))),
                _ => fail("cp: exactly one of SRC and DST must be ID:PATH"),
            };
            result.unwrap_or_else(|e| fail(e));
        }
        "rm" | "destroy" => {
            for id in rest {
                ok(client::request(&json!({ "op": "destroy", "id": id })));
            }
        }
        "shutdown" => {
            // The daemon exits without replying; a closed connection is success.
            if std::os::unix::net::UnixStream::connect(paths::daemon_socket()).is_ok() {
                let _ = client::request(&json!({ "op": "shutdown" }));
            }
        }
        "-h" | "--help" | "help" => println!("{USAGE}"),
        "-V" | "--version" | "version" => println!("portal {}", env!("CARGO_PKG_VERSION")),
        other => fail(format!("unknown command {other}\n{USAGE}")),
    }
}
