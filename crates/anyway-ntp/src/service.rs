// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The server's logic, with no I/O: who is answered, at what rate, with
//! what, and the counts.
//!
//! Per datagram, in this order:
//!
//! 1. a source outside the [`AllowList`] gets nothing, and the datagram is
//!    not even read (RFC 8633 section 5.1);
//! 2. a datagram that does not read, or is not a client request (mode 3),
//!    gets nothing (RFC 5905 Figure 20: only FXMIT answers);
//! 3. the rate limiter ([`crate::ratelimit`]) answers, kisses (RATE) or
//!    drops;
//! 4. the answer comes from the current [`Offer`]: what the clock says of
//!    itself, with its root dispersion grown since the offer was made, or
//!    "not synchronised" once the offer has run out.
//!
//! A request with a MAC gets the crypto-NAK (RFC 5905 section 9.2): this
//! server holds no keys, so every key fails.
//!
//! # The offer is a lease
//!
//! Whoever knows the clock's state (Anyway Clock's `serve`, later the
//! daemon's own source selection) makes an [`Offer`] and makes it again
//! before it runs out. An offer that is not renewed (its maker crashed,
//! hung or stopped) ends by itself, and the server says it is not
//! synchronised. Nothing has to clean up after a failure.
//!
//! Truthful by construction: the root dispersion sent is the offer's
//! plus `dispersion_rate` times the time since it was made, so the maker
//! states a growth rate no smaller than the clock's real drift bound (in
//! holdover, the drift budget's rate), and the bound the client receives
//! never shrinks as the offer ages. A rate below PHI counts as PHI.
//!
//! # An offer belongs to one stretch of clock
//!
//! An offer says something about the system clock as its maker read it.
//! It carries that reading ([`ClockReading`]), and stops holding when the
//! system clock has been stepped since (the wall clock moved against the
//! boot-time clock) or the machine was suspended (the boot-time clock
//! moved against the monotonic one: the clock then ran on something
//! else). A leap second the kernel inserts or deletes is a step of the
//! wall clock too: the server says it is not synchronised (INIT) from the
//! leap until the next offer. The lease runs on the boot-time clock from when the offer was
//! made, so time in suspend, in a queue or in a slow maker counts.

use std::net::IpAddr;

use crate::PHI;
use crate::access::AllowList;
use crate::leap::effective_leap;
use crate::packet::{Mac, Mode, Packet, ReferenceId};
use crate::ratelimit::{ClientRecord, Limiter, RateLimit, Verdict};
use crate::server::{self, ServerState};
use crate::time::Timestamp;

/// The longest lease an offer may have, seconds: a maker that stopped is
/// found out within this.
pub const MAX_OFFER_S: f64 = 90.0;
/// How far the wall clock may move against the boot-time clock before it
/// counts as a step, ns (beside the readings' own uncertainty). Slewing,
/// by frequency or by adjtime(3), does not move it at all on Linux: both
/// clocks run at the same corrected rate (clock_gettime(2)).
pub const STEP_NS: i64 = 10_000;
/// How far the boot-time clock may move against the monotonic one before
/// it counts as a suspend, ns.
pub const SUSPEND_NS: i64 = 1_000_000;

/// The widest reading an offer may carry, ns.
pub const MAX_SPREAD_NS: i64 = 1_000_000;

/// The machine's clocks, read together.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClockReading {
    /// The boot-time clock (it runs on in suspend), s.
    pub boot_s: f64,
    /// The wall clock (UTC, Unix epoch) less the boot-time clock, ns. It
    /// changes only when the wall clock is stepped.
    pub wall_minus_boot_ns: i64,
    /// Time spent suspended since the start: the boot-time clock less the
    /// monotonic one, ns.
    pub suspended_ns: i64,
    /// How far apart in time the clocks were read, ns: the uncertainty of
    /// the two differences.
    pub spread_ns: i64,
}

impl ClockReading {
    /// The wall clock, Unix seconds.
    pub fn unix_s(&self) -> i64 {
        (self.wall_minus_boot_ns as f64 * 1e-9 + self.boot_s).floor() as i64
    }

    /// Why a state of the clock read at `self` says nothing about it at
    /// `now`: a step, a suspend, or a time that runs backwards (another
    /// boot). `None` when it still holds.
    pub fn broken_by(&self, now: &ClockReading) -> Option<&'static str> {
        let slack = self.spread_ns.max(0).saturating_add(now.spread_ns.max(0));
        let moved = |a: i64, b: i64| a.saturating_sub(b).saturating_abs();
        if !(self.boot_s.is_finite() && now.boot_s - self.boot_s >= -(slack as f64 * 1e-9)) {
            Some("made in the future, or before a restart")
        } else if moved(now.suspended_ns, self.suspended_ns) > SUSPEND_NS + slack {
            Some("the machine was suspended since")
        } else if moved(now.wall_minus_boot_ns, self.wall_minus_boot_ns) > STEP_NS + slack {
            Some("the system clock was stepped since")
        } else {
            None
        }
    }
}

/// What the clock says of itself, for a while.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Offer {
    /// The state as of `made`.
    pub state: ServerState,
    /// The clocks when it was made, read by its maker.
    pub made: ClockReading,
    /// Root dispersion added per second since `made`, s/s: at least the
    /// clock's drift bound. Below PHI (15e-6, RFC 5905 section 7.2) it
    /// counts as PHI.
    pub dispersion_rate: f64,
    /// How long it holds from `made`, seconds; after that the server is not
    /// synchronised until a new offer.
    pub valid_for_s: f64,
}

impl Offer {
    /// Checks the figures: finite, not negative, a lease of more than 0 and
    /// at most [`MAX_OFFER_S`].
    pub fn check(&self) -> Result<(), String> {
        let s = &self.state;
        for (name, v) in [
            ("root delay", s.root_delay_s),
            ("root dispersion", s.root_dispersion_s),
            ("dispersion rate", self.dispersion_rate),
        ] {
            if !v.is_finite() || v < 0.0 {
                return Err(format!("{name} {v}: a finite figure, 0 or more"));
            }
        }
        if !self.made.boot_s.is_finite() || self.made.spread_ns < 0 {
            return Err("made: not a reading of the clocks".into());
        }
        // A wide reading would excuse a step.
        if self.made.spread_ns > MAX_SPREAD_NS {
            return Err(format!(
                "made: the clocks were read {} ns apart, at most {MAX_SPREAD_NS}",
                self.made.spread_ns
            ));
        }
        if !(self.valid_for_s > 0.0 && self.valid_for_s <= MAX_OFFER_S) {
            return Err(format!(
                "valid for {} s: more than 0, at most {MAX_OFFER_S}",
                self.valid_for_s
            ));
        }
        if s.stratum == 0 {
            return Err("stratum 0 is a kiss code, not a state".into());
        }
        Ok(())
    }

    /// Why it does not hold at `now`, if it does not.
    pub fn ended(&self, now: &ClockReading) -> Option<&'static str> {
        self.made
            .broken_by(now)
            .or_else(|| (now.boot_s - self.made.boot_s > self.valid_for_s).then_some("it ran out"))
    }

    /// The state to answer with at `now`.
    pub fn at(&self, now: &ClockReading) -> ServerState {
        if self.ended(now).is_some() {
            return ServerState::UNSYNCHRONISED;
        }
        let age = (now.boot_s - self.made.boot_s).max(0.0);
        let mut s = self.state;
        s.root_dispersion_s += self.dispersion_rate.max(PHI) * age;
        // An announced leap second ends with its day (RFC 8633 s3.7).
        s.leap = effective_leap(s.leap, now.unix_s());
        s.or_unsynchronised()
    }
}

/// The server's counts since it started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Datagrams received.
    pub received: u64,
    /// Answers sent (timed answers, crypto-NAKs included).
    pub answered: u64,
    /// Kiss-o'-Death RATE sent.
    pub kissed: u64,
    /// Dropped by the rate limiter.
    pub rate_limited: u64,
    /// From a source outside the allow list.
    pub denied: u64,
    /// Not a readable NTP packet.
    pub malformed: u64,
    /// Readable, but not a client request.
    pub not_requests: u64,
    /// Requests carrying a MAC, answered with the crypto-NAK.
    pub crypto_naks: u64,
    /// Answers given while not synchronised (no offer, or it ran out).
    pub unsynchronised: u64,
}

/// Why nothing is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ignored {
    /// The source is not in the allow list.
    Denied,
    /// Not a readable NTP packet.
    Malformed,
    /// Not a client request.
    NotARequest,
    /// Over the rate limit.
    RateLimited,
}

/// What to send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A timed answer: the caller sets `header.transmit` from a clock
    /// reading taken as late before the send as it can, then encodes it.
    Answer(Packet),
    /// A Kiss-o'-Death: send as it is (it carries no time of this server).
    Kiss(Packet),
    /// Nothing.
    Ignore(Ignored),
}

/// The server.
#[derive(Clone, Debug)]
pub struct Service {
    allow: AllowList,
    limiter: Limiter,
    offer: Option<Offer>,
    /// Offers made before this (boot-time s) are refused: the last
    /// withdrawal or the last offer taken.
    not_before_s: f64,
    stats: Stats,
}

impl Service {
    /// A server answering `allow` within `limit`, keeping at most
    /// `clients` client records. It starts with no offer: not
    /// synchronised.
    pub fn new(allow: AllowList, limit: RateLimit, clients: usize) -> Self {
        Service {
            allow,
            limiter: Limiter::new(limit, clients),
            offer: None,
            not_before_s: f64::NEG_INFINITY,
            stats: Stats::default(),
        }
    }

    /// Takes a new offer at `now` (checked; a refused offer leaves the old
    /// one). One that no longer holds, or was made before the last one
    /// taken or before the last withdrawal, is refused: it was held up on
    /// the way.
    pub fn set_offer(&mut self, offer: Offer, now: &ClockReading) -> Result<(), String> {
        offer.check()?;
        if let Some(why) = offer.ended(now) {
            return Err(format!("an old offer: {why}"));
        }
        if offer.made.boot_s < self.not_before_s {
            return Err("an old offer: made before the last offer or withdrawal".into());
        }
        self.not_before_s = offer.made.boot_s;
        self.offer = Some(offer);
        Ok(())
    }

    /// Withdraws the offer: not synchronised from `now`, and no offer made
    /// before then is taken.
    pub fn withdraw(&mut self, now: &ClockReading) {
        self.offer = None;
        self.not_before_s = now.boot_s;
    }

    /// The offer held, if any (it may have run out).
    pub fn offer(&self) -> Option<Offer> {
        self.offer
    }

    /// The state an answer at `now` would carry.
    pub fn state_at(&self, now: &ClockReading) -> ServerState {
        self.offer
            .map_or(ServerState::UNSYNCHRONISED, |o| o.at(now))
    }

    /// The counts.
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// The clients heard, most recent first.
    pub fn clients(&self) -> Vec<ClientRecord> {
        self.limiter.clients()
    }

    /// Handles one datagram from `from`, received at `received` (T2, the
    /// best stamp the caller has, a kernel one if it can) and at `now`. `coin` is a fresh random number
    /// for the rate limiter.
    pub fn handle(
        &mut self,
        datagram: &[u8],
        from: IpAddr,
        received: Timestamp,
        now: &ClockReading,
        coin: u32,
    ) -> Outcome {
        self.stats.received += 1;
        if !self.allow.allows(from) {
            self.stats.denied += 1;
            return Outcome::Ignore(Ignored::Denied);
        }
        let Ok(request) = Packet::decode(datagram) else {
            self.stats.malformed += 1;
            return Outcome::Ignore(Ignored::Malformed);
        };
        if request.header.mode != Mode::Client {
            self.stats.not_requests += 1;
            return Outcome::Ignore(Ignored::NotARequest);
        }
        match self.limiter.check(from, now.boot_s, coin) {
            Verdict::Drop => {
                self.stats.rate_limited += 1;
                return Outcome::Ignore(Ignored::RateLimited);
            }
            Verdict::Kiss => {
                self.stats.kissed += 1;
                // Mode 3 was checked, so there is a kiss.
                return server::kiss(&request, ReferenceId(*b"RATE"))
                    .map_or(Outcome::Ignore(Ignored::NotARequest), Outcome::Kiss);
            }
            Verdict::Answer => {}
        }
        let state = self.state_at(now);
        if state.stratum >= crate::MAXSTRAT {
            self.stats.unsynchronised += 1;
        }
        let Some(mut answer) = server::reply(&request, received, &state, received) else {
            self.stats.not_requests += 1;
            return Outcome::Ignore(Ignored::NotARequest);
        };
        if request.mac.is_some() {
            self.stats.crypto_naks += 1;
            answer.mac = Some(Mac {
                key_id: 0,
                digest: Vec::new(),
            });
        }
        self.stats.answered += 1;
        Outcome::Answer(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Reject, Request};
    use crate::packet::{Header, Leap};
    use crate::time::Interval;

    const NO_LEAK: u32 = u32::MAX;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn service() -> Service {
        Service::new(
            AllowList::parse(&["192.0.2.0/24"]).unwrap(),
            RateLimit::default(),
            64,
        )
    }

    fn t(s: f64) -> Timestamp {
        Timestamp::from_parts(3_975_000_000, 0).add(Interval::from_seconds(s))
    }

    /// 2026-12-22 at boot; no step, no suspend.
    fn at(boot_s: f64) -> ClockReading {
        ClockReading {
            boot_s,
            wall_minus_boot_ns: 1_797_900_000_000_000_000,
            suspended_ns: 0,
            spread_ns: 100,
        }
    }

    fn locked(as_of_s: f64) -> Offer {
        Offer {
            state: ServerState {
                leap: Leap::None,
                stratum: 1,
                precision: -24,
                root_delay_s: 0.0,
                root_dispersion_s: 1e-6,
                reference_id: ReferenceId(*b"GNSS"),
                reference_time: t(-1.0),
            },
            made: at(as_of_s),
            dispersion_rate: 20e-6,
            valid_for_s: 90.0,
        }
    }

    fn request(nonce: u64) -> (Request, Vec<u8>) {
        let (r, p) = Request::new(Timestamp::from_bits(nonce), t(0.0), 6);
        (r, p.encode().unwrap())
    }

    #[test]
    fn with_no_offer_the_answer_says_not_synchronised() {
        let mut s = service();
        let (mut req, bytes) = request(77);
        let Outcome::Answer(a) = s.handle(&bytes, ip("192.0.2.5"), t(0.1), &at(0.0), NO_LEAK)
        else {
            panic!("no answer");
        };
        assert_eq!(a.header.kiss_code(), Some(ReferenceId(*b"INIT")));
        assert_eq!(a.header.leap, Leap::Unknown);
        assert!(matches!(req.accept(&a, t(0.2), -20), Err(Reject::Kiss(_))));
        assert_eq!(s.stats().unsynchronised, 1);
    }

    #[test]
    fn an_offer_is_served_with_its_dispersion_grown_and_then_runs_out() {
        let mut s = service();
        s.set_offer(locked(100.0), &at(100.0)).unwrap();
        let (mut req, bytes) = request(1);
        let Outcome::Answer(mut a) = s.handle(&bytes, ip("192.0.2.5"), t(0.1), &at(160.0), NO_LEAK)
        else {
            panic!("no answer");
        };
        a.header.transmit = t(0.1);
        let r = req.accept(&a, t(0.2), -20).unwrap();
        assert_eq!(r.stratum, 1);
        // 1 µs plus 60 s at 20 ppm: 1.201 ms, rounded up to 2^-16 s.
        assert!(r.root_dispersion_s >= 1.201e-3, "{}", r.root_dispersion_s);
        assert!((s.state_at(&at(160.0)).root_dispersion_s - 1.201e-3).abs() < 1e-12);
        // Never smaller as the offer ages.
        assert!(
            s.state_at(&at(170.0)).root_dispersion_s > s.state_at(&at(160.0)).root_dispersion_s
        );
        // Past 90 s with no new offer: not synchronised.
        assert_eq!(s.state_at(&at(190.0)).stratum, 1);
        assert_eq!(s.state_at(&at(190.1)), ServerState::UNSYNCHRONISED);
        // A new offer takes over at once.
        s.set_offer(locked(190.5), &at(190.5)).unwrap();
        assert_eq!(s.state_at(&at(191.0)).stratum, 1);
        s.withdraw(&at(191.0));
        assert_eq!(s.state_at(&at(191.0)), ServerState::UNSYNCHRONISED);
    }

    #[test]
    fn bad_offers_are_refused_and_the_old_one_kept() {
        let mut s = service();
        s.set_offer(locked(0.0), &at(0.0)).unwrap();
        let mut bad = locked(1.0);
        bad.dispersion_rate = -1e-9;
        assert!(s.set_offer(bad, &at(1.0)).is_err());
        for edit in [
            |o: &mut Offer| o.valid_for_s = 0.0,
            |o: &mut Offer| o.valid_for_s = f64::INFINITY,
            |o: &mut Offer| o.valid_for_s = MAX_OFFER_S + 1.0,
            |o: &mut Offer| o.state.root_dispersion_s = f64::NAN,
            |o: &mut Offer| o.state.root_delay_s = -1.0,
            |o: &mut Offer| o.state.stratum = 0,
            |o: &mut Offer| o.made.boot_s = f64::NAN,
            |o: &mut Offer| o.made.spread_ns = MAX_SPREAD_NS + 1,
        ] {
            let mut o = locked(1.0);
            edit(&mut o);
            assert!(s.set_offer(o, &at(1.0)).is_err(), "{o:?}");
        }
        assert_eq!(s.offer().unwrap().made.boot_s, 0.0);
    }

    #[test]
    fn a_step_or_a_suspend_ends_an_offer() {
        let mut s = service();
        s.set_offer(locked(100.0), &at(100.0)).unwrap();
        for step_ns in [-3_600_000_000_000, -20_000, 20_000, 1_000_000_000] {
            let mut now = at(101.0);
            now.wall_minus_boot_ns += step_ns;
            assert_eq!(s.state_at(&now), ServerState::UNSYNCHRONISED, "{step_ns}");
        }
        // Ten seconds asleep, well inside the lease.
        let mut now = at(111.0);
        now.suspended_ns = 10_000_000_000;
        assert_eq!(s.state_at(&now), ServerState::UNSYNCHRONISED);
        // The readings' own uncertainty is not a step.
        let mut now = at(101.0);
        now.wall_minus_boot_ns += 500_000;
        now.spread_ns = 500_000;
        assert_eq!(s.state_at(&now).stratum, 1);
        // An offer made before the step does not get in after it.
        let mut now = at(102.0);
        now.wall_minus_boot_ns += 1_000_000;
        assert!(s.set_offer(locked(101.9), &now).is_err());
        let mut fresh = locked(102.0);
        fresh.made = now;
        s.set_offer(fresh, &now).unwrap();
        assert_eq!(s.state_at(&now).stratum, 1);
    }

    #[test]
    fn an_offer_ages_from_when_it_was_made() {
        let mut s = service();
        // Held up 80 s on the way: 10 s left, and 80 s of dispersion.
        s.set_offer(locked(100.0), &at(180.0)).unwrap();
        assert!(s.state_at(&at(180.0)).root_dispersion_s > 80.0 * PHI);
        assert_eq!(s.state_at(&at(190.1)), ServerState::UNSYNCHRONISED);
        // Held up past its lease, from the future, or out of order.
        assert!(s.set_offer(locked(200.0), &at(290.1)).is_err());
        assert!(s.set_offer(locked(200.0), &at(199.0)).is_err());
        s.set_offer(locked(210.0), &at(211.0)).unwrap();
        assert!(s.set_offer(locked(205.0), &at(212.0)).is_err());
        // One sent before a withdrawal and read after it.
        s.withdraw(&at(213.0));
        assert!(s.set_offer(locked(212.5), &at(214.0)).is_err());
        assert_eq!(s.state_at(&at(214.0)), ServerState::UNSYNCHRONISED);
        s.set_offer(locked(214.0), &at(214.0)).unwrap();
    }

    #[test]
    fn a_rate_below_phi_counts_as_phi() {
        let mut o = locked(0.0);
        o.dispersion_rate = 0.0;
        let grown = o.at(&at(60.0)).root_dispersion_s - o.state.root_dispersion_s;
        assert!((grown - 60.0 * PHI).abs() < 1e-12, "{grown}");
    }

    #[test]
    fn a_leap_second_is_not_announced_past_its_month() {
        // 2026-12-31 23:59:30 at boot 0.
        let made = |boot_s| ClockReading {
            wall_minus_boot_ns: 1_798_761_570_000_000_000,
            ..at(boot_s)
        };
        let mut o = locked(0.0);
        o.made = made(0.0);
        o.state.leap = Leap::Insert;
        assert_eq!(o.at(&made(29.0)).leap, Leap::Insert);
        // No second was inserted (or the offer is held past it).
        assert_eq!(o.at(&made(31.0)).leap, Leap::None);
        assert_eq!(o.at(&made(31.0)).stratum, 1);
    }

    #[test]
    fn outsiders_and_non_requests_get_nothing() {
        let mut s = service();
        s.set_offer(locked(0.0), &at(0.0)).unwrap();
        let (_, bytes) = request(1);
        assert_eq!(
            s.handle(&bytes, ip("198.51.100.1"), t(0.1), &at(1.0), NO_LEAK),
            Outcome::Ignore(Ignored::Denied)
        );
        assert_eq!(
            s.handle(&[0x24; 20], ip("192.0.2.5"), t(0.1), &at(1.0), NO_LEAK),
            Outcome::Ignore(Ignored::Malformed)
        );
        let mut server_packet = Packet::new(Header::new(4, Mode::Server));
        server_packet.header.transmit = t(0.0);
        assert_eq!(
            s.handle(
                &server_packet.encode().unwrap(),
                ip("192.0.2.5"),
                t(0.1),
                &at(1.0),
                NO_LEAK
            ),
            Outcome::Ignore(Ignored::NotARequest)
        );
        let st = s.stats();
        assert_eq!(
            (
                st.received,
                st.denied,
                st.malformed,
                st.not_requests,
                st.answered
            ),
            (3, 1, 1, 1, 0)
        );
        // Nobody allowed: nobody answered.
        let mut closed = Service::new(AllowList::default(), RateLimit::default(), 4);
        assert_eq!(
            closed.handle(&bytes, ip("192.0.2.5"), t(0.1), &at(1.0), NO_LEAK),
            Outcome::Ignore(Ignored::Denied)
        );
    }

    #[test]
    fn a_flood_is_limited_and_kissed_when_asked() {
        let mut s = Service::new(
            AllowList::parse(&["192.0.2.0/24"]).unwrap(),
            RateLimit {
                kod: 1,
                ..RateLimit::default()
            },
            64,
        );
        s.set_offer(locked(0.0), &at(0.0)).unwrap();
        let (_, bytes) = request(1);
        let mut kinds = (0, 0, 0);
        for i in 0..20 {
            // Coins that never leak; every other one kisses.
            let coin = if i % 2 == 0 { 0xFFFF_FEFF } else { NO_LEAK };
            match s.handle(&bytes, ip("192.0.2.5"), t(0.0), &at(1.0), coin) {
                Outcome::Answer(_) => kinds.0 += 1,
                Outcome::Kiss(k) => {
                    assert_eq!(k.header.kiss_code(), Some(ReferenceId(*b"RATE")));
                    kinds.1 += 1
                }
                Outcome::Ignore(Ignored::RateLimited) => kinds.2 += 1,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(kinds, (8, 6, 6));
        let st = s.stats();
        assert_eq!((st.answered, st.kissed, st.rate_limited), (8, 6, 6));
        let c = s.clients();
        assert_eq!((c[0].hits, c[0].drops, c[0].kisses), (20, 12, 6));
    }

    #[test]
    fn a_request_with_a_mac_gets_the_crypto_nak() {
        let mut s = service();
        s.set_offer(locked(0.0), &at(0.0)).unwrap();
        let (_, p) = Request::new(Timestamp::from_bits(9), t(0.0), 6);
        let mut p = p;
        p.mac = Some(Mac {
            key_id: 5,
            digest: vec![0xAA; 16],
        });
        let Outcome::Answer(a) = s.handle(
            &p.encode().unwrap(),
            ip("192.0.2.5"),
            t(0.1),
            &at(1.0),
            NO_LEAK,
        ) else {
            panic!("no answer");
        };
        assert!(a.mac.unwrap().is_crypto_nak());
        assert_eq!(s.stats().crypto_naks, 1);
    }
}
