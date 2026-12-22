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
//! never shrinks as the offer ages.

use std::net::IpAddr;

use crate::access::AllowList;
use crate::packet::{Mac, Mode, Packet, ReferenceId};
use crate::ratelimit::{ClientRecord, Limiter, RateLimit, Verdict};
use crate::server::{self, ServerState};
use crate::time::Timestamp;

/// The longest lease an offer may have, seconds.
pub const MAX_OFFER_S: f64 = 86_400.0;

/// What the clock says of itself, for a while.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Offer {
    /// The state as of `as_of_s`.
    pub state: ServerState,
    /// When it was made, the caller's monotonic seconds.
    pub as_of_s: f64,
    /// Root dispersion added per second since `as_of_s`, s/s: at least the
    /// clock's drift bound (RFC 5905's PHI, 15e-6, when nothing better is
    /// known).
    pub dispersion_rate: f64,
    /// How long it holds, seconds; after that the server is not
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
        if !self.as_of_s.is_finite() {
            return Err("as_of: not a finite time".into());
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

    /// The state to answer with at `now_s`.
    pub fn at(&self, now_s: f64) -> ServerState {
        let age = now_s - self.as_of_s;
        if age.is_nan() || age > self.valid_for_s {
            return ServerState::UNSYNCHRONISED;
        }
        let mut s = self.state;
        s.root_dispersion_s += self.dispersion_rate * age.max(0.0);
        s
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
            stats: Stats::default(),
        }
    }

    /// Takes a new offer (checked; refused offers leave the old one).
    pub fn set_offer(&mut self, offer: Offer) -> Result<(), String> {
        offer.check()?;
        self.offer = Some(offer);
        Ok(())
    }

    /// Withdraws the offer: not synchronised from now.
    pub fn withdraw(&mut self) {
        self.offer = None;
    }

    /// The offer held, if any (it may have run out).
    pub fn offer(&self) -> Option<Offer> {
        self.offer
    }

    /// The state an answer at `now_s` would carry.
    pub fn state_at(&self, now_s: f64) -> ServerState {
        self.offer
            .map_or(ServerState::UNSYNCHRONISED, |o| o.at(now_s))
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
    /// best stamp the caller has, a kernel one if it can) and at `now_s`
    /// on the caller's monotonic clock. `coin` is a fresh random number
    /// for the rate limiter.
    pub fn handle(
        &mut self,
        datagram: &[u8],
        from: IpAddr,
        received: Timestamp,
        now_s: f64,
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
        match self.limiter.check(from, now_s, coin) {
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
        let state = self.state_at(now_s);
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
            as_of_s,
            dispersion_rate: 1e-8,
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
        let Outcome::Answer(a) = s.handle(&bytes, ip("192.0.2.5"), t(0.1), 0.0, NO_LEAK) else {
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
        s.set_offer(locked(100.0)).unwrap();
        let (mut req, bytes) = request(1);
        let Outcome::Answer(mut a) = s.handle(&bytes, ip("192.0.2.5"), t(0.1), 160.0, NO_LEAK)
        else {
            panic!("no answer");
        };
        a.header.transmit = t(0.1);
        let r = req.accept(&a, t(0.2), -20).unwrap();
        assert_eq!(r.stratum, 1);
        // 1 µs plus 60 s at 10 ppb: 1.6 µs, rounded up to 2^-16 s.
        assert!(r.root_dispersion_s >= 1.6e-6, "{}", r.root_dispersion_s);
        assert!((s.state_at(160.0).root_dispersion_s - 1.6e-6).abs() < 1e-12);
        // Never smaller as the offer ages.
        assert!(s.state_at(170.0).root_dispersion_s > s.state_at(160.0).root_dispersion_s);
        // Past 90 s with no new offer: not synchronised.
        assert_eq!(s.state_at(190.0).stratum, 1);
        assert_eq!(s.state_at(190.1), ServerState::UNSYNCHRONISED);
        // A new offer takes over at once.
        s.set_offer(locked(190.5)).unwrap();
        assert_eq!(s.state_at(191.0).stratum, 1);
        s.withdraw();
        assert_eq!(s.state_at(191.0), ServerState::UNSYNCHRONISED);
    }

    #[test]
    fn bad_offers_are_refused_and_the_old_one_kept() {
        let mut s = service();
        s.set_offer(locked(0.0)).unwrap();
        let mut bad = locked(1.0);
        bad.dispersion_rate = -1e-9;
        assert!(s.set_offer(bad).is_err());
        for edit in [
            |o: &mut Offer| o.valid_for_s = 0.0,
            |o: &mut Offer| o.valid_for_s = f64::INFINITY,
            |o: &mut Offer| o.valid_for_s = MAX_OFFER_S + 1.0,
            |o: &mut Offer| o.state.root_dispersion_s = f64::NAN,
            |o: &mut Offer| o.state.root_delay_s = -1.0,
            |o: &mut Offer| o.state.stratum = 0,
            |o: &mut Offer| o.as_of_s = f64::NAN,
        ] {
            let mut o = locked(1.0);
            edit(&mut o);
            assert!(s.set_offer(o).is_err(), "{o:?}");
        }
        assert_eq!(s.offer().unwrap().as_of_s, 0.0);
    }

    #[test]
    fn outsiders_and_non_requests_get_nothing() {
        let mut s = service();
        s.set_offer(locked(0.0)).unwrap();
        let (_, bytes) = request(1);
        assert_eq!(
            s.handle(&bytes, ip("198.51.100.1"), t(0.1), 1.0, NO_LEAK),
            Outcome::Ignore(Ignored::Denied)
        );
        assert_eq!(
            s.handle(&[0x24; 20], ip("192.0.2.5"), t(0.1), 1.0, NO_LEAK),
            Outcome::Ignore(Ignored::Malformed)
        );
        let mut server_packet = Packet::new(Header::new(4, Mode::Server));
        server_packet.header.transmit = t(0.0);
        assert_eq!(
            s.handle(
                &server_packet.encode().unwrap(),
                ip("192.0.2.5"),
                t(0.1),
                1.0,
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
            closed.handle(&bytes, ip("192.0.2.5"), t(0.1), 1.0, NO_LEAK),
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
        s.set_offer(locked(0.0)).unwrap();
        let (_, bytes) = request(1);
        let mut kinds = (0, 0, 0);
        for i in 0..20 {
            // Coins that never leak; every other one kisses.
            let coin = if i % 2 == 0 { 0xFFFF_FEFF } else { NO_LEAK };
            match s.handle(&bytes, ip("192.0.2.5"), t(0.0), 1.0, coin) {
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
        s.set_offer(locked(0.0)).unwrap();
        let (_, p) = Request::new(Timestamp::from_bits(9), t(0.0), 6);
        let mut p = p;
        p.mac = Some(Mac {
            key_id: 5,
            digest: vec![0xAA; 16],
        });
        let Outcome::Answer(a) =
            s.handle(&p.encode().unwrap(), ip("192.0.2.5"), t(0.1), 1.0, NO_LEAK)
        else {
            panic!("no answer");
        };
        assert!(a.mac.unwrap().is_crypto_nak());
        assert_eq!(s.stats().crypto_naks, 1);
    }
}
