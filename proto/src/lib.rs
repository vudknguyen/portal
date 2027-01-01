//! Wire protocol between a Portal client and the guest agent.
//!
//! A session is one stream (vsock inside the guest, a Unix socket on the
//! host; the runner pipes bytes between them without parsing). Every message
//! is a frame: `kind: u8`, `len: u32 LE`, `payload`.
//!
//! client -> guest: EXEC once (or ATTACH, see there), then STDIN (empty payload = EOF), SIGNAL and,
//! for a command on a terminal, RESIZE.
//! guest -> client: STDOUT / STDERR chunks, then EXIT or ERROR.
//!
//! A session may instead open with CONTROL, a text command for the agent
//! itself: `freeze`, `thaw` (root filesystem, around a disk snapshot) or
//! `settime <secs> <nanos>`. The reply is EXIT 0 or ERROR.
//!
//! Or with CONNECT, whose payload names a socket inside the guest
//! (`unix:/path` or `tcp:host:port`). After the EXIT 0 reply the stream is a
//! raw byte tunnel to that socket, with no further framing. With
//! `udp:host:port` every datagram, either way, is a frame (of any kind).
//!
//! Two more CONNECT targets pass a volume from the VM that holds its disk
//! to another: `volume:/path` makes the stream a 9P2000.L connection to a
//! file server for the volume mounted there (writable even where the mount
//! is read-only), and `mount:ro|rw:/path` has the guest mount
//! at that path whatever file server the stream leads to. The host joins
//! one stream of each kind. `mounted\n<path>` (CONTROL) then waits for the
//! mount and reports how it went.
//!
//! Any session may open with CELL first, naming one of the containers that
//! share the VM (a Compose stack's, see the guest's `cell` module). What
//! follows then happens in that container: commands run in its namespaces,
//! CONNECT reaches sockets in its network, CONTROL acts on it. A CONNECT
//! target of `@<cell>/<target>` does the same without the frame.

use std::io::{self, Read, Write};

/// Guest connects here once it is up; the connection doubles as a liveness link.
pub const READY_PORT: u32 = 1024;
/// Guest listens here; the host opens one connection per session.
pub const SESSION_PORT: u32 = 1025;

/// Host listens here for `net=filtered` sandboxes: each connection is one
/// HTTP proxy connection from inside the guest.
pub const PROXY_PORT: u32 = 1026;
/// Guest -> host: lines of "<megabytes>\n", how much memory the guest should
/// have right now. The host sets the VM's memory balloon to match.
pub const MEMORY_PORT: u32 = 1027;
/// Where the guest agent offers that proxy to programs, on 127.0.0.1.
pub const GUEST_PROXY_PORT: u16 = 3128;

pub const EXEC: u8 = 1;
pub const STDIN: u8 = 2;
pub const SIGNAL: u8 = 3;
pub const CONTROL: u8 = 4;
pub const CONNECT: u8 = 5;
/// New terminal size: rows then columns, each u16 LE.
pub const RESIZE: u8 = 6;
/// Opens a session on the command that was started with `keep`, in place
/// of EXEC: the output held back since its last session ended comes first.
pub const ATTACH: u8 = 7;
/// Names the container the rest of the session is for (see above).
pub const CELL: u8 = 8;
pub const STDOUT: u8 = 16;
pub const STDERR: u8 = 17;
pub const EXIT: u8 = 18;
pub const ERROR: u8 = 19;

pub const MAX_FRAME: usize = 1 << 20;
/// Largest data chunk a sender puts in one STDIN/STDOUT/STDERR frame.
pub const CHUNK: usize = 64 * 1024;

/// Write one frame with a single write call.
pub fn write_frame(w: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.push(kind);
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(payload);
    w.write_all(&buf)
}

/// Read one frame into `payload` (reused across calls); returns its kind.
pub fn read_frame(r: &mut impl Read, payload: &mut Vec<u8>) -> io::Result<u8> {
    let mut head = [0u8; 5];
    r.read_exact(&mut head)?;
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    payload.resize(len, 0);
    r.read_exact(payload)?;
    Ok(head[0])
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    /// Added on top of the guest's default environment.
    pub env: Vec<(String, String)>,
    pub cwd: Option<String>,
    /// Who to run as, the way Docker writes it: `name`, `uid`, `name:group`
    /// or `uid:gid`, looked up in the guest's own /etc/passwd and /etc/group.
    pub user: Option<String>,
    /// Run on a terminal of this size (rows, columns) instead of pipes. All
    /// output then arrives as STDOUT.
    pub tty: Option<(u16, u16)>,
    /// The capabilities the command may hold, one bit per capability number.
    /// Without it the command keeps them all.
    pub caps: Option<u64>,
    /// Set Linux no_new_privs before running this command.
    pub no_new_privileges: bool,
    /// The command outlives its session: it runs on when the connection is
    /// lost, and its output and exit code wait for a session that opens
    /// with ATTACH. One command per guest can be kept.
    pub keep: bool,
}

pub fn resize_payload(rows: u16, cols: u16) -> [u8; 4] {
    let (r, c) = (rows.to_le_bytes(), cols.to_le_bytes());
    [r[0], r[1], c[0], c[1]]
}

fn put(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
}

struct Cursor<'a>(&'a [u8]);
impl Cursor<'_> {
    fn u32(&mut self) -> Option<u32> {
        let (head, rest) = self.0.split_first_chunk::<4>()?;
        self.0 = rest;
        Some(u32::from_le_bytes(*head))
    }
    fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        if len > self.0.len() {
            return None;
        }
        let (head, rest) = self.0.split_at(len);
        self.0 = rest;
        String::from_utf8(head.to_vec()).ok()
    }
}

impl ExecRequest {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&(self.argv.len() as u32).to_le_bytes());
        self.argv.iter().for_each(|a| put(&mut b, a));
        b.extend_from_slice(&(self.env.len() as u32).to_le_bytes());
        for (k, v) in &self.env {
            put(&mut b, k);
            put(&mut b, v);
        }
        put(&mut b, self.cwd.as_deref().unwrap_or(""));
        put(&mut b, self.user.as_deref().unwrap_or(""));
        let (on, rows, cols) = self.tty.map_or((0, 0, 0), |(r, c)| (1u32, r, c));
        for n in [on, rows.into(), cols.into()] {
            b.extend_from_slice(&n.to_le_bytes());
        }
        // Later additions: a word of flags, then what the flags announce.
        let flags = u32::from(self.caps.is_some()) | u32::from(self.keep) << 1 | u32::from(self.no_new_privileges) << 2;
        b.extend_from_slice(&flags.to_le_bytes());
        if let Some(caps) = self.caps {
            b.extend_from_slice(&caps.to_le_bytes());
        }
        b
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut c = Cursor(bytes);
        let argv = (0..c.u32()?).map(|_| c.string()).collect::<Option<Vec<_>>>()?;
        let env = (0..c.u32()?).map(|_| Some((c.string()?, c.string()?))).collect::<Option<Vec<_>>>()?;
        let cwd = Some(c.string()?).filter(|s| !s.is_empty());
        let user = Some(c.string()?).filter(|s| !s.is_empty());
        let (on, rows, cols) = (c.u32()?, c.u32()? as u16, c.u32()? as u16);
        let tty = (on != 0).then_some((rows, cols));
        let flags = c.u32().unwrap_or(0);
        let caps = match flags & 1 {
            0 => None,
            _ => Some(u64::from_le_bytes(*c.0.first_chunk::<8>()?)),
        };
        (!argv.is_empty()).then_some(Self {
            argv,
            env,
            cwd,
            user,
            tty,
            caps,
            keep: flags & 2 != 0,
            no_new_privileges: flags & 4 != 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_request_round_trips() {
        let req = ExecRequest {
            argv: vec!["sh".into(), "-c".into(), "echo hi".into()],
            env: vec![("A".into(), "1".into())],
            cwd: Some("/tmp".into()),
            user: Some("1000:1000".into()),
            tty: Some((24, 80)),
            caps: Some(0xa80425fb),
            no_new_privileges: true,
            keep: true,
        };
        assert_eq!(ExecRequest::decode(&req.encode()), Some(req.clone()));
        let all = ExecRequest { caps: None, no_new_privileges: false, ..req };
        assert_eq!(ExecRequest::decode(&all.encode()), Some(all));
        assert_eq!(ExecRequest::decode(&[1, 0, 0]), None);
        assert_eq!(ExecRequest::decode(&ExecRequest::default().encode()), None);
    }

    #[test]
    fn frames_round_trip() {
        let mut wire = Vec::new();
        write_frame(&mut wire, STDOUT, b"hello").unwrap();
        write_frame(&mut wire, STDIN, b"").unwrap();
        let (mut r, mut p) = (&wire[..], Vec::new());
        assert_eq!(read_frame(&mut r, &mut p).unwrap(), STDOUT);
        assert_eq!(p, b"hello");
        assert_eq!(read_frame(&mut r, &mut p).unwrap(), STDIN);
        assert!(p.is_empty());
    }
}
