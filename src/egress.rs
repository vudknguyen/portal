//! Filtered networking: the only way out of a `net=filtered` sandbox.
//!
//! The guest has no network device. Its agent listens on 127.0.0.1 as an
//! HTTP proxy and hands every connection, untouched, to the runner over
//! vsock. Everything that matters happens here on the host side, outside the
//! guest's reach: parse the proxy request, check the destination host against
//! the sandbox's allowlist, refuse private addresses, then connect out.
//!
//! Limit to know about: an HTTPS tunnel (CONNECT) is opaque, so the proxy
//! checks where the connection goes but not which site is asked for inside
//! the TLS session. Allowing a host on a shared CDN therefore lets a
//! determined program reach other sites on that CDN ("domain fronting").
//! Allowlist hosts you trust, not just hosts you need.
//!
//! Policy is by host name, which is what an allowlist author means
//! ("pypi.org"), not by IP. The cost is that only proxy-aware programs get
//! out, which covers package managers, git over HTTPS, curl and wget.

use std::fs::File;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::OwnedFd;
use std::time::Duration;

/// One allowlist entry: `host`, `*.domain`, optionally with `:port`.
/// Without a port, an entry covers 80 and 443 only.
pub struct Rule {
    host: String,
    port: Option<u16>,
}

pub struct Policy(Vec<Rule>);

impl Policy {
    pub fn parse(list: &str) -> Self {
        let rules = list
            .split(',')
            .filter(|r| !r.is_empty())
            .map(|r| match r.rsplit_once(':').and_then(|(h, p)| Some((h, p.parse().ok()?))) {
                Some((host, port)) => Rule { host: host.to_ascii_lowercase(), port: Some(port) },
                None => Rule { host: r.to_ascii_lowercase(), port: None },
            })
            .collect();
        Self(rules)
    }

    pub fn allows(&self, host: &str, port: u16) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        self.0.iter().any(|rule| {
            let host_ok = match rule.host.strip_prefix("*.") {
                Some(domain) => host.strip_suffix(domain).is_some_and(|sub| sub.ends_with('.')),
                None => rule.host == host,
            };
            let port_ok = match rule.port {
                Some(p) => p == port,
                None => port == 80 || port == 443,
            };
            host_ok && port_ok
        })
    }
}

/// Addresses a sandbox must not reach through a host name: the Mac itself,
/// the local network, cloud metadata services.
fn is_internal(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
                || v4.is_broadcast() || v4.is_multicast()
                || o[0] == 0 // "this network"
                || (o[0] == 100 && o[1] & 0xc0 == 64) // CGNAT 100.64/10
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // protocol assignments
                || (o[0] == 198 && o[1] & 0xfe == 18) // benchmarking 198.18/15
                || o[0] >= 240 // reserved
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let v4 = |hi: u16, lo: u16| {
                IpAddr::V4(std::net::Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8))
            };
            // Forms that carry an IPv4 address inside are judged by that
            // address, and only where the layout is unambiguous: mapped,
            // compatible, well-known NAT64 (/96) and 6to4. The other
            // translation and tunnelling ranges (local NAT64, Teredo and the
            // rest of 2001::/23) are refused outright.
            if (s[0] == 0x64 && s[1] == 0xff9b && s[2..6] != [0; 4]) || (s[0] == 0x2001 && s[1] < 0x200) {
                return true;
            }
            let embedded = if s[..5] == [0; 5]
                && (s[5] == 0xffff || s[5] == 0)
                && (s[6], s[7]) != (0, 0)
                && (s[6], s[7]) != (0, 1)
            {
                Some(v4(s[6], s[7]))
            } else if s[0] == 0x64 && s[1] == 0xff9b {
                Some(v4(s[6], s[7]))
            } else if s[0] == 0x2002 {
                Some(v4(s[1], s[2]))
            } else {
                None
            };
            match embedded {
                Some(v4) => is_internal(v4),
                // Otherwise only global unicast (2000::/3) is outside.
                None => s[0] & 0xe000 != 0x2000,
            }
        }
    }
}

fn split_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None => default_port,
        };
        return Some((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host.to_string(), port.parse().ok()?)),
        None => Some((authority.to_string(), default_port)),
    }
}

fn refuse(mut conn: &File, status: &str, why: &str) {
    let _ = write!(
        conn,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{why}\n",
        why.len() + 1
    );
}

/// Resolve and connect, never to an internal address unless the allowlist
/// names that address literally.
fn connect(host: &str, port: u16) -> Result<TcpStream, String> {
    let literal = host.parse::<IpAddr>().is_ok();
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {host}: {e}"))?
        .filter(|a| literal || !is_internal(a.ip()))
        .collect();
    if addrs.is_empty() {
        return Err(format!("{host} resolves only to internal addresses"));
    }
    let mut last = String::new();
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(10)) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => last = format!("{addr}: {e}"),
        }
    }
    Err(last)
}

/// Rewrite a proxied plain-HTTP request for the upstream server: origin-form
/// target, one request per connection (so every request is checked), and a
/// `Host` header built from the destination that was checked. The client's
/// own `Host` is dropped: otherwise it could name an allowed host in the URL
/// and a different site on the same server in `Host`.
fn origin_request(method: &str, path: &str, version: &str, host: &str, port: u16, headers: &[&str]) -> String {
    let authority = match (host.contains(':'), port) {
        (true, 80) => format!("[{host}]"),
        (true, _) => format!("[{host}]:{port}"),
        (false, 80) => host.to_string(),
        (false, _) => format!("{host}:{port}"),
    };
    let mut out = format!("{method} {path} {version}\r\nHost: {authority}\r\n");
    for line in headers.iter().filter(|l| !l.is_empty()) {
        let name = line.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
        if !matches!(name.as_str(), "host" | "connection" | "proxy-connection" | "proxy-authorization") {
            out.push_str(line);
            out.push_str("\r\n");
        }
    }
    out.push_str("Connection: close\r\n\r\n");
    out
}

/// Serve one proxy connection from the guest.
pub fn serve(guest: File, policy: &Policy) {
    // Read the request head.
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    let end = loop {
        if let Some(i) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match (&guest).read(&mut buf) {
            Ok(n) if n > 0 && head.len() < 64 * 1024 => head.extend_from_slice(&buf[..n]),
            _ => return,
        }
    };
    let text = String::from_utf8_lossy(&head[..end]).into_owned();
    let mut lines = text.split("\r\n");
    let mut request = lines.next().unwrap_or("").split(' ');
    let (Some(method), Some(target), Some(version)) = (request.next(), request.next(), request.next()) else {
        return refuse(&guest, "400 Bad Request", "Portal: malformed proxy request");
    };

    let tunnel = method.eq_ignore_ascii_case("CONNECT");
    let (authority, path) = if tunnel {
        (target, "")
    } else if let Some(rest) = target.strip_prefix("http://") {
        match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        }
    } else if target.starts_with("https://") {
        // Some simple clients (busybox wget) cannot tunnel HTTPS through a proxy.
        return refuse(
            &guest,
            "400 Bad Request",
            "Portal: HTTPS must be tunnelled with CONNECT; this client does not support HTTPS through a proxy",
        );
    } else {
        return refuse(
            &guest,
            "400 Bad Request",
            "Portal: this is an HTTP proxy; send an absolute http:// URL or CONNECT",
        );
    };
    let Some((host, port)) = split_host_port(authority, if tunnel { 443 } else { 80 }) else {
        return refuse(&guest, "400 Bad Request", "Portal: bad destination");
    };

    if !policy.allows(&host, port) {
        eprintln!("[egress] denied {host}:{port}");
        let why = format!("Portal: {host}:{port} is not on this sandbox's network allowlist");
        return refuse(&guest, "403 Forbidden", &why);
    }
    let mut upstream = match connect(&host, port) {
        Ok(stream) => stream,
        Err(e) => {
            eprintln!("[egress] failed {host}:{port}: {e}");
            return refuse(&guest, "502 Bad Gateway", &format!("Portal: {e}"));
        }
    };
    eprintln!("[egress] allowed {host}:{port}");

    let sent = if tunnel {
        (&guest).write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
    } else {
        let headers: Vec<&str> = lines.collect();
        upstream.write_all(origin_request(method, path, version, &host, port, &headers).as_bytes())
    };
    // Anything the guest sent after the head belongs to the upstream.
    if sent.is_err() || upstream.write_all(&head[end..]).is_err() {
        return;
    }
    crate::runner::pipe(guest, File::from(OwnedFd::from(upstream)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_matching() {
        let p = Policy::parse("pypi.org,*.pythonhosted.org,example.com:8443");
        assert!(p.allows("pypi.org", 443));
        assert!(p.allows("PyPI.org.", 80));
        assert!(!p.allows("pypi.org", 22));
        assert!(!p.allows("evilpypi.org", 443));
        assert!(!p.allows("pypi.org.evil.com", 443));
        assert!(p.allows("files.pythonhosted.org", 443));
        assert!(!p.allows("pythonhosted.org", 443));
        assert!(!p.allows("xpythonhosted.org", 443));
        assert!(p.allows("example.com", 8443));
        assert!(!p.allows("example.com", 443));
        assert!(!Policy::parse("").allows("pypi.org", 443));
    }

    #[test]
    fn internal_addresses() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.64.1",
            "169.254.169.254",
            "::1",
            "fd00::1",
            "::ffff:10.0.0.1",
            "100.64.0.1",
            "0.1.2.3",
            "::10.0.0.1",
            "64:ff9b::7f00:1",
            "64:ff9b:1::a00:1",
            "64:ff9b:1::101:101",
            "64:ff9b:0:1::101:101",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "2002:c0a8:101::1",
            "fec0::1",
            "::",
            "fe80::1",
            "ff02::1",
            "240.0.0.1",
        ] {
            assert!(is_internal(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "151.101.0.223", "2606:4700::1111", "64:ff9b::101:101", "2002:101:101::1"] {
            assert!(!is_internal(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn forwarded_request_uses_the_checked_host() {
        let headers = [
            "Host: evil.example",
            "host : also-evil.example",
            "User-Agent: t",
            "Proxy-Connection: keep-alive",
            "Connection: keep-alive",
            "",
        ];
        let out = origin_request("GET", "/x", "HTTP/1.1", "pypi.org", 80, &headers);
        assert_eq!(out, "GET /x HTTP/1.1\r\nHost: pypi.org\r\nUser-Agent: t\r\nConnection: close\r\n\r\n");
        assert!(origin_request("GET", "/", "HTTP/1.1", "a.com", 8080, &[]).contains("Host: a.com:8080\r\n"));
        assert!(origin_request("GET", "/", "HTTP/1.1", "::1", 8080, &[]).contains("Host: [::1]:8080\r\n"));
    }

    #[test]
    fn host_port_parsing() {
        assert_eq!(split_host_port("a.com:8080", 80), Some(("a.com".into(), 8080)));
        assert_eq!(split_host_port("a.com", 80), Some(("a.com".into(), 80)));
        assert_eq!(split_host_port("[::1]:443", 80), Some(("::1".into(), 443)));
        assert_eq!(split_host_port("a.com:x", 80), None);
    }
}
