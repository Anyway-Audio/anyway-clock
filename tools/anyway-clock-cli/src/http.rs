// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The read-only metrics listener, under the rules of Anyway Route's
//! (docs/metrics.md there):
//!
//! - **Peers**: loopback, and peers in an interface prefix that also holds
//!   the address the connection arrived at (link-local to link-local
//!   included). Any other peer is closed unanswered.
//! - **Host**: a private, link-local or loopback address, a `.local` name or
//!   `localhost` (against DNS rebinding), else 403.
//! - **No browser pages**: a request with an `Origin` is 403.
//! - **Read-only**: `GET` and `HEAD` of `/metrics` only (405, 404).
//! - **Bounded**: one request per connection, its head at most 4 KiB within
//!   5 s, at most 4 connections at once.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyway_clock_core::metrics::CONTENT_TYPE;

/// The largest request head read.
pub const MAX_HEAD_BYTES: usize = 4096;
/// How long a peer has to send its head.
pub const HEAD_TIMEOUT: Duration = Duration::from_secs(5);
/// How many connections are served at once.
pub const MAX_CONNECTIONS: usize = 4;
/// The one path served.
pub const PATH: &str = "/metrics";

/// An interface prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prefix {
    /// The network's address.
    pub addr: IpAddr,
    /// Its length in bits.
    pub len: u8,
}

impl Prefix {
    /// From an address and a netmask; None when the mask is not
    /// contiguous or the families differ.
    pub fn from_netmask(addr: IpAddr, mask: IpAddr) -> Option<Prefix> {
        let (bits, len) = match (addr, mask) {
            (IpAddr::V4(_), IpAddr::V4(m)) => (u128::from(u32::from(m)) << 96, 32),
            (IpAddr::V6(_), IpAddr::V6(m)) => (u128::from(m), 128),
            _ => return None,
        };
        let ones = bits.leading_ones();
        if bits.checked_shl(ones).unwrap_or(0) != 0 || ones > len {
            return None;
        }
        Some(Prefix {
            addr,
            len: ones as u8,
        })
    }

    /// True when `ip` is in this prefix.
    pub fn contains(&self, ip: IpAddr) -> bool {
        let (a, b, total) = match (self.addr, ip) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                (u128::from(u32::from(a)), u128::from(u32::from(b)), 32u32)
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => (u128::from(a), u128::from(b), 128u32),
            _ => return false,
        };
        let len = u32::from(self.len).min(total);
        if len == 0 {
            return true;
        }
        let shift = total - len;
        (a >> shift) == (b >> shift)
    }
}

fn link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// The peer rule. Prefixes shorter than /8 (IPv4) or /16 (IPv6) are
/// ignored, as in Anyway Control's listener.
pub fn peer_allowed(peer: IpAddr, local: IpAddr, prefixes: &[Prefix]) -> bool {
    let (peer, local) = (canonical(peer), canonical(local));
    if peer.is_loopback() {
        return true;
    }
    if link_local(peer) && link_local(local) && peer.is_ipv4() == local.is_ipv4() {
        return true;
    }
    prefixes.iter().any(|p| {
        let min = if p.addr.is_ipv4() { 8 } else { 16 };
        p.len >= min && p.contains(local) && p.contains(peer)
    })
}

/// The prefixes of interface addresses (address, netmask). A link-local
/// address gives none, whatever the interface list holds: `if-addrs` lists
/// them only where some crate of the build turns its `link-local` feature
/// on (Anyway Base 0.1.0-beta.15's `anyway-dns` and `anyway-http` do), and a
/// listed one, with a short mask, would let in peers far outside the link.
/// Link-local peers of a link-local address are let in by `peer_allowed`'s
/// own rule, as before.
pub fn prefixes_of(addrs: impl IntoIterator<Item = (IpAddr, IpAddr)>) -> Vec<Prefix> {
    addrs
        .into_iter()
        .filter(|(addr, _)| !link_local(canonical(*addr)))
        .filter_map(|(addr, mask)| Prefix::from_netmask(addr, mask))
        .collect()
}

/// The machine's interface prefixes, read again at most once a second.
pub struct Prefixes {
    read_at: Option<Instant>,
    list: Vec<Prefix>,
}

impl Prefixes {
    /// None read yet.
    pub fn new() -> Prefixes {
        Prefixes {
            read_at: None,
            list: Vec::new(),
        }
    }

    /// The prefixes now.
    pub fn get(&mut self) -> &[Prefix] {
        if self
            .read_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.read_at = Some(Instant::now());
            if let Ok(ifs) = if_addrs::get_if_addrs() {
                self.list = prefixes_of(ifs.iter().map(|i| match &i.addr {
                    if_addrs::IfAddr::V4(v4) => (IpAddr::V4(v4.ip), IpAddr::V4(v4.netmask)),
                    if_addrs::IfAddr::V6(v6) => (IpAddr::V6(v6.ip), IpAddr::V6(v6.netmask)),
                }));
            }
        }
        &self.list
    }
}

fn private_or_local(ip: IpAddr) -> bool {
    match canonical(ip) {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                // 100.64.0.0/10, shared address space (RFC 6598)
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            v6.is_loopback() || link_local(IpAddr::V6(v6)) || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// An IPv4 address in plain dotted decimal only (no leading zeros, no
/// short forms), so a Host cannot dress a public address as a private one.
fn strict_v4(text: &str) -> Option<Ipv4Addr> {
    let parts: Vec<&str> = text.split('.').collect();
    if parts.len() != 4
        || parts
            .iter()
            .any(|p| p.is_empty() || p.len() > 3 || (p.len() > 1 && p.starts_with('0')))
    {
        return None;
    }
    text.parse().ok()
}

/// The Host rule.
pub fn host_allowed(host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    // Strip the port: "[v6]:port", "v4:port", "name:port".
    let name = if let Some(rest) = host.strip_prefix('[') {
        match rest.split_once(']') {
            Some((inner, tail)) if tail.is_empty() || tail.starts_with(':') => inner.to_string(),
            _ => return false,
        }
    } else if host.matches(':').count() == 1 {
        host.split_once(':')
            .map(|(h, _)| h.to_string())
            .unwrap_or(host)
    } else {
        host
    };
    if let Some(v4) = strict_v4(&name) {
        return private_or_local(IpAddr::V4(v4));
    }
    let bare = name.split('%').next().unwrap_or("");
    if let Ok(v6) = bare.parse::<Ipv6Addr>() {
        return private_or_local(IpAddr::V6(v6));
    }
    if name == "localhost" {
        return true;
    }
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    match name.strip_suffix(".local") {
        Some(rest) => !rest.is_empty() && rest.split('.').all(label_ok),
        None => false,
    }
}

/// What a request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// The metrics; true for HEAD.
    Metrics {
        /// HEAD: no body.
        head_only: bool,
    },
    /// 400
    Bad,
    /// 403
    Forbidden,
    /// 404
    NotFound,
    /// 405
    Method,
}

/// Reads a request head.
pub fn read_request(head: &str) -> Asked {
    let mut lines = head.split("\r\n");
    let Some(first) = lines.next() else {
        return Asked::Bad;
    };
    let parts: Vec<&str> = first.split(' ').collect();
    let [method, target, version] = parts.as_slice() else {
        return Asked::Bad;
    };
    if !version.starts_with("HTTP/1.") {
        return Asked::Bad;
    }
    let mut host = None;
    let mut hosts = 0;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once(':') else {
            return Asked::Bad;
        };
        let k = k.trim().to_ascii_lowercase();
        if k == "origin" {
            return Asked::Forbidden;
        }
        if k == "host" {
            hosts += 1;
            host = Some(v.trim().to_string());
        }
    }
    if hosts != 1 || !host.as_deref().is_some_and(host_allowed) {
        return Asked::Forbidden;
    }
    let path = target.split('?').next().unwrap_or("");
    if path != PATH {
        return Asked::NotFound;
    }
    match *method {
        "GET" => Asked::Metrics { head_only: false },
        "HEAD" => Asked::Metrics { head_only: true },
        _ => Asked::Method,
    }
}

fn answer(status: u16, reason: &str, content_type: &str, body: &[u8], head_only: bool) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    if !head_only {
        out.extend_from_slice(body);
    }
    out
}

fn read_head(stream: &mut TcpStream) -> Option<String> {
    let deadline = Instant::now() + HEAD_TIMEOUT;
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        stream
            .set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .ok()?;
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            buf.truncate(end + 4);
            return String::from_utf8(buf).ok();
        }
        if buf.len() > MAX_HEAD_BYTES {
            return None;
        }
    }
}

fn serve_one(mut stream: TcpStream, text: Arc<Mutex<String>>) {
    let Some(head) = read_head(&mut stream) else {
        return;
    };
    let reply = match read_request(&head) {
        Asked::Metrics { head_only } => {
            let body = text.lock().map(|t| t.clone()).unwrap_or_default();
            answer(200, "OK", CONTENT_TYPE, body.as_bytes(), head_only)
        }
        Asked::Bad => answer(400, "Bad Request", "text/plain", b"bad request\n", false),
        Asked::Forbidden => answer(403, "Forbidden", "text/plain", b"forbidden\n", false),
        Asked::NotFound => answer(404, "Not Found", "text/plain", b"not found\n", false),
        Asked::Method => answer(
            405,
            "Method Not Allowed",
            "text/plain",
            b"GET or HEAD\n",
            false,
        ),
    };
    let _ = stream.set_write_timeout(Some(HEAD_TIMEOUT));
    let _ = stream.write_all(&reply);
}

/// Binds the listener.
pub fn bind(addr: SocketAddr) -> io::Result<TcpListener> {
    TcpListener::bind(addr)
}

/// Serves `text` (the latest metrics) until the process ends.
pub fn serve(listener: TcpListener, text: Arc<Mutex<String>>) {
    let busy = Arc::new(AtomicUsize::new(0));
    let mut prefixes = Prefixes::new();
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let (Ok(peer), Ok(local)) = (stream.peer_addr(), stream.local_addr()) else {
            continue;
        };
        if !peer_allowed(peer.ip(), local.ip(), prefixes.get()) {
            continue; // dropped unanswered
        }
        if busy.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            busy.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let busy = Arc::clone(&busy);
        let text = Arc::clone(&text);
        std::thread::spawn(move || {
            serve_one(stream, text);
            busy.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn the_host_rule() {
        for ok in [
            "192.168.0.1",
            "10.0.0.1:9101",
            "172.16.0.1",
            "100.64.0.1",
            "169.254.2.30",
            "127.0.0.1",
            "[fe80::1]:9101",
            "[fd00::1]",
            "[::1]",
            "localhost",
            "localhost:9101",
            "clock.local",
            "a.b.local:9101",
        ] {
            assert!(host_allowed(ok), "refused {ok}");
        }
        for no in [
            "",
            "8.8.8.8",
            "192.0.2.1",
            "192.168.0.010",
            "0x7f.0.0.1",
            "example.com",
            "evil.example.com:9101",
            ".local",
            "-a.local",
            "[2001:db8::1]",
            "[fe80::1",
            "a b.local",
        ] {
            assert!(!host_allowed(no), "allowed {no}");
        }
    }

    #[test]
    fn only_get_and_head_of_metrics_from_a_local_host_and_no_page() {
        let req =
            |first: &str, extra: &str| format!("{first}\r\nHost: 169.254.2.30:9101\r\n{extra}\r\n");
        assert_eq!(
            read_request(&req("GET /metrics HTTP/1.1", "")),
            Asked::Metrics { head_only: false }
        );
        assert_eq!(
            read_request(&req("HEAD /metrics?x=1 HTTP/1.0", "")),
            Asked::Metrics { head_only: true }
        );
        assert_eq!(
            read_request(&req("POST /metrics HTTP/1.1", "")),
            Asked::Method
        );
        assert_eq!(read_request(&req("GET / HTTP/1.1", "")), Asked::NotFound);
        assert_eq!(
            read_request(&req(
                "GET /metrics HTTP/1.1",
                "Origin: http://example.com\r\n"
            )),
            Asked::Forbidden
        );
        assert_eq!(
            read_request("GET /metrics HTTP/1.1\r\nHost: example.com\r\n\r\n"),
            Asked::Forbidden
        );
        assert_eq!(
            read_request("GET /metrics HTTP/1.1\r\n\r\n"),
            Asked::Forbidden
        );
        assert_eq!(
            read_request(&req("GET /metrics HTTP/1.1", "Host: 10.0.0.1\r\n")),
            Asked::Forbidden,
            "two Host lines"
        );
        assert_eq!(read_request("GARBAGE\r\n\r\n"), Asked::Bad);
        assert_eq!(read_request("GET /metrics SPDY/3\r\n\r\n"), Asked::Bad);
    }

    #[test]
    fn no_request_head_gets_the_metrics_by_accident() {
        // A property test without a dependency: heads built from a fixed
        // pseudo-random sequence out of the pieces a request is made of,
        // and raw noise. The reader must never panic, and must answer
        // with the metrics only for GET or HEAD of the exact path with
        // exactly one allowed Host and no Origin.
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |n: usize| -> usize {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let methods = ["GET", "HEAD", "POST", "get", "", "GET ", "OPTIONS", "G\0T"];
        let targets = [
            "/metrics",
            "/metrics?x=1",
            "/",
            "/metrics/",
            "//metrics",
            "",
            "/metrics#a",
            "*",
            "/Metrics",
        ];
        let versions = ["HTTP/1.1", "HTTP/1.0", "HTTP/2", "", "HTTP/1.", "http/1.1"];
        let headers = [
            "Host: 127.0.0.1:9101",
            "Host: localhost",
            "Host: example.com",
            "host:192.0.2.7",
            "Origin: http://192.0.2.1",
            "origin:x",
            "X-A: b",
            "NoColon",
            "",
            ": empty",
            "Host:",
            "Host: 127.0.0.1\tx",
            "HOST : 127.0.0.1",
        ];
        let seps = ["\r\n", "\n", "\r", " "];
        for _ in 0..20_000 {
            let mut head = String::new();
            let sep = seps[next(8).min(3) % 4];
            let sep = if next(10) == 0 { sep } else { "\r\n" };
            head.push_str(methods[next(methods.len())]);
            head.push(' ');
            head.push_str(targets[next(targets.len())]);
            if next(12) != 0 {
                head.push(' ');
            }
            head.push_str(versions[next(versions.len())]);
            head.push_str(sep);
            for _ in 0..next(5) {
                head.push_str(headers[next(headers.len())]);
                head.push_str(sep);
            }
            head.push_str(sep);
            if next(20) == 0 {
                // Noise: any bytes that are still text.
                head = (0..next(64)).map(|_| char::from(next(128) as u8)).collect();
            }
            let asked = read_request(&head);
            if let Asked::Metrics { head_only } = asked {
                let mut lines = head.split("\r\n");
                let first = lines.next().unwrap();
                let want = if head_only { "HEAD " } else { "GET " };
                assert!(first.starts_with(want), "{head:?}");
                let target = first.split(' ').nth(1).unwrap();
                assert!(
                    target == "/metrics" || target.starts_with("/metrics?"),
                    "{head:?}"
                );
                let named: Vec<&str> = lines.take_while(|l| !l.is_empty()).collect();
                let hosts: Vec<&&str> = named
                    .iter()
                    .filter(|l| {
                        l.split(':')
                            .next()
                            .unwrap()
                            .trim()
                            .eq_ignore_ascii_case("host")
                    })
                    .collect();
                assert_eq!(hosts.len(), 1, "{head:?}");
                assert!(
                    !named.iter().any(|l| l
                        .split(':')
                        .next()
                        .unwrap()
                        .trim()
                        .eq_ignore_ascii_case("origin")),
                    "{head:?}"
                );
                let host = hosts[0].split_once(':').unwrap().1.trim();
                assert!(host_allowed(host), "{head:?}");
            }
        }
    }

    #[test]
    fn peers_are_those_of_the_local_subnet() {
        let lan = Prefix::from_netmask(ip("192.168.0.10"), ip("255.255.255.0")).unwrap();
        assert_eq!(lan.len, 24);
        let wide = Prefix::from_netmask(ip("10.0.0.1"), ip("128.0.0.0")).unwrap();
        let list = [lan, wide];
        assert!(peer_allowed(ip("192.168.0.77"), ip("192.168.0.10"), &list));
        assert!(!peer_allowed(ip("192.168.1.77"), ip("192.168.0.10"), &list));
        assert!(peer_allowed(ip("127.0.0.1"), ip("127.0.0.1"), &list));
        assert!(peer_allowed(ip("::ffff:127.0.0.1"), ip("::1"), &list));
        assert!(peer_allowed(ip("169.254.2.31"), ip("169.254.2.30"), &[]));
        assert!(peer_allowed(ip("fe80::2"), ip("fe80::1"), &[]));
        // A /1 is ignored.
        assert!(!peer_allowed(ip("10.9.9.9"), ip("10.0.0.1"), &list));
        assert!(Prefix::from_netmask(ip("10.0.0.1"), ip("255.0.255.0")).is_none());
        let v6 = Prefix::from_netmask(ip("fd00::1"), ip("ffff:ffff:ffff:ffff::")).unwrap();
        assert_eq!(v6.len, 64);
        assert!(v6.contains(ip("fd00::9")));
        assert!(!v6.contains(ip("fd01::9")));
    }

    #[test]
    fn link_local_interfaces_give_no_prefix() {
        // What an interface list holds when `if-addrs`' `link-local`
        // feature is on: a card with a 169.254 address (here with a wrong,
        // short mask), an IPv6 link-local one, and an ordinary one.
        let listed = [
            (ip("169.254.1.1"), ip("255.0.0.0")),
            (ip("fe80::1"), ip("ffff:ffff:ffff:ffff::")),
            (ip("192.168.0.10"), ip("255.255.255.0")),
        ];
        // Built as before this was filtered, a public-looking peer gets in.
        let raw: Vec<Prefix> = listed
            .iter()
            .filter_map(|(a, m)| Prefix::from_netmask(*a, *m))
            .collect();
        assert!(peer_allowed(ip("169.200.0.1"), ip("169.254.1.1"), &raw));
        let list = prefixes_of(listed);
        assert_eq!(list.len(), 1);
        assert!(!peer_allowed(ip("169.200.0.1"), ip("169.254.1.1"), &list));
        // Those on the same link are let in as before.
        assert!(peer_allowed(ip("169.254.7.7"), ip("169.254.1.1"), &list));
        assert!(peer_allowed(ip("fe80::2"), ip("fe80::1"), &list));
        assert!(peer_allowed(ip("192.168.0.77"), ip("192.168.0.10"), &list));
        // Across families, or to a non-link-local local address, not.
        assert!(!peer_allowed(ip("fe80::2"), ip("192.168.0.10"), &list));
        assert!(!peer_allowed(ip("169.254.7.7"), ip("192.168.0.10"), &list));
    }

    #[test]
    fn a_scrape_on_loopback() {
        let listener = bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let text = Arc::new(Mutex::new("anyway_clock_healthy 1\n".to_string()));
        let t2 = Arc::clone(&text);
        std::thread::spawn(move || serve(listener, t2));
        let get = |req: &str| {
            let mut s = TcpStream::connect(addr).unwrap();
            let _ = s.write_all(req.as_bytes());
            let mut out = String::new();
            // A connection closed with the request unread may be reset.
            let _ = s.read_to_string(&mut out);
            out
        };
        let ok = get("GET /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(ok.starts_with("HTTP/1.1 200 OK\r\n"), "{ok}");
        assert!(ok.contains("Content-Type: text/plain; version=0.0.4; charset=utf-8\r\n"));
        assert!(ok.ends_with("\r\n\r\nanyway_clock_healthy 1\n"));
        let head = get("HEAD /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(
            head.contains("Content-Length: 23\r\n") && head.ends_with("\r\n\r\n"),
            "{head}"
        );
        let no = get("GET /metrics HTTP/1.1\r\nHost: example.com\r\n\r\n");
        assert!(no.starts_with("HTTP/1.1 403 "));
        // A head that never ends is cut off at MAX_HEAD_BYTES.
        let long = format!(
            "GET /metrics HTTP/1.1\r\nX: {}",
            "a".repeat(MAX_HEAD_BYTES + 10)
        );
        assert_eq!(get(&long), "");
    }
}
