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
//! Leaked answers and kisses take none. An IPv4 client on a dual-stack
//! socket is folded to its IPv4 address; an IPv6 client is its /64, since
//! one host can send from any address in it.
//!
//! Not done: chrony's documentation also describes pausing the limit for
//! a client that polls faster when it gets no answer; that behaviour is
//! not specified closely enough there to copy, and is left out.
//!
//! The table of clients is bounded ([`Limiter::new`]'s `capacity`). When
//! full, a new client takes the place of the one heard least recently,
//! and its bucket as it stands: a flood of made-up addresses gets no more
//! than the table's buckets give, not a fresh burst each. Every request
//! costs the same, whatever the table holds (a hash lookup and a move to
//! the front of a linked list). The same table gives the per-client counts `clients` reports.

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
    /// The address last heard (an IPv6 record covers its /64).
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

/// No neighbour in the list.
const NIL: usize = usize::MAX;

/// A record in the table, linked in the order last heard.
#[derive(Clone, Copy, Debug)]
struct Slot {
    key: IpAddr,
    record: ClientRecord,
    newer: usize,
    older: usize,
}

/// The limiter and its client table.
#[derive(Clone, Debug)]
pub struct Limiter {
    limit: RateLimit,
    capacity: usize,
    index: HashMap<IpAddr, usize>,
    slots: Vec<Slot>,
    newest: usize,
    oldest: usize,
}

/// What counts as one client: an IPv4 address, or an IPv6 /64.
fn key_of(from: IpAddr) -> IpAddr {
    match from {
        IpAddr::V4(_) => from,
        IpAddr::V6(a) => IpAddr::V6((u128::from(a) & !u128::from(u64::MAX)).into()),
    }
}

impl Limiter {
    /// A limiter keeping at most `capacity` clients (at least 1).
    pub fn new(limit: RateLimit, capacity: usize) -> Self {
        Limiter {
            limit,
            capacity: capacity.max(1),
            index: HashMap::new(),
            slots: Vec::new(),
            newest: NIL,
            oldest: NIL,
        }
    }

    /// The settings.
    pub fn limit(&self) -> RateLimit {
        self.limit
    }

    fn unlink(&mut self, i: usize) {
        let Slot { newer, older, .. } = self.slots[i];
        match newer {
            NIL => self.newest = older,
            n => self.slots[n].older = older,
        }
        match older {
            NIL => self.oldest = newer,
            o => self.slots[o].newer = newer,
        }
    }

    fn link_newest(&mut self, i: usize) {
        self.slots[i].newer = NIL;
        self.slots[i].older = self.newest;
        match self.newest {
            NIL => self.oldest = i,
            n => self.slots[n].newer = i,
        }
        self.newest = i;
    }

    /// The slot of `from`'s record, moved to the front of the list; made if
    /// there is none, in place of the oldest when the table is full.
    fn slot(&mut self, from: IpAddr, now_s: f64, burst: f64) -> usize {
        let key = key_of(from);
        let fresh = ClientRecord {
            address: from,
            hits: 0,
            drops: 0,
            kisses: 0,
            last_s: now_s,
            tokens: burst,
        };
        let i = if let Some(&i) = self.index.get(&key) {
            self.unlink(i);
            i
        } else if self.slots.len() < self.capacity {
            self.slots.push(Slot {
                key,
                record: fresh,
                newer: NIL,
                older: NIL,
            });
            self.index.insert(key, self.slots.len() - 1);
            self.slots.len() - 1
        } else {
            let i = self.oldest;
            self.unlink(i);
            self.index.remove(&self.slots[i].key);
            self.index.insert(key, i);
            // The bucket, and when it was last filled, stay.
            let ClientRecord { tokens, last_s, .. } = self.slots[i].record;
            self.slots[i].key = key;
            self.slots[i].record = ClientRecord {
                tokens,
                last_s,
                ..fresh
            };
            i
        };
        self.link_newest(i);
        i
    }

    /// Judges a request from `from` at `now_s` (monotonic seconds).
    /// `coin` is a fresh random number: it decides leaks and kisses.
    pub fn check(&mut self, from: IpAddr, now_s: f64, coin: u32) -> Verdict {
        let from = from.to_canonical();
        let burst = f64::from(self.limit.burst);
        let i = self.slot(from, now_s, burst);
        let r = &mut self.slots[i].record;
        r.address = from;
        let rate = 2f64.powi(-i32::from(self.limit.interval));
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
        let mut v = Vec::with_capacity(self.slots.len());
        let mut i = self.newest;
        while i != NIL {
            v.push(self.slots[i].record);
            i = self.slots[i].older;
        }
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
    fn eviction_does_not_refill_a_bucket() {
        let mut l = Limiter::new(RateLimit::default(), 2);
        let answers = |l: &mut Limiter| {
            // Three addresses in turn through a table of two, no time
            // passing: each new one takes the place of another.
            (0..300)
                .filter(|i| {
                    l.check(ip(&format!("192.0.2.{}", i % 3 + 1)), 0.0, NO) == Verdict::Answer
                })
                .count()
        };
        // Two buckets of eight in all, however many addresses.
        assert_eq!(answers(&mut l), 16);
    }

    #[test]
    fn one_ipv6_client_is_a_64() {
        let mut l = Limiter::new(RateLimit::default(), 16);
        for i in 0..8 {
            l.check(ip(&format!("2001:db8::{i}")), 0.0, NO);
        }
        assert_eq!(l.check(ip("2001:db8::ffff"), 0.0, NO), Verdict::Drop);
        assert_eq!(l.check(ip("2001:db8:0:1::1"), 0.0, NO), Verdict::Answer);
        assert_eq!(l.clients().len(), 2);
    }

    #[test]
    fn a_new_address_costs_the_same_in_a_full_table() {
        let mut l = Limiter::new(RateLimit::default(), 200_000);
        for i in 0..200_000u32 {
            l.check(IpAddr::V4((0x0A00_0000 + i).into()), 0.0, NO);
        }
        let t = std::time::Instant::now();
        for i in 0..20_000u32 {
            l.check(IpAddr::V4((0x0B00_0000 + i).into()), 1.0, NO);
        }
        // A scan of the table for each would be 4e9 steps.
        assert!(t.elapsed().as_secs_f64() < 5.0, "{:?}", t.elapsed());
        assert_eq!(l.clients().len(), 200_000);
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
