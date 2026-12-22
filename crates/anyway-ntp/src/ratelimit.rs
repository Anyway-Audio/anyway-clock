// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Answer rate limiting per client address, with the meaning chrony.conf(5)
//! documents for its `ratelimit` directive (learned from the manual only):
//!
//! * `interval`: the least mean interval between answers, log2 s (-19 to
//!   12; 3 is 8 s);
//! * `burst`: answers that may go out back to back past that (1 to 255);
//! * `leak`: past the limit, a request is still answered with probability
//!   2^-leak (1 to 4), so a forger sending with a victim's address cannot
//!   cut the victim off;
//! * `kod`: past the limit, a Kiss-o'-Death RATE goes out with probability
//!   2^-kod (0 off, to 4), on top of the leak.
//!
//! Here that is a token bucket per address: a token every 2^interval s,
//! at most `burst` of them, one taken by each answer within the limit.
//! Leaked answers and kisses take none. Addresses are kept as given; an
//! IPv4 client on a dual-stack socket is folded to its IPv4 address.
//!
//! Not done: chrony's documentation also describes pausing the limit for
//! a client that polls faster when it gets no answer; that behaviour is
//! not specified closely enough there to copy, and is left out.
//!
//! The table of clients is bounded ([`Limiter::new`]'s `capacity`). When
//! full, a new address takes the place of the one heard least recently.
//! The same table gives the per-client counts `clients` reports.

use std::collections::HashMap;
use std::net::IpAddr;

/// The settings, as chrony's `ratelimit` options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimit {
    /// The least mean interval between answers, log2 s.
    pub interval: i8,
    /// Answers allowed back to back.
    pub burst: u8,
    /// Past the limit, one request in 2^leak is still answered.
    pub leak: u8,
    /// Past the limit, one request in 2^kod gets a KoD RATE; 0 never.
    pub kod: u8,
}

impl Default for RateLimit {
    /// What Anyway Clock renders today: `ratelimit interval 3 burst 8 leak
    /// 2`, no KoD.
    fn default() -> Self {
        RateLimit {
            interval: 3,
            burst: 8,
            leak: 2,
            kod: 0,
        }
    }
}

impl RateLimit {
    /// Checks the ranges chrony.conf(5) gives.
    pub fn check(&self) -> Result<(), String> {
        if !(-19..=12).contains(&self.interval) {
            return Err(format!("interval {} (-19 to 12)", self.interval));
        }
        if self.burst == 0 {
            return Err("burst 0 (1 to 255)".into());
        }
        if !(1..=4).contains(&self.leak) {
            return Err(format!("leak {} (1 to 4)", self.leak));
        }
        if self.kod > 4 {
            return Err(format!("kod {} (0 to 4)", self.kod));
        }
        Ok(())
    }
}

/// What to do with one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Answer it (within the limit, or leaked).
    Answer,
    /// Send a Kiss-o'-Death RATE.
    Kiss,
    /// Send nothing.
    Drop,
}

/// One client's record.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClientRecord {
    /// Its address.
    pub address: IpAddr,
    /// Requests seen.
    pub hits: u64,
    /// Requests over the limit and not answered (dropped or kissed).
    pub drops: u64,
    /// Of those, kissed.
    pub kisses: u64,
    /// When last heard, the caller's monotonic seconds.
    pub last_s: f64,
    tokens: f64,
}

/// The limiter and its client table.
#[derive(Clone, Debug)]
pub struct Limiter {
    limit: RateLimit,
    capacity: usize,
    clients: HashMap<IpAddr, ClientRecord>,
}

impl Limiter {
    /// A limiter keeping at most `capacity` clients (at least 1).
    pub fn new(limit: RateLimit, capacity: usize) -> Self {
        Limiter {
            limit,
            capacity: capacity.max(1),
            clients: HashMap::new(),
        }
    }

    /// The settings.
    pub fn limit(&self) -> RateLimit {
        self.limit
    }

    /// Judges a request from `from` at `now_s` (monotonic seconds).
    /// `coin` is a fresh random number: it decides leaks and kisses.
    pub fn check(&mut self, from: IpAddr, now_s: f64, coin: u32) -> Verdict {
        let from = from.to_canonical();
        let burst = f64::from(self.limit.burst);
        if !self.clients.contains_key(&from) && self.clients.len() >= self.capacity {
            let oldest = self
                .clients
                .values()
                .min_by(|a, b| a.last_s.total_cmp(&b.last_s))
                .map(|r| r.address);
            if let Some(a) = oldest {
                self.clients.remove(&a);
            }
        }
        let rate = 2f64.powi(-i32::from(self.limit.interval));
        let r = self.clients.entry(from).or_insert(ClientRecord {
            address: from,
            hits: 0,
            drops: 0,
            kisses: 0,
            last_s: now_s,
            tokens: burst,
        });
        let elapsed = (now_s - r.last_s).max(0.0);
        r.tokens = (r.tokens + elapsed * rate).min(burst);
        r.last_s = now_s;
        r.hits += 1;
        if r.tokens >= 1.0 {
            r.tokens -= 1.0;
            return Verdict::Answer;
        }
        // The low bits decide the leak, the next ones the kiss, so the two
        // are independent.
        let leak_mask = (1u32 << self.limit.leak) - 1;
        if coin & leak_mask == 0 {
            return Verdict::Answer;
        }
        r.drops += 1;
        if self.limit.kod > 0 {
            let kod_mask = (1u32 << self.limit.kod) - 1;
            if (coin >> 8) & kod_mask == 0 {
                r.kisses += 1;
                return Verdict::Kiss;
            }
        }
        Verdict::Drop
    }

    /// The clients in the table, most recently heard first.
    pub fn clients(&self) -> Vec<ClientRecord> {
        let mut v: Vec<_> = self.clients.values().copied().collect();
        v.sort_by(|a, b| b.last_s.total_cmp(&a.last_s));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// A coin that never leaks or kisses (every low bit set).
    const NO: u32 = u32::MAX;
    /// A coin that leaks and kisses (every bit clear).
    const YES: u32 = 0;

    #[test]
    fn a_burst_then_one_per_interval() {
        let mut l = Limiter::new(RateLimit::default(), 16);
        let a = ip("192.0.2.1");
        // An iburst start fits: 8 back to back.
        for i in 0..8 {
            assert_eq!(l.check(a, 0.0 + i as f64 * 0.1, NO), Verdict::Answer, "{i}");
        }
        assert_eq!(l.check(a, 0.9, NO), Verdict::Drop);
        // One token back after 8 s.
        assert_eq!(l.check(a, 8.9, NO), Verdict::Answer);
        assert_eq!(l.check(a, 9.0, NO), Verdict::Drop);
        // Steady polling at 8 s or slower never hits the limit.
        let mut t = 100.0;
        for _ in 0..50 {
            assert_eq!(l.check(a, t, NO), Verdict::Answer);
            t += 8.0;
        }
        let r = l.clients()[0];
        assert_eq!((r.hits, r.drops, r.kisses), (61, 2, 0));
    }

    #[test]
    fn past_the_limit_some_requests_leak() {
        let mut l = Limiter::new(RateLimit::default(), 16);
        let a = ip("192.0.2.1");
        for _ in 0..8 {
            l.check(a, 0.0, NO);
        }
        // leak 2: the coin's two low bits zero means answer.
        assert_eq!(l.check(a, 0.0, 0b100), Verdict::Answer);
        assert_eq!(l.check(a, 0.0, 0b101), Verdict::Drop);
        // About one in four over many random coins.
        let mut answered = 0;
        for i in 0..4000u32 {
            let coin = i.wrapping_mul(2_654_435_761);
            if l.check(a, 0.0, coin) == Verdict::Answer {
                answered += 1;
            }
        }
        assert!((900..1100).contains(&answered), "{answered}");
    }

    #[test]
    fn kisses_only_when_asked_for() {
        let a = ip("192.0.2.1");
        let mut off = Limiter::new(RateLimit::default(), 16);
        let mut on = Limiter::new(
            RateLimit {
                kod: 1,
                ..RateLimit::default()
            },
            16,
        );
        for _ in 0..8 {
            off.check(a, 0.0, NO);
            on.check(a, 0.0, NO);
        }
        // A coin that does not leak (bit 0 set) but would kiss.
        let coin = 1;
        assert_eq!(off.check(a, 0.0, coin), Verdict::Drop);
        assert_eq!(on.check(a, 0.0, coin), Verdict::Kiss);
        assert_eq!(on.check(a, 0.0, coin | 1 << 8), Verdict::Drop);
        assert_eq!(
            on.check(a, 0.0, YES),
            Verdict::Answer,
            "the leak comes first"
        );
        assert_eq!(on.clients()[0].kisses, 1);
    }

    #[test]
    fn clients_are_limited_apart_and_v4_mapped_is_one_client() {
        let mut l = Limiter::new(RateLimit::default(), 16);
        for _ in 0..8 {
            l.check(ip("192.0.2.1"), 0.0, NO);
        }
        assert_eq!(l.check(ip("::ffff:192.0.2.1"), 0.0, NO), Verdict::Drop);
        assert_eq!(l.check(ip("192.0.2.2"), 0.0, NO), Verdict::Answer);
        assert_eq!(l.clients().len(), 2);
    }

    #[test]
    fn a_full_table_forgets_the_least_recent() {
        let mut l = Limiter::new(RateLimit::default(), 2);
        l.check(ip("192.0.2.1"), 0.0, NO);
        l.check(ip("192.0.2.2"), 1.0, NO);
        l.check(ip("192.0.2.3"), 2.0, NO);
        let addrs: Vec<_> = l.clients().iter().map(|c| c.address).collect();
        assert_eq!(addrs, [ip("192.0.2.3"), ip("192.0.2.2")]);
    }

    #[test]
    fn ranges() {
        assert!(RateLimit::default().check().is_ok());
        let bad = [
            RateLimit {
                interval: 13,
                ..RateLimit::default()
            },
            RateLimit {
                interval: -20,
                ..RateLimit::default()
            },
            RateLimit {
                burst: 0,
                ..RateLimit::default()
            },
            RateLimit {
                leak: 0,
                ..RateLimit::default()
            },
            RateLimit {
                leak: 5,
                ..RateLimit::default()
            },
            RateLimit {
                kod: 5,
                ..RateLimit::default()
            },
        ];
        for b in bad {
            assert!(b.check().is_err(), "{b:?}");
        }
    }
}
