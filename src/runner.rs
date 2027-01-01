//! Per-VM runner process: owns one VM and nothing else.
//!
//!   portal runner kernel=P initramfs=P socket=P console=P
//!                 [cpus=N] [mem=MB] [disk=P [root=1]] [data=P]...
//!                 [volume=ro|rw:GUEST_PATH:P]... [tmpfs=GUEST_PATH]...
//!                 [bind=ro|rw:GUEST_SOURCE:GUEST_PATH]...
//!                 [dev=clean [device=VM_PATH:PATH]...]
//!                 [net=none|nat|filtered [allow=HOST,HOST...]] [mac=ADDRESS]
//!                 [fallback=ADDRESS:GATEWAY] [dhcp=off]
//!                 [share=ro|rw:GUEST_PATH:HOST_PATH]...
//!
//! Once the guest agent is up it listens on <socket>; each client connection
//! becomes one vsock connection to the agent, with bytes piped both ways and
//! never parsed.
//!
//! The daemon drives the runner over <control>, a socket: one line per
//! command, answered with "ok" or "err ...". The commands are "pause",
//! "resume", "forward <host-address> <guest-address>" (a host Unix socket
//! path or tcp:127.0.0.1:PORT whose connections tunnel to a socket inside
//! the guest), "unforward <host-address>", "keep" and "l2". Standard output
//! carries one line, "ready <ms>" or "err ...", once the guest is up.
//!
//! When the daemon's connection ends (daemon gone or sandbox destroyed), so
//! do the process and the VM, unless "keep" was sent: then the VM runs on
//! and the next daemon connects to the same socket. Each private network
//! device is a socket pair with one end at the daemon's switch; the runner
//! holds that end too (l2=VM_FD,SWITCH_FD) and "l2" hands a daemon a copy,
//! attached to the "ok". Standard input closing before a daemon has
//! connected at all also ends the runner.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, channel, sync_channel};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2_foundation::{NSError, NSRunLoop};
use objc2_virtualization::{VZVirtioSocketConnection, VZVirtioSocketDevice, VZVirtualMachine};

use crate::vm::{self, MainOnly};

fn die(msg: &str) -> ! {
    // Nobody may be listening any more.
    let _ = writeln!(std::io::stdout(), "err {msg}");
    std::process::exit(1);
}

/// Set by "keep": the VM outlives the daemon.
static KEEP: AtomicBool = AtomicBool::new(false);

/// Write `text` to a socket with open files attached to it.
fn send_with_files(to: &UnixStream, text: &[u8], files: &[RawFd]) -> Result<(), String> {
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(files) as u32) } as usize;
    let mut control = vec![0u8; space];
    let mut part = libc::iovec { iov_base: text.as_ptr() as *mut _, iov_len: text.len() };
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut part;
    message.msg_iovlen = 1;
    if !files.is_empty() {
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = space as _;
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(files) as u32) as _;
            std::ptr::copy_nonoverlapping(
                files.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(header),
                std::mem::size_of_val(files),
            );
        }
    }
    match unsafe { libc::sendmsg(to.as_raw_fd(), &message, 0) } {
        n if n == text.len() as isize => Ok(()),
        _ => Err(std::io::Error::last_os_error().to_string()),
    }
}

/// The other side of `send_with_files`: one line, and the files that came
/// with it.
pub fn receive_with_files(from: &UnixStream) -> Result<(String, Vec<OwnedFd>), String> {
    let mut text = [0u8; 256];
    let mut control = [0u8; 1024];
    let mut part = libc::iovec { iov_base: text.as_mut_ptr().cast(), iov_len: text.len() };
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut part;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = control.len() as _;
    let n = unsafe { libc::recvmsg(from.as_raw_fd(), &mut message, 0) };
    if n <= 0 {
        return Err("the runner closed the connection".into());
    }
    let mut files = Vec::new();
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let count = ((*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / std::mem::size_of::<RawFd>();
                for i in 0..count {
                    let fd = std::ptr::read_unaligned(libc::CMSG_DATA(header).cast::<RawFd>().add(i));
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    files.push(OwnedFd::from_raw_fd(fd));
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    Ok((String::from_utf8_lossy(&text[..n as usize]).trim().to_string(), files))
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

/// Sleep (see `sleep`): the VM stands still until something asks for it.
static ASLEEP: AtomicBool = AtomicBool::new(false);
/// One wake at a time; the others wait for it.
static WAKING: Mutex<()> = Mutex::new(());
/// When a published port last carried traffic (seconds since 1970), and
/// how many of its connections are open.
static TRAFFIC: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static OPEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// The VM and its socket device, for waking it from any thread.
type Shared<T> = Arc<MainOnly<Retained<T>>>;
static MACHINE: std::sync::OnceLock<(Shared<VZVirtualMachine>, Shared<VZVirtioSocketDevice>)> =
    std::sync::OnceLock::new();
/// Where the sleep is marked for others to see: `<id>.asleep` next to the
/// socket, present while the VM sleeps.
static MARK: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Put the VM to sleep: paused, using no CPU, until `wake`.
fn sleep() -> Result<(), String> {
    let _one = WAKING.lock().unwrap();
    if ASLEEP.load(Ordering::SeqCst) {
        return Ok(());
    }
    let (vm, _) = MACHINE.get().ok_or("not started")?;
    transition(vm, true)?;
    ASLEEP.store(true, Ordering::SeqCst);
    if let Some(mark) = MARK.get() {
        let _ = std::fs::write(mark, b"");
    }
    Ok(())
}

/// Wake a sleeping VM, and set its clock: it stood still meanwhile. Every
/// session and every connection to a published port comes through here, so
/// whatever wants the VM finds it awake.
fn wake() -> Result<(), String> {
    if !ASLEEP.load(Ordering::SeqCst) {
        return Ok(());
    }
    let _one = WAKING.lock().unwrap();
    if !ASLEEP.load(Ordering::SeqCst) {
        return Ok(());
    }
    let (vm, socket) = MACHINE.get().ok_or("not started")?;
    transition(vm, false)?;
    ASLEEP.store(false, Ordering::SeqCst);
    if let Some(mark) = MARK.get() {
        let _ = std::fs::remove_file(mark);
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    if let Ok(fd) = connect_guest(socket) {
        let mut guest = unsafe { File::from_raw_fd(fd) };
        let command = format!("settime {} {}", now.as_secs(), now.subsec_nanos());
        let mut reply = Vec::new();
        let _ = portal_proto::write_frame(&mut guest, portal_proto::CONTROL, command.as_bytes())
            .and_then(|()| portal_proto::read_frame(&mut guest, &mut reply));
    }
    Ok(())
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
    control: std::sync::mpsc::Sender<()>,
) {
    // Keep the ready connection open for the VM's lifetime.
    let _ready = ready.recv().unwrap_or_else(|_| die("guest agent never connected"));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap_or_else(|e| die(&format!("{path}: {e}")));
    let _ = control.send(());
    let _ = writeln!(std::io::stdout(), "ready {}", t0.elapsed().as_millis());
    for client in listener.incoming().flatten() {
        let socket = socket.clone();
        std::thread::spawn(move || match wake().and_then(|()| connect_guest(&socket)) {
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

/// Counts a forwarded connection for as long as it lasts: a VM with one
/// open is not put to sleep.
struct Open;

impl Open {
    fn new() -> Self {
        OPEN.fetch_add(1, Ordering::SeqCst);
        TRAFFIC.store(unix_now(), Ordering::SeqCst);
        Self
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::SeqCst);
        TRAFFIC.store(unix_now(), Ordering::SeqCst);
    }
}

/// A tunnel to `target` in the guest.
fn dial(socket: &Arc<MainOnly<Retained<VZVirtioSocketDevice>>>, target: &str) -> Option<File> {
    let mut guest = unsafe { File::from_raw_fd(connect_guest(socket).ok()?) };
    let mut reply = Vec::new();
    let opened = portal_proto::write_frame(&mut guest, portal_proto::CONNECT, target.as_bytes())
        .and_then(|()| portal_proto::read_frame(&mut guest, &mut reply));
    if matches!(opened, Ok(portal_proto::EXIT)) {
        return Some(guest);
    }
    eprintln!("[runner] forward to {target}: {}", String::from_utf8_lossy(&reply));
    None
}

/// What UDP clients sent and is on its way to the guest, by client.
type Flows = Arc<Mutex<HashMap<SocketAddr, SyncSender<Vec<u8>>>>>;
/// A UDP client not heard from, nor sent anything, for this long is gone.
const UDP_IDLE: u64 = 60;
/// Clients of one UDP port at a time; datagrams of more are dropped.
const UDP_CLIENTS: usize = 512;

/// Forward a UDP port. Each client gets a tunnel of its own, so the guest
/// sees them apart and answers find their way back.
fn forward_udp(
    socket: &Arc<MainOnly<Retained<VZVirtioSocketDevice>>>,
    host: &str,
    addr: &str,
    target: &str,
) -> Result<(), String> {
    // The same port may have been given up only just now (see `unforward`).
    let mut bound = UdpSocket::bind(addr);
    for _ in 0..50 {
        if !bound.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::AddrInUse) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        bound = UdpSocket::bind(addr);
    }
    let listener = Arc::new(bound.map_err(|e| format!("{host}: {e}"))?);
    // macOS sends datagrams of up to 9 KB unless asked for more.
    let size: libc::c_int = 1 << 18;
    unsafe {
        let (size, len) = ((&raw const size).cast(), size_of::<libc::c_int>() as libc::socklen_t);
        libc::setsockopt(listener.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, size, len);
    }
    let stop = Arc::new(AtomicBool::new(false));
    FORWARDS.lock().unwrap().get_or_insert_default().insert(host.to_string(), stop.clone());
    let (socket, target) = (socket.clone(), target.to_string());
    std::thread::spawn(move || {
        let flows = Flows::default();
        let mut buf = vec![0u8; 65536];
        loop {
            let got = listener.recv_from(&mut buf);
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let Ok((n, client)) = got else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            let mut open = flows.lock().unwrap();
            let datagram = match open.get(&client).map(|flow| flow.try_send(buf[..n].to_vec())) {
                // More than the guest takes: dropped, as on any network.
                Some(Ok(()) | Err(TrySendError::Full(_))) => continue,
                Some(Err(TrySendError::Disconnected(datagram))) => datagram,
                None if open.len() >= UDP_CLIENTS => continue,
                None => buf[..n].to_vec(),
            };
            let (tx, rx) = sync_channel(256);
            let _ = tx.try_send(datagram);
            open.insert(client, tx);
            let (socket, target, listener, flows) = (socket.clone(), target.clone(), listener.clone(), flows.clone());
            std::thread::spawn(move || {
                udp_flow(&socket, &target, &listener, client, &rx);
                // Still this flow's entry: another takes its place only once
                // `rx` is gone.
                flows.lock().unwrap().remove(&client);
                drop(rx);
            });
        }
        // Ends the flows, and with them the last use of the port.
        flows.lock().unwrap().clear();
    });
    Ok(())
}

/// Carry one UDP client's datagrams to the guest, and the answers back.
fn udp_flow(
    socket: &Arc<MainOnly<Retained<VZVirtioSocketDevice>>>,
    target: &str,
    listener: &Arc<UdpSocket>,
    client: SocketAddr,
    datagrams: &Receiver<Vec<u8>>,
) {
    if let Err(e) = wake() {
        eprintln!("[runner] wake: {e}");
    }
    let _open = Open::new();
    let Some(mut guest) = dial(socket, target) else { return };
    let Ok(mut answers) = guest.try_clone() else { return };
    let used = Arc::new(AtomicU64::new(unix_now()));
    let (listener, answered) = (listener.clone(), used.clone());
    let down = std::thread::spawn(move || {
        let mut datagram = Vec::new();
        while portal_proto::read_frame(&mut answers, &mut datagram).is_ok() {
            answered.store(unix_now(), Ordering::SeqCst);
            let _ = listener.send_to(&datagram, client);
        }
    });
    loop {
        match datagrams.recv_timeout(Duration::from_secs(10)) {
            Ok(datagram) => {
                used.store(unix_now(), Ordering::SeqCst);
                if portal_proto::write_frame(&mut guest, portal_proto::STDIN, &datagram).is_err() {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) if unix_now().saturating_sub(used.load(Ordering::SeqCst)) < UDP_IDLE => {}
            Err(_) => break,
        }
    }
    unsafe { libc::shutdown(guest.as_raw_fd(), libc::SHUT_RDWR) };
    let _ = down.join();
}

/// Listen on a host address (Unix socket path, tcp:127.0.0.1:PORT or
/// udp:127.0.0.1:PORT);
/// tunnel each connection to `target` in the guest.
fn forward(socket: &Arc<MainOnly<Retained<VZVirtioSocketDevice>>>, host: &str, target: &str) -> Result<(), String> {
    if let Some(addr) = host.strip_prefix("udp:") {
        return forward_udp(socket, host, addr, target);
    }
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
                if let Err(e) = wake() {
                    eprintln!("[runner] wake: {e}");
                }
                let _open = Open::new();
                if let Some(guest) = dial(&socket, &target) {
                    pipe(client, guest);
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
    match host.split_once(':') {
        Some(("tcp", addr)) => drop(TcpStream::connect(addr)),
        Some(("udp", addr)) => drop(UdpSocket::bind("127.0.0.1:0").and_then(|s| s.send_to(&[], addr))),
        _ => drop(UnixStream::connect(host)),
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
            if pause { vm.get().pauseWithCompletionHandler(&done) } else { vm.get().resumeWithCompletionHandler(&done) }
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
        // lease=ADDRESS:GATEWAY: what it uses at once, while DHCP renews it.
        if let Some(lease) = arg("lease") {
            cmdline.push_str(&format!("portal.lease={lease} "));
        }
        if arg("dhcp") == Some("off") {
            cmdline.push_str("portal.dhcp=off ");
        }
    }
    let filtered = arg("net") == Some("filtered");
    if filtered {
        cmdline.push_str("portal.proxy=1 ");
    }
    // l2=VM_FD,SWITCH_FD: the two ends of one private network device.
    let ends: Vec<(RawFd, RawFd)> = args
        .iter()
        .filter_map(|a| a.strip_prefix("l2=")?.split_once(','))
        .filter_map(|(vm, switch)| Some((vm.parse().ok()?, switch.parse().ok()?)))
        .collect();
    let l2: Vec<RawFd> = ends.iter().map(|(vm, _)| *vm).collect();
    let switch_ends: Vec<RawFd> = ends.iter().map(|(_, switch)| *switch).collect();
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
        let Some(letter) = u8::try_from(data.len()).ok().and_then(|n| first.checked_add(n)).filter(|l| *l <= b'z')
        else {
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
    // dev=clean and device=VM_PATH:PATH: the /dev a Docker container sees.
    if args.iter().any(|a| a == "dev=clean") {
        cmdline.push_str("portal.dev=clean ");
    }
    for device in args.iter().filter_map(|a| a.strip_prefix("device=")) {
        cmdline.push_str(&format!("portal.device={device} "));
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
    let rosetta = arg("rosetta").is_some();
    if rosetta {
        cmdline.push_str("portal.rosetta=1 ");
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
        rosetta,
    };
    let (proxy_tx, proxy_rx) = channel::<RawFd>();
    let (memory_tx, memory_rx) = channel::<RawFd>();
    let machine =
        vm::linux(&spec, tx, filtered.then_some(proxy_tx), elastic.then_some(memory_tx)).unwrap_or_else(|e| die(&e));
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
                        DispatchQueue::main()
                            .exec_async(move || unsafe { balloon.get().setTargetVirtualMachineMemorySize(bytes) });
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
    // The control socket is there before the daemon hears "ready".
    let control_path = need("control").to_string();
    let _ = std::fs::remove_file(&control_path);
    let control = UnixListener::bind(&control_path).unwrap_or_else(|e| die(&format!("{control_path}: {e}")));
    let (listening, bound) = channel();
    std::thread::spawn(move || serve(serve_socket, rx, path, t0, listening));

    let vm = Arc::new(MainOnly(machine.vm.clone()));
    let _ = MACHINE.set((vm.clone(), socket.clone()));
    let _ = MARK.set(
        socket_path.strip_suffix(".sock").map_or(format!("{socket_path}.asleep"), |stem| format!("{stem}.asleep")),
    );
    TRAFFIC.store(unix_now(), Ordering::SeqCst);
    let forward_socket = socket;
    let path = socket_path.clone();
    // Standard input is open for as long as the daemon that started this
    // runner is on its way to the control socket. A daemon that goes away
    // before it gets there must not leave a VM nobody knows of.
    static CONNECTED: AtomicBool = AtomicBool::new(false);
    std::thread::spawn(|| {
        let _ = std::io::stdin().lock().read_to_end(&mut Vec::new());
        std::thread::sleep(std::time::Duration::from_secs(2));
        if !CONNECTED.load(Ordering::SeqCst) {
            std::process::exit(0);
        }
    });
    std::thread::spawn(move || {
        let _ = bound.recv();
        for daemon in control.incoming().flatten() {
            CONNECTED.store(true, Ordering::SeqCst);
            let Ok(reader) = daemon.try_clone() else { continue };
            for line in std::io::BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                let mut files: &[RawFd] = &[];
                let mut answer = String::new();
                let result = match line.trim() {
                    "pause" => transition(&vm, true),
                    "resume" => transition(&vm, false),
                    "sleep" => sleep(),
                    "wake" => wake(),
                    // Seconds since a published port last carried traffic;
                    // 0 while a connection is open.
                    "idle" => {
                        let idle = if OPEN.load(Ordering::SeqCst) > 0 {
                            0
                        } else {
                            unix_now().saturating_sub(TRAFFIC.load(Ordering::SeqCst))
                        };
                        answer = format!(" {idle}");
                        Ok(())
                    }
                    "keep" => {
                        KEEP.store(true, Ordering::SeqCst);
                        Ok(())
                    }
                    "l2" => {
                        files = &switch_ends;
                        Ok(())
                    }
                    line if line.starts_with("forward ") => match line.split(' ').collect::<Vec<_>>()[..] {
                        [_, host_path, target] => forward(&forward_socket, host_path, target),
                        _ => Err("forward <host-address> <guest-address>".into()),
                    },
                    line if line.starts_with("unforward ") => unforward(&line["unforward ".len()..]),
                    other => Err(format!("unknown command: {other}")),
                };
                let reply = match result {
                    Ok(()) => format!("ok{answer}\n"),
                    Err(e) => format!("err {e}\n"),
                };
                if send_with_files(&daemon, reply.as_bytes(), files).is_err() {
                    break;
                }
            }
            // The daemon is gone, or done with this VM.
            if !KEEP.load(Ordering::SeqCst) {
                break;
            }
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&control_path);
        std::process::exit(0);
    });

    NSRunLoop::mainRunLoop().run();
    drop(machine);
    std::process::exit(0);
}
