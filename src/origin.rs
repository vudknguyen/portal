//! Who asked: the program on the other end of a Docker API connection, and
//! the coding agent and app it runs under.
//!
//! AI agents start containers and stacks and leave them running. To say
//! which agent started what, and later to act when that agent is gone, the
//! daemon looks at the process that connected (the socket says which), and
//! walks up its parents: `docker compose up` ← zsh ← claude ← Terminal.
//! What it reads of each is its program, command line, working directory
//! and start time; never its environment, which holds tokens.

use serde_json::{Value, json};
use std::os::fd::AsRawFd;

/// The agent a request came from: one run of it, by process and start time
/// (a process ID alone is reused).
#[derive(Clone, Debug, PartialEq)]
pub struct Agent {
    pub name: String,
    pub pid: i32,
    pub started: u64,
    /// Its session, when its command line names one (`claude --resume <id>`).
    pub session: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Origin {
    /// The command that asked, as typed: `docker compose up -d`. Values
    /// that may be secrets are left out.
    pub command: String,
    /// Its working directory.
    pub cwd: String,
    pub agent: Option<Agent>,
    /// The Mac app it runs in: Terminal, iTerm, Cursor, Portal…
    pub app: Option<String>,
}

/// The process on the other end of a local socket.
pub fn peer_pid(socket: &impl AsRawFd) -> Option<i32> {
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let ok = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            &mut pid as *mut _ as *mut _,
            &mut len,
        )
    } == 0;
    (ok && pid > 0).then_some(pid)
}

/// Where a request from process `pid` came from.
pub fn of(pid: i32) -> Option<Origin> {
    let me = Process::read(pid)?;
    let mut origin =
        Origin { command: command_line(&me.argv, &me.path), cwd: cwd(pid).unwrap_or_default(), ..Origin::default() };
    let mut at = me.parent;
    for _ in 0..32 {
        if at <= 1 {
            break;
        }
        let Some(process) = Process::read(at) else { break };
        if origin.agent.is_none() {
            if let Some(name) = agent_name(&process.path, &process.argv) {
                origin.agent = Some(Agent {
                    name: name.to_string(),
                    pid: at,
                    started: process.started,
                    session: session(&process.argv),
                });
            }
        }
        if let Some(app) = app_name(&process.path) {
            // The outermost app: Cursor, not its helper.
            origin.app = Some(app);
        }
        at = process.parent;
    }
    // A command run by the app itself (Portal's window, Docker Desktop's).
    if origin.app.is_none() {
        origin.app = app_name(&me.path);
    }
    Some(origin)
}

/// Whether that run of an agent is still going.
pub fn alive(agent: &Agent) -> bool {
    Process::read(agent.pid).is_some_and(|p| p.started == agent.started)
}

impl Origin {
    pub fn to_json(&self) -> Value {
        json!({
            "Command": self.command, "Cwd": self.cwd, "App": self.app,
            "Agent": self.agent.as_ref().map(|a| json!({ "Name": a.name, "Pid": a.pid, "Started": a.started, "Session": a.session })),
        })
    }

    pub fn from_json(value: &Value) -> Option<Origin> {
        let agent = &value["Agent"];
        Some(Origin {
            command: value["Command"].as_str()?.to_string(),
            cwd: value["Cwd"].as_str().unwrap_or("").to_string(),
            app: value["App"].as_str().map(String::from),
            agent: agent["Name"].as_str().map(|name| Agent {
                name: name.to_string(),
                pid: agent["Pid"].as_i64().unwrap_or(0) as i32,
                started: agent["Started"].as_u64().unwrap_or(0),
                session: agent["Session"].as_str().map(String::from),
            }),
        })
    }

    /// One line for people: `Claude Code in Terminal: docker compose up -d`.
    pub fn describe(&self) -> String {
        let who = match (&self.agent, &self.app) {
            (Some(agent), Some(app)) => format!("{} in {app}", agent.name),
            (Some(agent), None) => agent.name.clone(),
            (None, Some(app)) => app.clone(),
            (None, None) => "a command".to_string(),
        };
        format!("{who}: {}", self.command)
    }
}

struct Process {
    parent: i32,
    started: u64,
    path: String,
    argv: Vec<String>,
}

impl Process {
    fn read(pid: i32) -> Option<Process> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut _, size) } != size {
            return None;
        }
        let mut path = vec![0u8; 4096];
        let n = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr() as *mut _, path.len() as u32) };
        path.truncate(n.max(0) as usize);
        Some(Process {
            parent: info.pbi_ppid as i32,
            started: info.pbi_start_tvsec,
            path: String::from_utf8_lossy(&path).into_owned(),
            argv: arguments(pid).unwrap_or_default(),
        })
    }
}

/// A process's command line (KERN_PROCARGS2: argc, the program's path,
/// padding, the arguments, then the environment, which is not read).
fn arguments(pid: i32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut _, &mut size, std::ptr::null_mut(), 0) } != 0
    {
        return None;
    }
    buf.truncate(size);
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?) as usize;
    let mut rest = &buf[4..];
    // The program's path, then NULs up to the arguments.
    let end = rest.iter().position(|&b| b == 0)?;
    rest = &rest[end..];
    let start = rest.iter().position(|&b| b != 0)?;
    rest = &rest[start..];
    Some(rest.split(|&b| b == 0).take(argc).map(|arg| String::from_utf8_lossy(arg).into_owned()).collect())
}

fn cwd(pid: i32) -> Option<String> {
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
    if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, &mut info as *mut _ as *mut _, size) } != size {
        return None;
    }
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(info.pvi_cdir.vip_path.as_ptr() as *const u8, 1024) };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    Some(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Coding agents, by the program they run as, or the script a runtime
/// (node, bun, python) runs for them.
const AGENTS: &[(&str, &str)] = &[
    ("claude", "Claude Code"),
    ("claude-code", "Claude Code"),
    ("codex", "Codex"),
    ("cursor-agent", "Cursor Agent"),
    ("gemini", "Gemini CLI"),
    ("aider", "Aider"),
    ("goose", "Goose"),
    ("opencode", "opencode"),
    ("amp", "Amp"),
    ("copilot", "Copilot CLI"),
    ("droid", "Droid"),
    ("crush", "Crush"),
    ("qwen", "Qwen Code"),
];

fn agent_name(path: &str, argv: &[String]) -> Option<&'static str> {
    let known = |name: &str| AGENTS.iter().find(|(program, _)| *program == name).map(|(_, agent)| *agent);
    // By the name it was started as, too: Claude Code's program file is
    // named for its version (`…/claude/versions/2.1.3`).
    let started_as = argv.first().map(|arg| base(arg)).unwrap_or("");
    if let Some(agent) = known(base(path)).or_else(|| known(started_as)) {
        return Some(agent);
    }
    let runtime = matches!(base(path), "node" | "bun" | "deno") || base(path).starts_with("python");
    if !runtime {
        return None;
    }
    // The script: `node /…/bin/codex`, `node /…/@anthropic-ai/claude-code/cli.js`.
    let script = argv.iter().skip(1).find(|arg| !arg.starts_with('-'))?;
    known(base(script)).or_else(|| script.split('/').rev().skip(1).find_map(known))
}

/// The session an agent's command line names.
fn session(argv: &[String]) -> Option<String> {
    let at = argv
        .iter()
        .position(|arg| matches!(arg.as_str(), "--resume" | "-r" | "--session-id" | "--session" | "resume"))?;
    argv.get(at + 1).filter(|id| !id.starts_with('-') && id.len() >= 8).cloned()
}

/// The app a program belongs to: `/Applications/Cursor.app/Contents/…` is
/// Cursor (and so are its helpers, deeper inside).
fn app_name(path: &str) -> Option<String> {
    let bundle = path.split(".app/").next().filter(|first| first.len() < path.len())?;
    Some(base(bundle).to_string())
}

/// Option names whose value is a secret: `--password`, `--auth-token`…
const SECRET_OPTIONS: [&str; 6] = ["password", "token", "secret", "auth", "key", "credential"];

/// What may be a secret on its own: a long run of letters, digits and the
/// like with nothing of a path, address or image name in it.
fn looks_secret(arg: &str) -> bool {
    arg.len() >= 24
        && !arg.contains(['/', ':', '.', '@'])
        && arg.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_+=".contains(&b))
}

/// A URL without what may hold secrets: user name and password
/// (`scheme://…@host/path`), and the query and fragment (`?…`). Anything up
/// to the last `@` counts as user info, so a password with a `/` in it is
/// hidden too, at the cost of a path with an `@` in it.
fn without_userinfo(arg: &str) -> String {
    let Some((scheme, rest)) = arg.split_once("://") else { return arg.to_string() };
    let (rest, query) = match rest.find(['?', '#']) {
        Some(at) => (&rest[..at], "?…"),
        None => (rest, ""),
    };
    match rest.rfind('@') {
        Some(at) => format!("{scheme}://…{}{query}", &rest[at..]),
        None => format!("{scheme}://{rest}{query}"),
    }
}

/// The command as typed, with what may be secrets left out: everything
/// after `login`, the values of `KEY=VALUE` arguments and of options for
/// passwords, tokens and keys, user names and passwords in URLs, inline
/// scripts (anything with a space in it) and long token-like words.
fn command_line(argv: &[String], path: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut hide_next = false;
    let mut hide_rest = false;
    for (i, arg) in argv.iter().enumerate() {
        // A CLI plugin runs as `docker-<name> <name> …`: `docker <name> …`.
        let plugin = base(&argv[0]).strip_prefix("docker-").filter(|name| argv.get(1).is_some_and(|a| a == name));
        let word = if i == 0 {
            match base(arg) {
                _ if plugin.is_some() => continue,
                name if name.is_empty() => base(path).to_string(),
                name => name.to_string(),
            }
        } else if i == 1 && plugin.is_some() {
            format!("docker {arg}")
        } else if hide_rest {
            if words.last().is_some_and(|w| w == "…") {
                continue;
            }
            "…".to_string()
        } else if hide_next {
            hide_next = false;
            "…".to_string()
        } else if arg.contains(char::is_whitespace) || looks_secret(arg) {
            "…".to_string()
        } else if let Some((key, _)) =
            arg.split_once('=').filter(|(key, _)| !key.is_empty() && !key.contains('/') && !key.contains("://"))
        {
            format!("{key}=…")
        } else if arg.contains("://") {
            without_userinfo(arg)
        } else {
            let lower = arg.to_ascii_lowercase();
            hide_next = lower.starts_with('-') && SECRET_OPTIONS.iter().any(|word| lower.contains(word));
            hide_rest = arg == "login";
            arg.clone()
        };
        words.push(word);
    }
    let line = words.join(" ");
    if line.chars().count() > 240 { line.chars().take(240).collect::<String>() + "…" } else { line }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split(' ').map(String::from).collect()
    }

    #[test]
    fn commands_hide_secrets() {
        assert_eq!(
            command_line(&args("/usr/local/bin/docker run -e TOKEN=abc -p 80:80 nginx"), ""),
            "docker run -e TOKEN=… -p 80:80 nginx"
        );
        assert_eq!(command_line(&args("docker login --password hunter2 -u me"), ""), "docker login …");
        assert_eq!(command_line(&args("/x/docker-compose compose up -d"), ""), "docker compose up -d");
        assert_eq!(command_line(&args("/x/docker-buildx buildx build -t a ."), ""), "docker buildx build -t a .");
        assert_eq!(command_line(&args("docker-compose up"), ""), "docker-compose up");
        assert_eq!(command_line(&args("docker run -v /a=b:/c img"), ""), "docker run -v /a=b:/c img");
        assert_eq!(command_line(&args("docker login -u me -p hunter2 ghcr.io"), ""), "docker login …");
        assert_eq!(
            command_line(&args("docker build https://bob:s3cret@github.com/x/y.git"), ""),
            "docker build https://…@github.com/x/y.git"
        );
        assert_eq!(command_line(&args("docker run -e API=https://x.io/?key=abc img"), ""), "docker run -e API=… img");
        assert_eq!(
            command_line(&args("docker build https://x.io/repo.git?token=abc#main"), ""),
            "docker build https://x.io/repo.git?…"
        );
        assert_eq!(
            command_line(&args("docker build https://bob:pa/ss@x.io/r.git"), ""),
            "docker build https://…@x.io/r.git"
        );
        assert_eq!(command_line(&args("docker run --api-key abc img"), ""), "docker run --api-key … img");
        assert_eq!(command_line(&args("docker run img ghp_abcdefghijklmnopqrstuvwxyz0123"), ""), "docker run img …");
        let script = vec![
            "docker".into(),
            "run".into(),
            "img".into(),
            "sh".into(),
            "-c".into(),
            "curl -H 'Authorization: Bearer x'".into(),
        ];
        assert_eq!(command_line(&script, ""), "docker run img sh -c …");
    }

    #[test]
    fn agents_by_program_or_script() {
        assert_eq!(agent_name("/Users/me/.local/bin/claude", &args("claude --resume abc")), Some("Claude Code"));
        assert_eq!(agent_name("/Users/me/.local/share/claude/versions/2.1.3", &args("claude")), Some("Claude Code"));
        assert_eq!(
            agent_name(
                "/opt/homebrew/bin/node",
                &args("node /opt/homebrew/lib/node_modules/@openai/codex/bin/codex.js")
            ),
            Some("Codex")
        );
        assert_eq!(
            agent_name("/opt/homebrew/bin/node", &args("node /x/@anthropic-ai/claude-code/cli.js")),
            Some("Claude Code")
        );
        assert_eq!(agent_name("/bin/zsh", &args("-zsh")), None);
        assert_eq!(agent_name("/opt/homebrew/bin/node", &args("node server.js")), None);
    }

    #[test]
    fn apps_and_sessions() {
        assert_eq!(
            app_name("/Applications/Cursor.app/Contents/Frameworks/Cursor Helper (Plugin).app/Contents/MacOS/x"),
            Some("Cursor".into())
        );
        assert_eq!(app_name("/bin/zsh"), None);
        assert_eq!(session(&args("claude --resume d6213bdd-8c83")), Some("d6213bdd-8c83".into()));
        assert_eq!(session(&args("claude")), None);
    }

    #[test]
    fn this_process_is_found() {
        let origin = of(std::process::id() as i32).expect("own process");
        assert!(!origin.command.is_empty());
        assert!(!origin.cwd.is_empty());
    }
}
