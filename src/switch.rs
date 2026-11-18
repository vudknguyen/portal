//! A small Ethernet switch for private network segments.
//!
//! Apple's NAT network keeps VMs from talking to each other. Containers that
//! share a Docker network need to, so each gets a second network device
//! whose frames travel over a datagram socket to this switch, which passes
//! them on to the other VMs on the same segment and to nobody else. A
//! segment is one Docker network: VMs on different segments cannot reach
//! each other at all.
//!
//! Frames are flooded to every other port on the segment. Segments are a
//! handful of VMs, so learning which address lives where is not worth it yet.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};

struct Port {
    segment: String,
    sandbox: String,
    socket: Arc<OwnedFd>,
}

static PORTS: Mutex<Vec<Port>> = Mutex::new(Vec::new());

/// A connected pair of datagram sockets: (the VM's end, the switch's end).
pub fn pair() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0; 2];
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) } != 0 {
        return Err(format!("socketpair: {}", std::io::Error::last_os_error()));
    }
    for fd in fds {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            // The default datagram limit is smaller than an Ethernet frame.
            for (option, size) in [(libc::SO_SNDBUF, 1i32 << 20), (libc::SO_RCVBUF, 4i32 << 20)] {
                libc::setsockopt(fd, libc::SOL_SOCKET, option, &size as *const _ as *const _, 4);
            }
        }
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Connect a sandbox's network device to a segment.
pub fn plug(segment: &str, sandbox: &str, socket: OwnedFd) {
    let socket = Arc::new(socket);
    PORTS.lock().unwrap().push(Port { segment: segment.to_string(), sandbox: sandbox.to_string(), socket: socket.clone() });
    let (segment, sandbox) = (segment.to_string(), sandbox.to_string());
    std::thread::spawn(move || {
        let mut frame = vec![0u8; 65536];
        loop {
            let n = unsafe { libc::recv(socket.as_raw_fd(), frame.as_mut_ptr() as *mut _, frame.len(), 0) };
            if n <= 0 {
                break;
            }
            let others: Vec<Arc<OwnedFd>> = PORTS
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.segment == segment && p.sandbox != sandbox)
                .map(|p| p.socket.clone())
                .collect();
            for other in others {
                // A port that cannot keep up loses the frame, as on a real switch.
                unsafe { libc::send(other.as_raw_fd(), frame.as_ptr() as *const _, n as usize, libc::MSG_DONTWAIT) };
            }
        }
    });
}

/// Disconnect a sandbox from its segment.
pub fn unplug(sandbox: &str) {
    let mut ports = PORTS.lock().unwrap();
    for port in ports.iter().filter(|p| p.sandbox == sandbox) {
        unsafe { libc::shutdown(port.socket.as_raw_fd(), libc::SHUT_RDWR) };
    }
    ports.retain(|p| p.sandbox != sandbox);
}
