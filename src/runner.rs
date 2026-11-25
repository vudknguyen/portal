//! Per-VM runner process: owns one VM and nothing else.
//!
//!   portal runner kernel=P initramfs=P socket=P console=P
//!                 [cpus=N] [mem=MB] [disk=P [root=1]] [data=P]...
//!                 [volume=ro|rw:GUEST_PATH:P]... [tmpfs=GUEST_PATH]...
//!                 [bind=ro|rw:GUEST_SOURCE:GUEST_PATH]...
//!                 [net=none|nat|filtered [allow=HOST,HOST...]] [mac=ADDRESS]
//!                 [fallback=ADDRESS:GATEWAY] [dhcp=off]
//!                 [share=ro|rw:GUEST_PATH:HOST_PATH]...
//!
//! Once the guest agent is up it listens on <socket>; each client connection
//! becomes one vsock connection to the agent, with bytes piped both ways and
//! never parsed.
//!
//! The daemon drives the runner over its standard streams. stdout carries
//! "ready <ms>", then "ok" or "err ..." per command. stdin takes "pause",
//! "resume", "forward <host-address> <guest-address>" (a host Unix socket
//! path or tcp:127.0.0.1:PORT whose connections tunnel to a socket inside
//! the guest) and "unforward <host-address>". EOF on stdin (daemon gone or
//! sandbox destroyed) ends the process and the VM.

use std::fs::File;
use std::io::{BufRead, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::collections::HashMap;
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Instant;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2_foundation::{NSError, NSRunLoop};
use objc2_virtualization::{VZVirtioSocketConnection, VZVirtioSocketDevice, VZVirtualMachine};

use crate::vm::{self, MainOnly};

fn die(msg: &str) -> ! {
    println!("err {msg}");
    std::process::exit(1);
}

fn describe(err: *mut NSError) -> Option<String> {
    unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string())
}

/// Open a new vsock connection to the guest agent's session port.
fn connect_guest(socket: &Arc<MainOnly<Retained<VZVirtioSocketDevice>>>) -> Result<RawFd, String> {
    let (tx, rx) = channel();
    let socket = socket.clone();
    DispatchQueue::main().exec_async(move || {
        let done = RcBlock::new(move |conn: *mut VZVirtioSocketConnection, err: *mut NSError| {
            let result = match unsafe { conn.as_ref() } {
                Some(c) => Ok(unsafe { libc::dup(c.fileDescriptor()) }),
                None => Err(describe(err).unwrap_or_else(|| "connect failed".into())),
            };
            tx.send(result).ok();
        });
        unsafe { socket.get().connectToPort_completionHandler(portal_proto::SESSION_PORT, &done) };
    });
    rx.recv().map_err(|_| "runner is shutting down".to_string())?
}

fn copy(mut from: impl Read, mut to: impl Write) {
    let mut buf = vec![0u8; portal_proto::CHUNK + 5];
    while let Ok(n) = from.read(&mut buf) {
        if n == 0 || to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
}

pub fn pipe(client: File, guest: File) {
    let (Ok(client2), Ok(guest2)) = (client.try_clone(), guest.try_clone()) else { return };
    let up = std::thread::spawn(move || {
        copy(&client2, &guest2);
        unsafe { libc::shutdown(guest2.as_raw_fd(), libc::SHUT_WR) };
    });
    copy(&guest, &client);
    // Guest side is finished: unblock the upstream copy too.
    unsafe { libc::shutdown(client.as_raw_fd(), libc::SHUT_RDWR) };
    let _ = up.join();
}

fn as_file(stream: impl Into<OwnedFd>) -> File {
    File::from(stream.into())
}

fn serve(
    socket: Arc<MainOnly<Retained<VZVirtioSocketDevice>>>,
    ready: Receiver<RawFd>,
    path: String,
    t0: Instant,
) {
    // Keep the ready connection open for the VM's lifetime.
    let _ready = ready.recv().unwrap_or_else(|_| die("guest agent never connected"));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap_or_else(|e| die(&format!("{path}: {e}")));
    println!("ready {}", t0.elapsed().as_millis());
    for client in listener.incoming().flatten() {
        let socket = socket.clone();
        std::thread::spawn(move || match connect_guest(&socket) {
            Ok(fd) => pipe(as_file(client), unsafe { File::from_raw_fd(fd) }),
            Err(e) => eprintln!("[runner] guest connect: {e}"),
        });
    }
}

/// Active forwards by host address; setting the flag stops one.
static FORWARDS: Mutex<Option<HashMap<String, Arc<AtomicBool>>>> = Mutex::new(None);

enum HostListener {
    Unix(UnixListener),
    Tcp(TcpListener),
}

impl HostListener {
    fn accept(&self) -> std::io::Result<File> {
        match self {
            Self::Unix(l) => l.accept().map(|(s, _)| as_file(s)),
            Self::Tcp(l) => l.accept().map(|(s, _)| {
                let _ = s.set_nodelay(true);
                as_file(s)
            }),
        }
    }
}

/// Listen on a host address (Unix socket path, or tcp:127.0.0.1:PORT);
/// tunnel each connection to `target` in the guest.
fn forward(
    socket: &Arc<MainOnly<Retained<VZVirtioSocketDevice>>>,
    host: &str,
    target: &str,
) -> Result<(), String> {
    let listener = match host.strip_prefix("tcp:") {
        Some(addr) => HostListener::Tcp(TcpListener::bind(addr).map_err(|e| format!("{host}: {e}"))?),
        None => {
            let _ = std::fs::remove_file(host);
            HostListener::Unix(UnixListener::bind(host).map_err(|e| format!("{host}: {e}"))?)
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    FORWARDS.lock().unwrap().get_or_insert_default().insert(host.to_string(), stop.clone());
    let (socket, target, host) = (socket.clone(), target.to_string(), host.to_string());
    std::thread::spawn(move || {
        while let Ok(client) = listener.accept() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let (socket, target) = (socket.clone(), target.clone());
            std::thread::spawn(move || {
                let Ok(fd) = connect_guest(&socket) else { return };
                let mut guest = unsafe { File::from_raw_fd(fd) };
                let mut reply = Vec::new();
                let opened = portal_proto::write_frame(&mut guest, portal_proto::CONNECT, target.as_bytes())
                    .and_then(|()| portal_proto::read_frame(&mut guest, &mut reply));
                match opened {
                    Ok(portal_proto::EXIT) => pipe(client, guest),
                    _ => eprintln!("[runner] forward to {target}: {}", String::from_utf8_lossy(&reply)),
                }
            });
        }
        if !host.starts_with("tcp:") {
            let _ = std::fs::remove_file(&host);
        }
    });
    Ok(())
}

/// Stop a forward: flag it, then poke its listener so the accept loop sees the flag.
fn unforward(host: &str) -> Result<(), String> {
    let stop = FORWARDS.lock().unwrap().get_or_insert_default().remove(host).ok_or("no such forward")?;
    stop.store(true, Ordering::SeqCst);
    match host.strip_prefix("tcp:") {
        Some(addr) => drop(TcpStream::connect(addr)),
        None => drop(UnixStream::connect(host)),
    }
    Ok(())
}

/// Run a pause or resume on the main queue and wait for its result.
fn transition(vm: &Arc<MainOnly<Retained<VZVirtualMachine>>>, pause: bool) -> Result<(), String> {
    let (tx, rx) = channel();
    let vm = vm.clone();
    DispatchQueue::main().exec_async(move || {
        let done = RcBlock::new(move |err: *mut NSError| {
            tx.send(describe(err).map_or(Ok(()), Err)).ok();
        });
        unsafe {
            if pause {
                vm.get().pauseWithCompletionHandler(&done)
            } else {
                vm.get().resumeWithCompletionHandler(&done)
            }
        }
    });
    rx.recv().map_err(|_| "runner is shutting down".to_string())?
}

pub fn run(args: &[String]) -> ! {
    let arg = |key: &str| args.iter().find_map(|a| a.strip_prefix(key)?.strip_prefix('='));
    let need = |key: &str| arg(key).unwrap_or_else(|| die(&format!("runner: missing {key}=")));
    let socket_path = need("socket").to_string();
    let t0 = Instant::now();
    let console = File::create(need("console")).unwrap_or_else(|e| die(&format!("console log: {e}")));
    let nat = arg("net") == Some("nat");
    let mut cmdline = String::new();
    match (arg("disk"), arg("root")) {
        (Some(_), Some(_)) => cmdline.push_str("portal.root=vda "),
        (Some(_), None) => cmdline.push_str("portal.disk=1 "),
        _ => {}
    }
    if nat {
        cmdline.push_str("portal.net=dhcp ");
        // fallback=ADDRESS:GATEWAY: what the guest uses if DHCP stays silent.
        if let Some(fallback) = arg("fallback") {
            cmdline.push_str(&format!("portal.fallback={fallback} "));
        }
        if arg("dhcp") == Some("off") {
            cmdline.push_str("portal.dhcp=off ");
        }
    }
    let filtered = arg("net") == Some("filtered");
    if filtered {
        cmdline.push_str("portal.proxy=1 ");
    }
    let l2: Vec<RawFd> = args.iter().filter_map(|a| a.strip_prefix("l2=")?.parse().ok()).collect();
    if !l2.is_empty() {
        cmdline.push_str("portal.l2=1 ");
    }
    let mem_mb: u64 = arg("mem").and_then(|s| s.parse().ok()).unwrap_or(512);
    let elastic = arg("elastic").is_some();
    if elastic {
        // Zero-on-allocate would make the guest touch every page it gives up.
        cmdline.push_str(&format!("portal.memory={mem_mb} init_on_alloc=0 "));
    }
    // Persistent disks after the root disk: data=HOST_DISK is left for the
    // image to mount; volume=ro|rw:GUEST_PATH:HOST_DISK is mounted by the agent.
    let mut data: Vec<&str> = args.iter().filter_map(|a| a.strip_prefix("data=")).collect();
    for volume in args.iter().filter_map(|a| a.strip_prefix("volume=")) {
        let mut parts = volume.splitn(3, ':');
        let (Some(mode), Some(guest_path), Some(host_disk)) = (parts.next(), parts.next(), parts.next()) else {
            die(&format!("bad volume: {volume}"));
        };
        let first = if arg("disk").is_some() { b'b' } else { b'a' };
        let Some(letter) = u8::try_from(data.len()).ok().and_then(|n| first.checked_add(n)).filter(|l| *l <= b'z') else {
            die("too many volumes");
        };
        cmdline.push_str(&format!("portal.volume=vd{}:{mode}:{guest_path} ", letter as char));
        data.push(host_disk);
    }
    // bind=ro|rw:GUEST_SOURCE:GUEST_PATH and tmpfs=GUEST_PATH are the agent's
    // business alone.
    for bind in args.iter().filter_map(|a| a.strip_prefix("bind=")) {
        cmdline.push_str(&format!("portal.bind={bind} "));
    }
    for tmpfs in args.iter().filter_map(|a| a.strip_prefix("tmpfs=")) {
        cmdline.push_str(&format!("portal.tmpfs={tmpfs} "));
    }
    // share=ro|rw:GUEST_PATH:HOST_PATH, any number of times.
    let mut shares = Vec::new();
    for (n, share) in args.iter().filter_map(|a| a.strip_prefix("share=")).enumerate() {
        let mut parts = share.splitn(3, ':');
        let (Some(mode), Some(guest_path), Some(host_path)) = (parts.next(), parts.next(), parts.next()) else {
            die(&format!("bad share: {share}"));
        };
        let tag = format!("share{n}");
        cmdline.push_str(&format!("portal.mount={tag}:{mode}:{guest_path} "));
        shares.push((tag, host_path.to_string(), mode == "ro"));
    }
    let (tx, rx) = channel();
    let spec = vm::LinuxSpec {
        kernel: need("kernel"),
        initramfs: need("initramfs"),
        cpus: arg("cpus").and_then(|s| s.parse().ok()).unwrap_or(2),
        mem_mb,
        console: console.into_raw_fd(),
        cmdline: &cmdline,
        disk: arg("disk"),
        data,
        nat,
        mac: arg("mac"),
        l2,
        shares: &shares,
    };
    let (proxy_tx, proxy_rx) = channel::<RawFd>();
    let (memory_tx, memory_rx) = channel::<RawFd>();
    let machine = vm::linux(&spec, tx, filtered.then_some(proxy_tx), elastic.then_some(memory_tx))
        .unwrap_or_else(|e| die(&e));
    if let Some(balloon) = machine.balloon.clone().filter(|_| elastic) {
        // The guest watches its own memory use and asks for a size; the host
        // only applies it, clamped to what the sandbox was created with.
        let balloon = Arc::new(MainOnly(balloon));
        std::thread::spawn(move || {
            for fd in memory_rx {
                let balloon = balloon.clone();
                std::thread::spawn(move || {
                    let requests = std::io::BufReader::new(unsafe { File::from_raw_fd(fd) });
                    for line in requests.lines() {
                        let Some(want) = line.ok().and_then(|l| l.trim().parse::<u64>().ok()) else { break };
                        let bytes = want.clamp(128, mem_mb) * 1024 * 1024;
                        let balloon = balloon.clone();
                        DispatchQueue::main().exec_async(move || unsafe {
                            balloon.get().setTargetVirtualMachineMemorySize(bytes)
                        });
                    }
                });
            }
        });
    }
    if filtered {
        let policy = Arc::new(crate::egress::Policy::parse(arg("allow").unwrap_or("")));
        std::thread::spawn(move || {
            for fd in proxy_rx {
                let policy = policy.clone();
                std::thread::spawn(move || crate::egress::serve(unsafe { File::from_raw_fd(fd) }, &policy));
            }
        });
    }

    let started = RcBlock::new(|err: *mut NSError| {
        if let Some(e) = describe(err) {
            die(&format!("start: {e}"));
        }
    });
    unsafe { machine.vm.startWithCompletionHandler(&started) };

    let socket = Arc::new(MainOnly(machine.socket.clone()));
    let path = socket_path.clone();
    let serve_socket = socket.clone();
    std::thread::spawn(move || serve(serve_socket, rx, path, t0));

    let vm = Arc::new(MainOnly(machine.vm.clone()));
    let forward_socket = socket;
    let path = socket_path.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let result = match line.trim() {
                "pause" => transition(&vm, true),
                "resume" => transition(&vm, false),
                line if line.starts_with("forward ") => match line.split(' ').collect::<Vec<_>>()[..] {
                    [_, host_path, target] => forward(&forward_socket, host_path, target),
                    _ => Err("forward <host-address> <guest-address>".into()),
                },
                line if line.starts_with("unforward ") => unforward(&line["unforward ".len()..]),
                other => Err(format!("unknown command: {other}")),
            };
            match result {
                Ok(()) => println!("ok"),
                Err(e) => println!("err {e}"),
            }
        }
        let _ = std::fs::remove_file(&path);
        std::process::exit(0);
    });

    NSRunLoop::mainRunLoop().run();
    drop(machine);
    std::process::exit(0);
}
