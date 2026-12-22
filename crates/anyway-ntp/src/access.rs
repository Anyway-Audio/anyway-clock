// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Who may ask: client networks, and the list of them a server answers.
//!
//! RFC 5905 section 9.2 leaves access control to the implementation and
//! recommends one; RFC 8633 section 5.1 says to answer only allowed
//! networks, so as not to leak the reference ID and times to anyone who
//! asks. A request from outside the list gets no answer at all (no
//! Kiss-o'-Death either: that would still be an answer).
//!
//! The rules for writing a network are Anyway Clock's `[ntp] allow`
//! rules, kept here once so the settings check and the server agree: an
//! IPv4 or IPv6 address, optionally `/prefix` without leading zeros; never
//! prefix 0 (every address), never a host name.

use std::fmt;
use std::net::IpAddr;

/// One client network.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Network {
    v4: bool,
    /// The first address, host bits cleared (IPv4 in the low 32 bits).
    bits: u128,
    prefix: u8,
}

/// Why a network was refused, for the caller to put in its own message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkError(pub String);

impl fmt::Display for NetworkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NetworkError {}

fn mask(width: u8, prefix: u8) -> u128 {
    let host = u32::from(width - prefix);
    if host >= 128 {
        0
    } else {
        !((1u128 << host) - 1)
    }
}

impl Network {
    /// Reads `address` or `address/prefix`. Host bits may be set; they are
    /// cleared (`192.0.2.7/24` is `192.0.2.0/24`).
    pub fn parse(text: &str) -> Result<Network, NetworkError> {
        let bad = |why: &str| NetworkError(why.to_string());
        let (addr, prefix) = match text.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (text, None),
        };
        let ip: IpAddr = addr
            .parse()
            .map_err(|_| bad("an IPv4 or IPv6 address, optionally with /prefix"))?;
        let (v4, bits, width) = match ip {
            IpAddr::V4(a) => (true, u128::from(u32::from(a)), 32u8),
            IpAddr::V6(a) => (false, u128::from(a), 128u8),
        };
        let prefix = match prefix {
            None => width,
            Some(p) => p
                .parse()
                .ok()
                .filter(|n| {
                    *n <= width
                        && p.chars().all(|c| c.is_ascii_digit())
                        && !(p.len() > 1 && p.starts_with('0'))
                })
                .ok_or_else(|| {
                    bad(&format!(
                        "a prefix length 1 to {width}, without leading zeros"
                    ))
                })?,
        };
        if prefix == 0 {
            return Err(bad(
                "prefix 0 would serve every address; name the site's networks",
            ));
        }
        Ok(Network {
            v4,
            bits: bits & mask(width, prefix),
            prefix,
        })
    }

    fn width(&self) -> u8 {
        if self.v4 { 32 } else { 128 }
    }

    /// True when `addr` is in this network. An IPv4 client seen on a
    /// dual-stack socket (`::ffff:a.b.c.d`) is matched as IPv4 too.
    pub fn contains(&self, addr: IpAddr) -> bool {
        let check = |a: IpAddr| match a {
            IpAddr::V4(a) if self.v4 => {
                u128::from(u32::from(a)) & mask(32, self.prefix) == self.bits
            }
            IpAddr::V6(a) if !self.v4 => u128::from(a) & mask(128, self.prefix) == self.bits,
            _ => false,
        };
        check(addr) || check(addr.to_canonical())
    }

    /// True when the two share an address (one contains the other).
    pub fn overlaps(&self, other: &Network) -> bool {
        self.v4 == other.v4 && {
            let m = mask(self.width(), self.prefix.min(other.prefix));
            self.bits & m == other.bits & m
        }
    }
}

impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.v4 {
            write!(
                f,
                "{}/{}",
                std::net::Ipv4Addr::from(self.bits as u32),
                self.prefix
            )
        } else {
            write!(f, "{}/{}", std::net::Ipv6Addr::from(self.bits), self.prefix)
        }
    }
}

/// The networks a server answers. Empty answers nobody.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AllowList {
    networks: Vec<Network>,
}

impl AllowList {
    /// From networks already read.
    pub fn new(networks: Vec<Network>) -> Self {
        AllowList { networks }
    }

    /// Reads each entry ([`Network::parse`]); the error names the entry.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<Self, NetworkError> {
        entries
            .iter()
            .map(|e| {
                Network::parse(e.as_ref())
                    .map_err(|err| NetworkError(format!("{:?}: {err}", e.as_ref())))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(AllowList::new)
    }

    /// True when `addr` is in one of the networks.
    pub fn allows(&self, addr: IpAddr) -> bool {
        self.networks.iter().any(|n| n.contains(addr))
    }

    /// The networks.
    pub fn networks(&self) -> &[Network] {
        &self.networks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn networks_read_and_clear_host_bits() {
        let n = Network::parse("192.0.2.7/24").unwrap();
        assert_eq!(n, Network::parse("192.0.2.0/24").unwrap());
        assert_eq!(n.to_string(), "192.0.2.0/24");
        assert_eq!(
            Network::parse("198.51.100.7").unwrap().to_string(),
            "198.51.100.7/32"
        );
        assert_eq!(
            Network::parse("2001:db8::1/32").unwrap().to_string(),
            "2001:db8::/32"
        );
    }

    #[test]
    fn bad_networks_are_refused() {
        for bad in [
            "192.0.2.0/0",
            "::/0",
            "192.0.2.0/33",
            "2001:db8::/129",
            "192.0.2.0/024",
            "192.0.2.0/+24",
            "192.0.2.0/",
            "time.example",
            "",
        ] {
            assert!(Network::parse(bad).is_err(), "{bad}");
        }
        assert!(
            Network::parse("192.0.2.0/0")
                .unwrap_err()
                .0
                .contains("prefix 0")
        );
    }

    #[test]
    fn membership() {
        let n = Network::parse("192.0.2.0/24").unwrap();
        assert!(n.contains(ip("192.0.2.1")));
        assert!(n.contains(ip("192.0.2.255")));
        assert!(!n.contains(ip("192.0.3.1")));
        // The same client through a dual-stack socket.
        assert!(n.contains(ip("::ffff:192.0.2.9")));
        assert!(!n.contains(ip("2001:db8::1")));
        let v6 = Network::parse("2001:db8::/32").unwrap();
        assert!(v6.contains(ip("2001:db8:1::5")));
        assert!(!v6.contains(ip("2001:db9::5")));
        assert!(!v6.contains(ip("192.0.2.1")));
        let host = Network::parse("198.51.100.7").unwrap();
        assert!(host.contains(ip("198.51.100.7")) && !host.contains(ip("198.51.100.8")));
        let all_but_one_bit = Network::parse("128.0.0.0/1").unwrap();
        assert!(all_but_one_bit.contains(ip("203.0.113.1")));
        assert!(!all_but_one_bit.contains(ip("127.0.0.1")));
    }

    #[test]
    fn overlaps() {
        let a = Network::parse("192.0.2.0/24").unwrap();
        assert!(a.overlaps(&Network::parse("192.0.2.128/25").unwrap()));
        assert!(!a.overlaps(&Network::parse("192.0.3.0/24").unwrap()));
        assert!(
            !Network::parse("192.0.2.0/25")
                .unwrap()
                .overlaps(&Network::parse("192.0.2.128/25").unwrap())
        );
        // IPv4 and IPv6 networks never overlap as written.
        assert!(!a.overlaps(&Network::parse("::ffff:192.0.2.0/120").unwrap()));
    }

    #[test]
    fn an_allow_list() {
        let l = AllowList::parse(&["192.0.2.0/24", "2001:db8::/32"]).unwrap();
        assert!(l.allows(ip("192.0.2.4")));
        assert!(l.allows(ip("2001:db8::4")));
        assert!(!l.allows(ip("127.0.0.1")));
        assert!(!AllowList::default().allows(ip("192.0.2.4")));
        let e = AllowList::parse(&["192.0.2.0/24", "nope"]).unwrap_err();
        assert!(e.0.starts_with("\"nope\""), "{e}");
    }
}
