// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! One client request and the checks on its answer, with no I/O.
//!
//! The request's transmit timestamp is a random number, not a clock
//! reading: the server only copies it back as the origin timestamp
//! (section 8: a stateless server copies T3 of the request), so the client
//! keeps the real T1 to itself. Nothing in the request then tells anyone
//! the client's time, and an off-path forger must guess 64 random bits to
//! pass the bogus check. Every other field of the request is zero but the
//! version, the mode and the poll.
//!
//! An answer is taken only once ([`Request::accept`]): section 8 sets the
//! xmt state variable to zero after a successful bogus check, so a replay
//! of the same answer is refused as a duplicate.
//!
//! The checks, in order (RFC 5905 section 8 and Figure 22):
//!
//! 1. mode 4 (a server's answer);
//! 2. the origin timestamp is the request's (otherwise bogus);
//! 3. not already answered (otherwise a duplicate);
//! 4. a stratum of 0 is a Kiss-o'-Death: its code goes back to the caller,
//!    who MUST stop for DENY and RSTR and slow down for RATE (section 7.4);
//! 5. leap indicator 3 or stratum 16 or more: the server is not
//!    synchronised (test 6);
//! 6. bad header data (test 7): no receive or transmit time, a reference
//!    time (when not zero) after the transmit time, or a root distance (half the root
//!    delay plus the root dispersion) of MAXDISP or more.

use std::fmt;

use crate::onwire::{Measurement, Timestamps};
use crate::packet::{Header, Leap, Mode, Packet, ReferenceId};
use crate::time::Timestamp;
use crate::{MAXDISP, MAXSTRAT, VERSION};

/// An outstanding request: what the client must keep to judge the answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    nonce: Timestamp,
    sent: Timestamp,
    answered: bool,
}

/// A checked answer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Response {
    /// Offset, delay and dispersion of this exchange.
    pub measurement: Measurement,
    /// The four timestamps it came from (T1 and T4 on the client's clock).
    pub timestamps: Timestamps,
    /// The server's leap indicator.
    pub leap: Leap,
    /// Its stratum (1 to 15).
    pub stratum: u8,
    /// Its version.
    pub version: u8,
    /// The poll exponent it gave.
    pub poll: i8,
    /// Its precision exponent.
    pub precision: i8,
    /// Its root delay, seconds.
    pub root_delay_s: f64,
    /// Its root dispersion, seconds.
    pub root_dispersion_s: f64,
    /// Its reference ID.
    pub reference_id: ReferenceId,
    /// When its clock was last set or corrected.
    pub reference_time: Timestamp,
}

impl Response {
    /// The root distance through this server at the time of the
    /// measurement, seconds: half the total delay to the primary
    /// reference plus the total dispersion (RFC 5905 section 11.2's
    /// lambda, before the time since the measurement and the jitter are
    /// added, which needs the clock filter of section 10).
    pub fn root_distance_s(&self) -> f64 {
        (self.root_delay_s + self.measurement.delay_s) / 2.0
            + self.root_dispersion_s
            + self.measurement.dispersion_s
    }
}

/// Why an answer was not taken.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reject {
    /// Not mode 4.
    NotAServer(Mode),
    /// The origin timestamp is not the request's: not an answer to it.
    Bogus,
    /// The request was answered already.
    Duplicate,
    /// A Kiss-o'-Death, with its code.
    Kiss(ReferenceId),
    /// The server says it is not synchronised (leap indicator 3, or
    /// stratum 16 or more).
    Unsynchronised,
    /// The receive or transmit timestamp is zero.
    NoTimestamps,
    /// The reference time is after the transmit time.
    ReferenceInFuture,
    /// Half the root delay plus the root dispersion, seconds, is MAXDISP or
    /// more.
    RootDistance(f64),
}

impl Reject {
    /// True when the caller should keep waiting for another answer (the
    /// packet was not a valid answer to this request at all).
    pub fn keep_waiting(&self) -> bool {
        matches!(
            self,
            Reject::NotAServer(_) | Reject::Bogus | Reject::Duplicate
        )
    }
}

impl fmt::Display for Reject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reject::NotAServer(m) => write!(f, "mode {}, not a server's answer", m.to_bits()),
            Reject::Bogus => f.write_str("bogus: not an answer to this request"),
            Reject::Duplicate => f.write_str("duplicate answer"),
            Reject::Kiss(code) => write!(f, "kiss-o'-death {code}"),
            Reject::Unsynchronised => f.write_str("the server is not synchronised"),
            Reject::NoTimestamps => f.write_str("no receive or transmit timestamp"),
            Reject::ReferenceInFuture => f.write_str("reference time after transmit time"),
            Reject::RootDistance(d) => write!(f, "root distance {d:.3} s is too large"),
        }
    }
}

impl std::error::Error for Reject {}

impl Request {
    /// A request. `nonce` must be random and never zero (it goes out as the
    /// transmit timestamp); `sent` is T1, read from the clock as close to
    /// the send as the caller can; `poll` the client's poll exponent.
    /// Returns the request to keep and the packet to send.
    pub fn new(nonce: Timestamp, sent: Timestamp, poll: i8) -> (Request, Packet) {
        let mut h = Header::new(VERSION, Mode::Client);
        h.poll = poll;
        h.transmit = nonce;
        (
            Request {
                nonce,
                sent,
                answered: false,
            },
            Packet::new(h),
        )
    }

    /// T1 as the client's clock read it.
    pub fn sent(&self) -> Timestamp {
        self.sent
    }

    /// Moves T1 to a better reading of the send time (a kernel transmit
    /// timestamp that arrives after the send).
    pub fn set_sent(&mut self, sent: Timestamp) {
        self.sent = sent;
    }

    /// Checks an answer that arrived at `received` (T4, client's clock).
    /// `client_precision` is the client's precision exponent.
    pub fn accept(
        &mut self,
        answer: &Packet,
        received: Timestamp,
        client_precision: i8,
    ) -> Result<Response, Reject> {
        let h = &answer.header;
        if h.mode != Mode::Server {
            return Err(Reject::NotAServer(h.mode));
        }
        if h.origin != self.nonce {
            return Err(Reject::Bogus);
        }
        if self.answered {
            return Err(Reject::Duplicate);
        }
        self.answered = true;
        if let Some(code) = h.kiss_code() {
            return Err(Reject::Kiss(code));
        }
        if h.leap == Leap::Unknown || h.stratum >= MAXSTRAT {
            return Err(Reject::Unsynchronised);
        }
        if h.receive.is_zero() || h.transmit.is_zero() {
            return Err(Reject::NoTimestamps);
        }
        // A zero reference time is not stated (section 6); compared as
        // twos-complement it would be 126 years back and read as the future.
        if !h.reference_time.is_zero() && h.transmit.since(h.reference_time).0 < 0 {
            return Err(Reject::ReferenceInFuture);
        }
        let root_delay_s = h.root_delay.to_seconds();
        let root_dispersion_s = h.root_dispersion.to_seconds();
        let header_distance = root_delay_s / 2.0 + root_dispersion_s;
        if header_distance >= MAXDISP {
            return Err(Reject::RootDistance(header_distance));
        }
        let timestamps = Timestamps {
            t1: self.sent,
            t2: h.receive,
            t3: h.transmit,
            t4: received,
        };
        Ok(Response {
            measurement: timestamps.measure(h.precision, client_precision),
            timestamps,
            leap: h.leap,
            stratum: h.stratum,
            version: h.version,
            poll: h.poll,
            precision: h.precision,
            root_delay_s,
            root_dispersion_s,
            reference_id: h.reference_id,
            reference_time: h.reference_time,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{self, ServerState};
    use crate::time::{Interval, Short};

    const NONCE: Timestamp = Timestamp::from_bits(0x5EED_5EED_1234_5678);

    fn t(s: f64) -> Timestamp {
        Timestamp::from_parts(3_975_000_000, 0).add(Interval::from_seconds(s))
    }

    fn state() -> ServerState {
        ServerState {
            leap: Leap::None,
            stratum: 1,
            precision: -20,
            root_delay_s: 0.0,
            root_dispersion_s: 0.000_1,
            reference_id: ReferenceId::from_ascii("GNSS").unwrap(),
            reference_time: t(-10.0),
        }
    }

    #[test]
    fn the_request_carries_no_clock_reading() {
        let (req, p) = Request::new(NONCE, t(0.0), 6);
        let h = p.header;
        assert_eq!((h.version, h.mode, h.poll), (4, Mode::Client, 6));
        assert_eq!(h.transmit, NONCE);
        assert_eq!(h.leap, Leap::None);
        assert!(h.origin.is_zero() && h.receive.is_zero() && h.reference_time.is_zero());
        assert_eq!(
            (h.stratum, h.precision, h.root_delay, h.root_dispersion),
            (0, 0, Short(0), Short(0))
        );
        assert_eq!(req.sent(), t(0.0));
        assert_eq!(p.encode().unwrap().len(), 48);
    }

    #[test]
    fn a_good_answer_is_measured_from_the_real_t1() {
        let (mut req, p) = Request::new(NONCE, t(0.0), 6);
        // Server 2 s ahead, 5 ms each way.
        let answer = server::reply(&p, t(2.005), &state(), t(2.006)).unwrap();
        let r = req.accept(&answer, t(0.011), -20).unwrap();
        assert!((r.measurement.offset_s - 2.0).abs() < 1e-9, "{r:?}");
        assert!((r.measurement.delay_s - 0.010).abs() < 1e-9);
        assert_eq!(r.stratum, 1);
        assert_eq!(r.reference_id.ascii(), Some("GNSS"));
        assert!(r.root_distance_s() > 0.005 + 0.000_1);
        assert!(r.root_distance_s() < 0.006);
        // The same answer again is a duplicate.
        assert_eq!(req.accept(&answer, t(0.012), -20), Err(Reject::Duplicate));
    }

    #[test]
    fn a_forged_or_wrong_answer_is_refused_and_waited_past() {
        let (mut req, p) = Request::new(NONCE, t(0.0), 6);
        let mut answer = server::reply(&p, t(0.1), &state(), t(0.1)).unwrap();
        answer.header.origin = Timestamp::from_bits(NONCE.to_bits() ^ 1);
        let e = req.accept(&answer, t(0.2), -20).unwrap_err();
        assert_eq!(e, Reject::Bogus);
        assert!(e.keep_waiting());
        answer.header.origin = NONCE;
        answer.header.mode = Mode::Broadcast;
        assert_eq!(
            req.accept(&answer, t(0.2), -20),
            Err(Reject::NotAServer(Mode::Broadcast))
        );
        // The real one still gets through after both.
        answer.header.mode = Mode::Server;
        assert!(req.accept(&answer, t(0.2), -20).is_ok());
    }

    #[test]
    fn a_kiss_of_death_is_handed_back() {
        let (mut req, p) = Request::new(NONCE, t(0.0), 6);
        let kod = server::kiss(&p, ReferenceId::from_ascii("RATE").unwrap()).unwrap();
        let e = req.accept(&kod, t(0.2), -20).unwrap_err();
        assert_eq!(e, Reject::Kiss(ReferenceId(*b"RATE")));
        assert!(!e.keep_waiting());
    }

    #[test]
    fn an_unsynchronised_server_is_refused() {
        for (leap, stratum) in [(Leap::Unknown, 2), (Leap::None, 16), (Leap::None, 200)] {
            let (mut req, p) = Request::new(NONCE, t(0.0), 6);
            let mut answer = server::reply(&p, t(0.1), &state(), t(0.1)).unwrap();
            answer.header.leap = leap;
            answer.header.stratum = stratum;
            assert_eq!(
                req.accept(&answer, t(0.2), -20),
                Err(Reject::Unsynchronised)
            );
        }
    }

    #[test]
    fn bad_header_data_is_refused() {
        let check = |edit: &dyn Fn(&mut Header), want: &dyn Fn(Reject) -> bool| {
            let (mut req, p) = Request::new(NONCE, t(0.0), 6);
            let mut answer = server::reply(&p, t(0.1), &state(), t(0.1)).unwrap();
            edit(&mut answer.header);
            let e = req.accept(&answer, t(0.2), -20).unwrap_err();
            assert!(want(e), "{e:?}");
        };
        check(&|h| h.receive = Timestamp::ZERO, &|e| {
            e == Reject::NoTimestamps
        });
        check(&|h| h.transmit = Timestamp::ZERO, &|e| {
            e == Reject::NoTimestamps
        });
        check(&|h| h.reference_time = t(5.0), &|e| {
            e == Reject::ReferenceInFuture
        });
        // No reference time stated is not "in the future".
        let (mut req, p) = Request::new(NONCE, t(0.0), 6);
        let mut answer = server::reply(&p, t(0.1), &state(), t(0.1)).unwrap();
        answer.header.reference_time = Timestamp::ZERO;
        assert!(req.accept(&answer, t(0.2), -20).is_ok());
        check(
            &|h| h.root_dispersion = Short::from_seconds_up(16.0),
            &|e| matches!(e, Reject::RootDistance(d) if d >= 16.0),
        );
        check(&|h| h.root_delay = Short::from_seconds_up(32.0), &|e| {
            matches!(e, Reject::RootDistance(_))
        });
    }
}
