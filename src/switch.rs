//! A small Ethernet switch for private network segments.
//!
//! Apple's NAT network keeps VMs from talking to each other. Containers that
//! share a Docker network need to, so each gets a second network device
//! whose frames travel over a datagram socket to this switch, which passes
//! them on to the other VMs on the same segment and to nobody else. A
//! segment is one Docker network: VMs on different segments cannot reach
//! each other at all.
//!
//! A VM that a Compose stack's containers share is on all of the stack's
//! networks, and a VM can only have a few network devices. Its one device
//! is a trunk: each frame carries an 802.1Q tag that says which segment it
//! is on, VLAN n for the n-th segment the trunk was plugged in with. Frames
//! go to other VMs without the tag, or with the tag their trunk knows the
//! segment by.
//!
//! A trunk can join a segment while its VM runs: it becomes the next VLAN.
//! One it leaves keeps its number, unused, so the others keep theirs.
//!
//! Frames are flooded to every other port on the segment. Segments are a
//! handful of VMs, so learning which address lives where is not worth it yet.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};

struct Port {
    /// The segments it is on: one for a plain port, several for a trunk,
    /// VLAN n for the n-th. An empty name is a segment it left.
    segments: Arc<Mutex<Vec<String>>>,
    trunk: bool,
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

/// The name a trunk is plugged in under: `trunk=<segment>+<segment>...`.
pub fn trunk(segments: &[String]) -> String {
    format!("trunk={}", segments.join("+"))
}

const VLAN: [u8; 2] = [0x81, 0x00];

/// Connect a sandbox's network device to a segment, or as a trunk (see
/// `trunk`) to several.
pub fn plug(segment: &str, sandbox: &str, socket: OwnedFd) {
    let (segments, trunk): (Vec<String>, bool) = match segment.strip_prefix("trunk=") {
        Some(list) => (list.split('+').map(String::from).collect(), true),
        None => (vec![segment.to_string()], false),
    };
    let socket = Arc::new(socket);
    let segments = Arc::new(Mutex::new(segments));
    PORTS.lock().unwrap().push(Port {
        segments: segments.clone(),
        trunk,
        sandbox: sandbox.to_string(),
        socket: socket.clone(),
    });
    let sandbox = sandbox.to_string();
    std::thread::spawn(move || {
        let mut frame = vec![0u8; 65536];
        let mut tagged = Vec::with_capacity(65536);
        loop {
            let n = unsafe { libc::recv(socket.as_raw_fd(), frame.as_mut_ptr() as *mut _, frame.len(), 0) };
            if n <= 0 {
                break;
            }
            let n = n as usize;
            // Which segment, and the frame as it is on that segment.
            let (segment, plain): (String, Vec<u8>) = if trunk {
                if n < 18 || frame[12..14] != VLAN {
                    continue;
                }
                let vlan = u16::from_be_bytes([frame[14], frame[15]]) & 0x0fff;
                let Some(segment) = segments.lock().unwrap().get(usize::from(vlan).wrapping_sub(1)).cloned() else {
                    continue;
                };
                (segment, [&frame[..12], &frame[16..n]].concat())
            } else {
                (segments.lock().unwrap()[0].clone(), frame[..n].to_vec())
            };
            if segment.is_empty() {
                continue;
            }
            let others: Vec<(Arc<OwnedFd>, Option<u16>)> = PORTS
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.sandbox != sandbox)
                .filter_map(|p| {
                    let at = p.segments.lock().unwrap().iter().position(|s| *s == segment)?;
                    Some((p.socket.clone(), p.trunk.then_some(at as u16 + 1)))
                })
                .collect();
            for (other, vlan) in others {
                let out: &[u8] = match vlan {
                    Some(vlan) => {
                        tagged.clear();
                        tagged.extend_from_slice(&plain[..12]);
                        tagged.extend_from_slice(&VLAN);
                        tagged.extend_from_slice(&vlan.to_be_bytes());
                        tagged.extend_from_slice(&plain[12..]);
                        &tagged
                    }
                    None => &plain,
                };
                // A port that cannot keep up loses the frame, as on a real switch.
                unsafe { libc::send(other.as_raw_fd(), out.as_ptr() as *const _, out.len(), libc::MSG_DONTWAIT) };
            }
        }
    });
}

/// A running sandbox's trunk joins `segment`: the VLAN it is on there,
/// a new one unless it is on it already. None: the sandbox has no trunk.
pub fn join(sandbox: &str, segment: &str) -> Option<u16> {
    let ports = PORTS.lock().unwrap();
    let port = ports.iter().find(|p| p.sandbox == sandbox && p.trunk)?;
    let mut segments = port.segments.lock().unwrap();
    let at = match segments.iter().position(|s| s == segment) {
        Some(at) => at,
        None => {
            segments.push(segment.to_string());
            segments.len() - 1
        }
    };
    u16::try_from(at + 1).ok().filter(|vlan| *vlan < 4095)
}

/// The VLAN a sandbox's trunk is on `segment` with, if it is.
pub fn vlan(sandbox: &str, segment: &str) -> Option<u16> {
    let ports = PORTS.lock().unwrap();
    let port = ports.iter().find(|p| p.sandbox == sandbox && p.trunk)?;
    let at = port.segments.lock().unwrap().iter().position(|s| s == segment)?;
    u16::try_from(at + 1).ok()
}

/// A running sandbox's trunk leaves `segment`; its VLAN stays unused.
pub fn leave(sandbox: &str, segment: &str) {
    let ports = PORTS.lock().unwrap();
    for port in ports.iter().filter(|p| p.sandbox == sandbox && p.trunk) {
        for s in port.segments.lock().unwrap().iter_mut().filter(|s| *s == segment) {
            s.clear();
        }
    }
}

/// Disconnect a sandbox from its segment.
pub fn unplug(sandbox: &str) {
    let mut ports = PORTS.lock().unwrap();
    for port in ports.iter().filter(|p| p.sandbox == sandbox) {
        unsafe { libc::shutdown(port.socket.as_raw_fd(), libc::SHUT_RDWR) };
    }
    ports.retain(|p| p.sandbox != sandbox);
}
