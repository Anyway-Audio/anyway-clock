// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A pool name (`pool.ntp.org` and the like): the addresses a name
//! resolves to, used as sources up to a number, with no I/O (the caller
//! resolves the name).
//!
//! RFC 8633 section 3.2: four or more diverse sources; so a pool keeps
//! [`DEFAULT_WANT`] sources by default. A source that is dropped (stopped
//! by a kiss, or cast off as a falseticker again and again) is set aside for [`BAN_S`] so the next resolution does not
//! give it straight back, and the pool asks for another (section 3.6:
//! use only servers you may use; a pool's DENY is final for that
//! address).

use std::net::IpAddr;

/// Sources a pool keeps by default (RFC 8633 section 3.2: at least four).
pub const DEFAULT_WANT: usize = 4;
/// How long a dropped address is not taken again, s (one day).
pub const BAN_S: f64 = 86_400.0;
/// The shortest time between two resolutions of a name, s.
pub const RESOLVE_EVERY_S: f64 = 300.0;

/// A pool.
#[derive(Clone, Debug)]
pub struct Pool {
    name: String,
    want: usize,
    members: Vec<IpAddr>,
    banned: Vec<(IpAddr, f64)>,
    last_resolved_s: Option<f64>,
}

impl Pool {
    /// A pool for `name`, keeping `want` sources (at least 1).
    pub fn new(name: &str, want: usize) -> Self {
        Pool {
            name: name.to_owned(),
            want: want.max(1),
            members: Vec::new(),
            banned: Vec::new(),
            last_resolved_s: None,
        }
    }

    /// The name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The addresses in use.
    pub fn members(&self) -> &[IpAddr] {
        &self.members
    }

    /// Whether the name should be resolved at `now_s`: short of members,
    /// not counting `silent` ones, and not resolved in the last
    /// [`RESOLVE_EVERY_S`].
    pub fn wants_resolving(&self, now_s: f64, silent: usize) -> bool {
        self.members.len().saturating_sub(silent) < self.want
            && self
                .last_resolved_s
                .is_none_or(|t| now_s - t >= RESOLVE_EVERY_S)
    }

    /// How many members it is short of.
    pub fn missing(&self) -> usize {
        self.want.saturating_sub(self.members.len())
    }

    /// How many of `addresses` are neither members nor set aside.
    pub fn new_addresses(&self, addresses: &[IpAddr], now_s: f64) -> usize {
        let mut new: Vec<IpAddr> = addresses
            .iter()
            .map(IpAddr::to_canonical)
            .filter(|a| !self.members.contains(a))
            .filter(|a| {
                !self
                    .banned
                    .iter()
                    .any(|(b, until)| b == a && *until > now_s)
            })
            .collect();
        new.sort_unstable();
        new.dedup();
        new.len()
    }

    /// Removes `address`, which a later resolution may give again.
    pub fn remove(&mut self, address: IpAddr) {
        let address = address.to_canonical();
        self.members.retain(|m| *m != address);
    }

    /// The name resolved to `addresses` at `now_s`: returns the ones to
    /// add as sources (new, not set aside, up to the number wanted).
    pub fn resolved(&mut self, addresses: &[IpAddr], now_s: f64) -> Vec<IpAddr> {
        self.last_resolved_s = Some(now_s);
        self.banned.retain(|(_, until)| *until > now_s);
        let mut added = Vec::new();
        for a in addresses {
            let a = a.to_canonical();
            if self.members.len() >= self.want {
                break;
            }
            if self.members.contains(&a) || self.banned.iter().any(|(b, _)| *b == a) {
                continue;
            }
            self.members.push(a);
            added.push(a);
        }
        added
    }

    /// Drops `address` at `now_s` and sets it aside for [`BAN_S`].
    pub fn drop_member(&mut self, address: IpAddr, now_s: f64) {
        let address = address.to_canonical();
        self.members.retain(|m| *m != address);
        self.banned.push((address, now_s + BAN_S));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn takes_up_to_want_and_no_duplicates() {
        let mut p = Pool::new("pool.example.com", 2);
        assert!(p.wants_resolving(0.0, 0));
        let got = p.resolved(
            &[
                ip("192.0.2.1"),
                ip("192.0.2.1"),
                ip("192.0.2.2"),
                ip("192.0.2.3"),
            ],
            0.0,
        );
        assert_eq!(got, [ip("192.0.2.1"), ip("192.0.2.2")]);
        assert!(!p.wants_resolving(1.0, 0));
    }

    #[test]
    fn a_dropped_address_is_not_taken_back_for_a_day() {
        let mut p = Pool::new("pool.example.com", 2);
        p.resolved(&[ip("192.0.2.1"), ip("192.0.2.2")], 0.0);
        p.drop_member(ip("192.0.2.1"), 10.0);
        assert!(!p.wants_resolving(100.0, 0), "not again within 300 s");
        assert!(p.wants_resolving(400.0, 0));
        assert_eq!(p.resolved(&[ip("192.0.2.1")], 400.0), Vec::<IpAddr>::new());
        assert_eq!(p.resolved(&[ip("192.0.2.9")], 800.0), [ip("192.0.2.9")]);
        p.drop_member(ip("192.0.2.9"), 900.0);
        assert_eq!(
            p.resolved(&[ip("::ffff:192.0.2.1")], 10.0 + BAN_S + 1.0),
            [ip("192.0.2.1")]
        );
    }
}
