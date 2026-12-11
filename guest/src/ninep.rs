//! A 9P2000.L file server for one folder.
//!
//! A volume is a disk, and a disk belongs to one VM. When a second
//! container mounts a volume that is already in use, the VM holding the
//! disk serves the folder from here, and the other VM's kernel mounts it
//! with its 9P client. The host carries the bytes between the two and
//! never reads them.
//!
//! One connection is one mount. Requests are answered in order, on the
//! thread that owns the connection. The server runs as root and leaves
//! permission checks to the client's kernel, which makes them from the
//! owners and modes it is given; a new file gets the owner of whoever
//! created it there.
//!
//! Every file is held by a handle opened without following links, and
//! names are single path components, so a client cannot reach outside the
//! folder: links are sent back for the client to resolve itself.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// The largest message either side sends: the limit of the client's
/// transport.
const MAX_MESSAGE: u32 = 1 << 20;
/// Bytes of a read reply before its data: size, type, tag, count.
const READ_HEAD: u32 = 11;

type Errno = i32;

fn errno() -> Errno {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

fn check(rc: libc::c_int) -> Result<libc::c_int, Errno> {
    if rc < 0 {
        Err(errno())
    } else {
        Ok(rc)
    }
}

fn owned(fd: libc::c_int) -> Result<OwnedFd, Errno> {
    check(fd).map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
}

struct Fid {
    /// The file itself, opened as a location only.
    path: OwnedFd,
    /// Present once the client has opened it for reading or writing.
    file: Option<File>,
    /// Who the client acts as; new files are theirs.
    uid: u32,
}

/// Reads the fields of a request.
struct Request<'a>(&'a [u8]);

impl<'a> Request<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], Errno> {
        if self.0.len() < n {
            return Err(libc::EINVAL);
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8, Errno> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, Errno> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, Errno> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, Errno> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }
    fn string(&mut self) -> Result<CString, Errno> {
        let len = self.u16()? as usize;
        CString::new(self.bytes(len)?).map_err(|_| libc::EINVAL)
    }
    /// A string that names one entry of a folder.
    fn name(&mut self) -> Result<CString, Errno> {
        let name = self.string()?;
        match name.to_bytes() {
            b"" | b"." | b".." => Err(libc::EINVAL),
            bytes if bytes.contains(&b'/') => Err(libc::EINVAL),
            _ => Ok(name),
        }
    }
}

fn put_string(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(&(s.len() as u16).to_le_bytes());
    out.extend_from_slice(s);
}

fn stat_of(fd: RawFd) -> Result<libc::stat, Errno> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    check(unsafe { libc::fstatat(fd, c"".as_ptr(), &mut st, libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW) })?;
    Ok(st)
}

fn stat_at(dir: RawFd, name: &CStr) -> Result<libc::stat, Errno> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    check(unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) })?;
    Ok(st)
}

/// A file's identity as the protocol carries it: kind, version, number.
fn put_qid(out: &mut Vec<u8>, mode: libc::mode_t, version: u32, inode: u64) {
    out.push(match mode & libc::S_IFMT {
        libc::S_IFDIR => 0x80,
        libc::S_IFLNK => 0x02,
        _ => 0,
    });
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&inode.to_le_bytes());
}

/// The version is always zero, which tells the client's kernel not to keep
/// its own copy of the contents: several machines use these files at once,
/// and each must see what the others wrote.
fn put_stat_qid(out: &mut Vec<u8>, st: &libc::stat) {
    put_qid(out, st.st_mode, 0, st.st_ino);
}

fn open_path(dir: RawFd, name: &CStr) -> Result<OwnedFd, Errno> {
    owned(unsafe { libc::openat(dir, name.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) })
}

/// The path that reaches an open handle's file again.
fn through_proc(fd: RawFd) -> CString {
    CString::new(format!("/proc/self/fd/{fd}")).unwrap()
}

/// The open flags of a request, which are numbered as on x86, as this
/// machine numbers them.
fn open_flags(wire: u32) -> libc::c_int {
    let mut flags = match wire & 3 {
        1 => libc::O_WRONLY,
        2 => libc::O_RDWR,
        _ => libc::O_RDONLY,
    };
    for (bit, flag) in [
        (0o200, libc::O_EXCL),
        (0o1000, libc::O_TRUNC),
        (0o2000, libc::O_APPEND),
        (0o10000, libc::O_DSYNC),
        (0o200000, libc::O_DIRECTORY),
        (0o4000000, libc::O_SYNC),
    ] {
        if wire & bit != 0 {
            flags |= flag;
        }
    }
    flags | libc::O_CLOEXEC
}

pub struct Server {
    root: OwnedFd,
    /// Device and inode of the root, to stop `..` there.
    root_id: (u64, u64),
    fids: HashMap<u32, Fid>,
    msize: u32,
}

impl Server {
    /// A server for the folder `root` is open on.
    pub fn new(root: OwnedFd) -> Result<Server, String> {
        let st = stat_of(root.as_raw_fd()).map_err(|e| std::io::Error::from_raw_os_error(e).to_string())?;
        Ok(Server { root, root_id: (st.st_dev, st.st_ino), fids: HashMap::new(), msize: MAX_MESSAGE })
    }

    /// Answer requests until the connection closes.
    pub fn run(&mut self, conn: File) {
        let (mut reader, mut writer) = (&conn, &conn);
        let mut message = Vec::new();
        let mut reply = Vec::new();
        loop {
            let mut size = [0u8; 4];
            if reader.read_exact(&mut size).is_err() {
                return;
            }
            let size = u32::from_le_bytes(size);
            if !(7..=self.msize).contains(&size) {
                return;
            }
            message.resize(size as usize - 4, 0);
            if reader.read_exact(&mut message).is_err() {
                return;
            }
            let (kind, tag) = (message[0], [message[1], message[2]]);
            reply.clear();
            reply.extend_from_slice(&[0, 0, 0, 0, kind.wrapping_add(1), tag[0], tag[1]]);
            if let Err(code) = self.handle(kind, Request(&message[3..]), &mut reply) {
                // Rlerror.
                reply.truncate(4);
                reply.extend_from_slice(&[7, tag[0], tag[1]]);
                reply.extend_from_slice(&(code as u32).to_le_bytes());
            }
            let size = (reply.len() as u32).to_le_bytes();
            reply[..4].copy_from_slice(&size);
            if writer.write_all(&reply).is_err() {
                return;
            }
        }
    }

    fn fid(&self, fid: u32) -> Result<&Fid, Errno> {
        self.fids.get(&fid).ok_or(libc::EBADF)
    }

    fn open_file(&self, fid: u32) -> Result<&File, Errno> {
        self.fid(fid)?.file.as_ref().ok_or(libc::EBADF)
    }

    /// Make a new entry the property of whoever created it.
    fn give(&self, dir: &Fid, name: &CStr, gid: u32) -> Result<libc::stat, Errno> {
        check(unsafe { libc::fchownat(dir.path.as_raw_fd(), name.as_ptr(), dir.uid, gid, libc::AT_SYMLINK_NOFOLLOW) })?;
        stat_at(dir.path.as_raw_fd(), name)
    }

    fn handle(&mut self, kind: u8, mut m: Request, out: &mut Vec<u8>) -> Result<(), Errno> {
        match kind {
            // Tversion
            100 => {
                let msize = m.u32()?;
                let version = m.string()?;
                if msize < 4096 {
                    return Err(libc::EINVAL);
                }
                self.fids.clear();
                self.msize = msize.min(MAX_MESSAGE);
                out.extend_from_slice(&self.msize.to_le_bytes());
                let known = version.to_bytes().starts_with(b"9P2000.L");
                put_string(out, if known { b"9P2000.L" } else { b"unknown" });
            }
            // Tattach
            104 => {
                let (fid, _afid) = (m.u32()?, m.u32()?);
                let (_uname, _aname) = (m.string()?, m.string()?);
                let uid = m.u32()?;
                let path = open_path(self.root.as_raw_fd(), c".")?;
                put_stat_qid(out, &stat_of(path.as_raw_fd())?);
                self.fids.insert(fid, Fid { path, file: None, uid: if uid == u32::MAX { 0 } else { uid } });
            }
            // Tflush: every request has been answered by the time this is read.
            108 => {}
            // Twalk
            110 => {
                let (fid, newfid, count) = (m.u32()?, m.u32()?, m.u16()?);
                if fid != newfid && self.fids.contains_key(&newfid) {
                    return Err(libc::EBADF);
                }
                let start = self.fid(fid)?;
                let uid = start.uid;
                let mut at = open_path(start.path.as_raw_fd(), c".").or_else(|_| {
                    // Not a folder: the walk can only be a copy of the handle.
                    owned(unsafe { libc::fcntl(start.path.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) })
                })?;
                let mut qids = Vec::new();
                for n in 0..count {
                    let name = m.string()?;
                    let step = match name.to_bytes() {
                        bytes if bytes.is_empty() || bytes.contains(&b'/') => Err(libc::EINVAL),
                        b".." => stat_of(at.as_raw_fd()).and_then(|st| match (st.st_dev, st.st_ino) == self.root_id {
                            true => open_path(at.as_raw_fd(), c"."),
                            false => open_path(at.as_raw_fd(), c".."),
                        }),
                        _ => open_path(at.as_raw_fd(), &name),
                    };
                    match step.and_then(|next| Ok((stat_of(next.as_raw_fd())?, next))) {
                        Ok((st, next)) => {
                            put_stat_qid(&mut qids, &st);
                            at = next;
                        }
                        // Only a failure at the first name is an error;
                        // after that the reply says how far the walk got.
                        Err(e) if n == 0 => return Err(e),
                        Err(_) => break,
                    }
                }
                let walked = (qids.len() / 13) as u16;
                out.extend_from_slice(&walked.to_le_bytes());
                out.extend_from_slice(&qids);
                if walked == count {
                    self.fids.insert(newfid, Fid { path: at, file: None, uid });
                }
            }
            // Tclunk
            120 => {
                self.fids.remove(&m.u32()?).ok_or(libc::EBADF)?;
            }
            // Tremove: the client falls back to this only if unlinking by
            // name is refused, which it is not. The handle goes either way.
            122 => {
                self.fids.remove(&m.u32()?);
                return Err(libc::EOPNOTSUPP);
            }
            // Tstatfs
            8 => {
                let fid = self.fid(m.u32()?)?;
                let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
                check(unsafe { libc::fstatfs(fid.path.as_raw_fd(), &mut fs) })?;
                out.extend_from_slice(&(fs.f_type as u32).to_le_bytes());
                out.extend_from_slice(&(fs.f_bsize as u32).to_le_bytes());
                for field in [fs.f_blocks, fs.f_bfree, fs.f_bavail, fs.f_files, fs.f_ffree] {
                    out.extend_from_slice(&(field as u64).to_le_bytes());
                }
                out.extend_from_slice(&[0u8; 8]);
                out.extend_from_slice(&(fs.f_namelen as u32).to_le_bytes());
            }
            // Tgetattr
            24 => {
                let fid = self.fid(m.u32()?)?;
                let st = stat_of(fid.path.as_raw_fd())?;
                // Every field up to the block count is valid.
                out.extend_from_slice(&0x7ffu64.to_le_bytes());
                put_stat_qid(out, &st);
                for field in [st.st_mode, st.st_uid, st.st_gid] {
                    out.extend_from_slice(&field.to_le_bytes());
                }
                let times =
                    [st.st_atime, st.st_atime_nsec, st.st_mtime, st.st_mtime_nsec, st.st_ctime, st.st_ctime_nsec];
                for field in
                    [st.st_nlink as u64, st.st_rdev, st.st_size as u64, st.st_blksize as u64, st.st_blocks as u64]
                {
                    out.extend_from_slice(&field.to_le_bytes());
                }
                for field in times {
                    out.extend_from_slice(&(field as u64).to_le_bytes());
                }
                // Creation time, generation and data version are not given.
                out.extend_from_slice(&[0u8; 32]);
            }
            // Tsetattr
            26 => {
                let fid = self.fid(m.u32()?)?;
                let (valid, mode, uid, gid, size) = (m.u32()?, m.u32()?, m.u32()?, m.u32()?, m.u64()?);
                let (atime, atime_ns, mtime, mtime_ns) = (m.u64()?, m.u64()?, m.u64()?, m.u64()?);
                let (fd, by_path) = (fid.path.as_raw_fd(), through_proc(fid.path.as_raw_fd()));
                if valid & 0x1 != 0 {
                    check(unsafe { libc::fchmodat(libc::AT_FDCWD, by_path.as_ptr(), mode & 0o7777, 0) })?;
                }
                if valid & 0x6 != 0 {
                    let uid = if valid & 0x2 != 0 { uid } else { u32::MAX };
                    let gid = if valid & 0x4 != 0 { gid } else { u32::MAX };
                    check(unsafe {
                        libc::fchownat(fd, c"".as_ptr(), uid, gid, libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW)
                    })?;
                }
                if valid & 0x8 != 0 {
                    match &fid.file {
                        Some(file) => check(unsafe { libc::ftruncate(file.as_raw_fd(), size as libc::off_t) })?,
                        None => check(unsafe { libc::truncate(by_path.as_ptr(), size as libc::off_t) })?,
                    };
                }
                if valid & 0x30 != 0 {
                    // Per time: asked for at all (0x10, 0x20), and given a value (0x80, 0x100).
                    let time = |wanted: u32, given: u32, secs: u64, nanos: u64| libc::timespec {
                        tv_sec: secs as _,
                        tv_nsec: match (valid & wanted != 0, valid & given != 0) {
                            (false, _) => libc::UTIME_OMIT,
                            (true, false) => libc::UTIME_NOW,
                            (true, true) => nanos as _,
                        },
                    };
                    let times = [time(0x10, 0x80, atime, atime_ns), time(0x20, 0x100, mtime, mtime_ns)];
                    check(unsafe { libc::utimensat(libc::AT_FDCWD, by_path.as_ptr(), times.as_ptr(), 0) })?;
                }
            }
            // Tlopen
            12 => {
                let (number, flags) = (m.u32()?, m.u32()?);
                let fid = self.fids.get_mut(&number).ok_or(libc::EBADF)?;
                let st = stat_of(fid.path.as_raw_fd())?;
                // Devices, pipes and sockets are the client's own business;
                // opening one here could block for ever.
                if !matches!(st.st_mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFDIR) {
                    return Err(libc::EINVAL);
                }
                let by_path = through_proc(fid.path.as_raw_fd());
                let file = owned(unsafe { libc::open(by_path.as_ptr(), open_flags(flags) & !libc::O_EXCL) })?;
                fid.file = Some(File::from(file));
                put_stat_qid(out, &st);
                // No limit of its own on one read or write.
                out.extend_from_slice(&0u32.to_le_bytes());
            }
            // Tlcreate
            14 => {
                let number = m.u32()?;
                let (name, flags, mode, gid) = (m.name()?, m.u32()?, m.u32()?, m.u32()?);
                let dir = self.fid(number)?;
                let wanted = open_flags(flags);
                // Create it, and only then is it the creator's. Something
                // of that name may have appeared since the client looked:
                // it is opened as it is if the client allows that and it
                // is an ordinary file, never a device or a pipe, which
                // would be opened in this VM.
                let create = wanted | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
                let (file, path) =
                    match owned(unsafe { libc::openat(dir.path.as_raw_fd(), name.as_ptr(), create, mode & 0o7777) }) {
                        Ok(file) => {
                            check(unsafe { libc::fchown(file.as_raw_fd(), dir.uid, gid) })?;
                            let path = open_path(dir.path.as_raw_fd(), &name)?;
                            (file, path)
                        }
                        Err(libc::EEXIST) if wanted & libc::O_EXCL == 0 => {
                            let path = open_path(dir.path.as_raw_fd(), &name)?;
                            if stat_of(path.as_raw_fd())?.st_mode & libc::S_IFMT != libc::S_IFREG {
                                return Err(libc::EEXIST);
                            }
                            let by_path = through_proc(path.as_raw_fd());
                            (owned(unsafe { libc::open(by_path.as_ptr(), wanted) })?, path)
                        }
                        Err(e) => return Err(e),
                    };
                put_stat_qid(out, &stat_of(path.as_raw_fd())?);
                out.extend_from_slice(&0u32.to_le_bytes());
                // The handle now stands for the new file.
                let uid = dir.uid;
                self.fids.insert(number, Fid { path, file: Some(File::from(file)), uid });
            }
            // Tsymlink
            16 => {
                let dir = self.fid(m.u32()?)?;
                let (name, target, gid) = (m.name()?, m.string()?, m.u32()?);
                check(unsafe { libc::symlinkat(target.as_ptr(), dir.path.as_raw_fd(), name.as_ptr()) })?;
                put_stat_qid(out, &self.give(dir, &name, gid)?);
            }
            // Tmknod
            18 => {
                let dir = self.fid(m.u32()?)?;
                let (name, mode, major, minor, gid) = (m.name()?, m.u32()?, m.u32()?, m.u32()?, m.u32()?);
                check(unsafe {
                    libc::mknodat(
                        dir.path.as_raw_fd(),
                        name.as_ptr(),
                        mode & (libc::S_IFMT | 0o7777),
                        libc::makedev(major, minor),
                    )
                })?;
                put_stat_qid(out, &self.give(dir, &name, gid)?);
            }
            // Tmkdir
            72 => {
                let dir = self.fid(m.u32()?)?;
                let (name, mode, gid) = (m.name()?, m.u32()?, m.u32()?);
                check(unsafe { libc::mkdirat(dir.path.as_raw_fd(), name.as_ptr(), mode & 0o7777) })?;
                put_stat_qid(out, &self.give(dir, &name, gid)?);
            }
            // Treadlink
            22 => {
                let fid = self.fid(m.u32()?)?;
                let mut target = vec![0u8; libc::PATH_MAX as usize];
                let n = unsafe {
                    libc::readlinkat(fid.path.as_raw_fd(), c"".as_ptr(), target.as_mut_ptr().cast(), target.len())
                };
                if n < 0 {
                    return Err(errno());
                }
                put_string(out, &target[..n as usize]);
            }
            // Treaddir
            40 => {
                let (number, offset, count) = (m.u32()?, m.u64()?, m.u32()?);
                let dir = self.open_file(number)?.as_raw_fd();
                let room = count.min(self.msize - READ_HEAD) as usize;
                if unsafe { libc::lseek(dir, offset as libc::off_t, libc::SEEK_SET) } < 0 {
                    return Err(errno());
                }
                out.extend_from_slice(&[0u8; 4]);
                let start = out.len();
                // u64-aligned, as the kernel's entries are.
                let mut entries = vec![0u64; 1024];
                'fill: loop {
                    let got =
                        unsafe { libc::syscall(libc::SYS_getdents64, dir, entries.as_mut_ptr(), entries.len() * 8) };
                    if got < 0 {
                        return Err(errno());
                    }
                    if got == 0 {
                        break;
                    }
                    let bytes = unsafe { std::slice::from_raw_parts(entries.as_ptr().cast::<u8>(), got as usize) };
                    let mut at = 0;
                    while at < bytes.len() {
                        // inode u64, next offset u64, entry length u16, kind u8, name.
                        let inode = u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
                        let next = &bytes[at + 8..at + 16];
                        let length = u16::from_le_bytes(bytes[at + 16..at + 18].try_into().unwrap()) as usize;
                        let kind = bytes[at + 18];
                        let name =
                            CStr::from_bytes_until_nul(&bytes[at + 19..at + length]).map_err(|_| libc::EIO)?.to_bytes();
                        if out.len() - start + 13 + 8 + 1 + 2 + name.len() > room {
                            break 'fill;
                        }
                        put_qid(out, libc::mode_t::from(kind) << 12, 0, inode);
                        out.extend_from_slice(next);
                        out.push(kind);
                        put_string(out, name);
                        at += length;
                    }
                }
                let sent = ((out.len() - start) as u32).to_le_bytes();
                out[start - 4..start].copy_from_slice(&sent);
            }
            // Tfsync
            50 => {
                let (number, data_only) = (m.u32()?, m.u32()?);
                let fd = self.open_file(number)?.as_raw_fd();
                check(unsafe {
                    if data_only != 0 {
                        libc::fdatasync(fd)
                    } else {
                        libc::fsync(fd)
                    }
                })?;
            }
            // Tlock and Tgetlock. The locks are held by the opened file,
            // so two clients, or two opens by one, exclude each other.
            52 | 54 => {
                let number = m.u32()?;
                let kind_of_lock = m.u8()?;
                let flags = if kind == 52 { m.u32()? } else { 0 };
                let (start, length, process) = (m.u64()?, m.u64()?, m.u32()?);
                let client = m.string()?;
                let fd = self.open_file(number)?.as_raw_fd();
                let mut lock: libc::flock = unsafe { std::mem::zeroed() };
                lock.l_type = match kind_of_lock {
                    0 => libc::F_RDLCK,
                    1 => libc::F_WRLCK,
                    _ => libc::F_UNLCK,
                } as _;
                lock.l_whence = libc::SEEK_SET as _;
                lock.l_start = start as _;
                lock.l_len = length as _;
                if kind == 52 {
                    // Never wait here: a client that may block is told to ask again.
                    let _ = flags;
                    let status = match check(unsafe { libc::fcntl(fd, libc::F_OFD_SETLK, &lock) }) {
                        Ok(_) => 0u8,
                        Err(libc::EAGAIN | libc::EACCES) => 1,
                        Err(_) => 2,
                    };
                    out.push(status);
                } else {
                    check(unsafe { libc::fcntl(fd, libc::F_OFD_GETLK, &mut lock) })?;
                    let held = lock.l_type as libc::c_int != libc::F_UNLCK;
                    out.push(match lock.l_type as libc::c_int {
                        libc::F_RDLCK => 0,
                        libc::F_WRLCK => 1,
                        _ => 2,
                    });
                    out.extend_from_slice(&(if held { lock.l_start as u64 } else { start }).to_le_bytes());
                    out.extend_from_slice(&(if held { lock.l_len as u64 } else { length }).to_le_bytes());
                    out.extend_from_slice(&process.to_le_bytes());
                    put_string(out, client.to_bytes());
                }
            }
            // Tlink
            70 => {
                let (dir, target, name) = (self.fid(m.u32()?)?, self.fid(m.u32()?)?, m.name()?);
                let by_path = through_proc(target.path.as_raw_fd());
                check(unsafe {
                    libc::linkat(
                        libc::AT_FDCWD,
                        by_path.as_ptr(),
                        dir.path.as_raw_fd(),
                        name.as_ptr(),
                        libc::AT_SYMLINK_FOLLOW,
                    )
                })?;
            }
            // Trenameat
            74 => {
                let (from, old) = (self.fid(m.u32()?)?, m.name()?);
                let (to, new) = (self.fid(m.u32()?)?, m.name()?);
                check(unsafe {
                    libc::renameat(from.path.as_raw_fd(), old.as_ptr(), to.path.as_raw_fd(), new.as_ptr())
                })?;
            }
            // Tunlinkat
            76 => {
                let (dir, name, flags) = (self.fid(m.u32()?)?, m.name()?, m.u32()?);
                let flags = if flags & libc::AT_REMOVEDIR as u32 != 0 { libc::AT_REMOVEDIR } else { 0 };
                check(unsafe { libc::unlinkat(dir.path.as_raw_fd(), name.as_ptr(), flags) })?;
            }
            // Tread
            116 => {
                let (number, offset, count) = (m.u32()?, m.u64()?, m.u32()?);
                let fd = self.open_file(number)?.as_raw_fd();
                let room = count.min(self.msize - READ_HEAD) as usize;
                out.resize(11 + room, 0);
                let n = unsafe { libc::pread(fd, out[11..].as_mut_ptr().cast(), room, offset as libc::off_t) };
                if n < 0 {
                    return Err(errno());
                }
                out.truncate(11 + n as usize);
                out[7..11].copy_from_slice(&(n as u32).to_le_bytes());
            }
            // Twrite
            118 => {
                let (number, offset, count) = (m.u32()?, m.u64()?, m.u32()?);
                let data = m.bytes(count as usize)?;
                let fd = self.open_file(number)?.as_raw_fd();
                let mut done = 0;
                while done < data.len() {
                    let n = unsafe {
                        libc::pwrite(
                            fd,
                            data[done..].as_ptr().cast(),
                            data.len() - done,
                            (offset + done as u64) as libc::off_t,
                        )
                    };
                    if n < 0 && done == 0 {
                        return Err(errno());
                    }
                    if n <= 0 {
                        break;
                    }
                    done += n as usize;
                }
                out.extend_from_slice(&(done as u32).to_le_bytes());
            }
            // Extended attributes, renaming by handle, and anything unknown.
            _ => return Err(libc::EOPNOTSUPP),
        }
        Ok(())
    }
}
