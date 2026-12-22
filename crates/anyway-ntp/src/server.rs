// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The stateless answer to a client request (RFC 5905 section 9.2, FXMIT;
//! the reply of section 14, Figure 31), and the Kiss-o'-Death answer
//! (section 7.4). No I/O; the access control and the rate limit in front
//! of these are [`crate::service`]'s.
//!
//! Extension fields of a request are never copied into the answer (RFC
//! 7822 section 4).

use crate::packet::{Header, Leap, Mode, Packet, ReferenceId};
use crate::time::{Short, Timestamp};
use crate::{MAXDISP, MAXSTRAT, VERSION};

/// What the server says about its own clock in every answer (the system
/// variables of RFC 5905 section 11.1 that go into Figure 31).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ServerState {
    /// The leap indicator: [`Leap::Unknown`] when not synchronised.
    pub leap: Leap,
    /// The stratum: 1 on a reference clock, one more than the source's
    /// otherwise; 16 or more when not synchronised (sent as 0, section
    /// 7.3, with the reference ID as a kiss code).
    pub stratum: u8,
    /// The server's precision exponent, log2 s.
    pub precision: i8,
    /// The total round-trip delay to the primary reference, seconds.
    pub root_delay_s: f64,
    /// The total dispersion to the primary reference, seconds, at the time
    /// of the answer (the caller adds the growth since its last update).
    pub root_dispersion_s: f64,
    /// The reference ID.
    pub reference_id: ReferenceId,
    /// When the clock was last set or corrected.
    pub reference_time: Timestamp,
}

impl ServerState {
    /// Not synchronised: leap indicator 3, stratum 16 (sent as 0) and the
    /// kiss code INIT ("not yet synchronised", RFC 5905 Figure 13), no
    /// reference time. Clients drop such an answer.
    pub const UNSYNCHRONISED: ServerState = ServerState {
        leap: Leap::Unknown,
        stratum: MAXSTRAT,
        precision: -20,
        root_delay_s: 0.0,
        root_dispersion_s: 0.0,
        reference_id: ReferenceId(*b"INIT"),
        reference_time: Timestamp::ZERO,
    };

    /// This state, or [`ServerState::UNSYNCHRONISED`] (its precision kept)
    /// when it is not one to be synchronised to: a stratum of 0 or of
    /// MAXSTRAT or more, an unknown leap indicator, or a root distance
    /// (half the root delay plus the root dispersion) of MAXDISP or more
    /// (RFC 5905 sections 7.2 and 7.3) or not a number. So "not
    /// synchronised" goes out in one form only, never as a good leap
    /// indicator and reference ID beside stratum 0.
    pub fn or_unsynchronised(self) -> ServerState {
        let distance = self.root_delay_s / 2.0 + self.root_dispersion_s;
        let good = (1..MAXSTRAT).contains(&self.stratum)
            && self.leap != Leap::Unknown
            && distance < MAXDISP;
        if good {
            self
        } else {
            ServerState {
                precision: self.precision,
                ..ServerState::UNSYNCHRONISED
            }
        }
    }
}

/// The answer to `request`, which arrived at `received` (T2, the server's
/// clock), to leave at `transmit` (T3). `None` unless the request is a
/// client request (mode 3). The version is the request's (Figure 31), so
/// an NTPv3 client gets a v3 answer. The state goes through
/// [`ServerState::or_unsynchronised`].
pub fn reply(
    request: &Packet,
    received: Timestamp,
    state: &ServerState,
    transmit: Timestamp,
) -> Option<Packet> {
    let r = &request.header;
    if r.mode != Mode::Client {
        return None;
    }
    let state = state.or_unsynchronised();
    let mut h = Header::new(r.version, Mode::Server);
    h.leap = state.leap;
    h.stratum = if state.stratum >= MAXSTRAT {
        0
    } else {
        state.stratum
    };
    h.poll = r.poll;
    h.precision = state.precision;
    h.root_delay = Short::from_seconds_up(state.root_delay_s);
    h.root_dispersion = Short::from_seconds_up(state.root_dispersion_s);
    h.reference_id = state.reference_id;
    h.reference_time = state.reference_time;
    h.origin = r.transmit;
    h.receive = received;
    h.transmit = transmit;
    Some(Packet::new(h))
}

/// A Kiss-o'-Death answer to `request` with `code` (RATE, DENY, RSTR...).
/// `None` unless the request is a client request. Its receive and
/// transmit timestamps are undefined (section 7.4) and carry no reading of
/// this server's clock: both are the request's own transmit timestamp.
pub fn kiss(request: &Packet, code: ReferenceId) -> Option<Packet> {
    let r = &request.header;
    if r.mode != Mode::Client {
        return None;
    }
    let mut h = Header::new(r.version.min(VERSION), Mode::Server);
    h.leap = Leap::Unknown;
    h.stratum = 0;
    h.poll = r.poll;
    h.reference_id = code;
    h.origin = r.transmit;
    h.receive = r.transmit;
    h.transmit = r.transmit;
    Some(Packet::new(h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::ExtensionField;

    fn request(version: u8) -> Packet {
        let mut h = Header::new(version, Mode::Client);
        h.poll = 7;
        h.transmit = Timestamp::from_bits(0xABCD_EF01_2345_6789);
        Packet::new(h)
    }

    fn state() -> ServerState {
        ServerState {
            leap: Leap::Insert,
            stratum: 1,
            precision: -24,
            root_delay_s: 0.0,
            root_dispersion_s: 0.000_015,
            reference_id: ReferenceId::from_ascii("GNSS").unwrap(),
            reference_time: Timestamp::from_parts(3_975_000_000, 0),
        }
    }

    #[test]
    fn the_answer_follows_figure_31() {
        let rx = Timestamp::from_parts(3_975_000_010, 1);
        let tx = Timestamp::from_parts(3_975_000_010, 2);
        let mut req = request(4);
        req.extensions.push(ExtensionField {
            field_type: 0xF000,
            body: vec![0; 24],
        });
        let a = reply(&req, rx, &state(), tx).unwrap();
        let h = a.header;
        assert_eq!((h.leap, h.version, h.mode), (Leap::Insert, 4, Mode::Server));
        assert_eq!((h.stratum, h.poll, h.precision), (1, 7, -24));
        assert_eq!(h.root_delay, Short(0));
        // 15 µs rounds up to one unit of 2^-16 s.
        assert_eq!(h.root_dispersion, Short(1));
        assert_eq!(h.reference_id.ascii(), Some("GNSS"));
        assert_eq!(h.origin, req.header.transmit);
        assert_eq!((h.receive, h.transmit), (rx, tx));
        assert!(a.extensions.is_empty(), "request fields are not echoed");
        assert!(a.mac.is_none());
    }

    #[test]
    fn an_old_client_gets_its_own_version() {
        let a = reply(&request(3), Timestamp::ZERO, &state(), Timestamp::ZERO).unwrap();
        assert_eq!(a.header.version, 3);
    }

    #[test]
    fn only_client_requests_are_answered() {
        for mode in [
            Mode::Server,
            Mode::SymmetricActive,
            Mode::Broadcast,
            Mode::Reserved,
        ] {
            let mut req = request(4);
            req.header.mode = mode;
            assert!(reply(&req, Timestamp::ZERO, &state(), Timestamp::ZERO).is_none());
            assert!(kiss(&req, ReferenceId(*b"RATE")).is_none());
        }
    }

    #[test]
    fn unsynchronised_goes_out_as_stratum_0_init() {
        let a = reply(
            &request(4),
            Timestamp::from_bits(1),
            &ServerState::UNSYNCHRONISED,
            Timestamp::from_bits(2),
        )
        .unwrap();
        assert_eq!(a.header.leap, Leap::Unknown);
        assert_eq!(a.header.stratum, 0);
        assert_eq!(a.header.kiss_code().unwrap().ascii(), Some("INIT"));
    }

    #[test]
    fn every_unusable_state_goes_out_as_init() {
        for edit in [
            |s: &mut ServerState| s.stratum = 16,
            |s: &mut ServerState| s.stratum = 255,
            |s: &mut ServerState| s.stratum = 0,
            |s: &mut ServerState| s.leap = Leap::Unknown,
            |s: &mut ServerState| s.root_dispersion_s = 16.0,
            |s: &mut ServerState| s.root_delay_s = 40.0,
            |s: &mut ServerState| s.root_dispersion_s = f64::NAN,
        ] {
            let mut s = state();
            edit(&mut s);
            let h = reply(&request(4), Timestamp::ZERO, &s, Timestamp::ZERO)
                .unwrap()
                .header;
            assert_eq!((h.leap, h.stratum), (Leap::Unknown, 0), "{s:?}");
            assert_eq!(h.reference_id, ReferenceId(*b"INIT"));
            assert!(h.reference_time.is_zero());
        }
    }

    #[test]
    fn a_kiss_carries_no_server_time() {
        let req = request(4);
        let k = kiss(&req, ReferenceId::from_ascii("RATE").unwrap()).unwrap();
        let h = k.header;
        assert_eq!(
            (h.stratum, h.leap, h.mode),
            (0, Leap::Unknown, Mode::Server)
        );
        assert_eq!(h.kiss_code().unwrap().ascii(), Some("RATE"));
        assert_eq!(h.origin, req.header.transmit);
        assert_eq!(h.receive, req.header.transmit);
        assert_eq!(h.transmit, req.header.transmit);
        assert!(h.reference_time.is_zero());
    }
}
