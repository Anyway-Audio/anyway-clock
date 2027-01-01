// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! NTPv4, written from the RFCs alone (clean room: no code of chrony,
//! ntpd or ntpd-rs was read). The base of Anyway's own NTP daemon; the
//! design is `docs/design/ntp-daemon.md`.
//!
//! The codec and the exchange (phase 1):
//!
//! * [`time`]: the NTP timestamp and short formats and their arithmetic
//!   (RFC 5905 section 6), with era handling against a pivot time.
//! * [`packet`]: the 48-octet header (RFC 5905 section 7.3), kiss codes
//!   (7.4), and extension fields and the MAC as RFC 7822 section 3
//!   updates section 7.5.
//! * [`onwire`]: offset, delay and dispersion from the four timestamps
//!   (RFC 5905 sections 8 and 9.2).
//! * [`client`]: one client request and the checks its answer must pass
//!   (sections 8 and 9.2, Figure 22), with a random transmit timestamp so
//!   the request carries no clock reading.
//! * [`server`]: the stateless answer to a client request (section 9.2,
//!   FXMIT, and the reply of section 14, Figure 31), and the
//!   Kiss-o'-Death answer.
//! * [`net`]: one blocking query over UDP, a fresh socket and source port
//!   for each (RFC 9109 section 4). Clock readings in user space for now.
//!
//! The server (phase 2): [`access`] (the allow list), [`ratelimit`] (a
//! token bucket per address, chrony's documented `ratelimit` options) and
//! [`service`] (the answer from an offered state, as a lease).
//!
//! The client (phase 3), no I/O:
//!
//! * [`filter`]: the clock filter of one source (RFC 5905 section 10);
//! * [`source`]: one server's peer and poll processes (sections 9 and 13):
//!   the reach register, iburst, back-off, Kiss-o'-Death (section 7.4,
//!   RFC 8633 section 5.4), the accept rules and loop detection;
//! * [`select`]: selection, cluster and combine (section 11.2);
//! * [`system`]: the system variables (section 11.2.3, Figure 25), the
//!   panic threshold, leap seconds only at the end of a month (RFC 8633
//!   section 3.7), and IPv6 reference IDs (section 7.3);
//! * [`pool`]: pool names, replaced members (RFC 8633 sections 3.2, 3.6);
//! * [`refclock`]: reference clocks (a card's clock, a pulse per second),
//!   gated by a grant;
//! * [`peers`]: all of them together, with the poll interval's
//!   adjustment and the offset to steer by.
//!
//! # Sign convention
//!
//! [`onwire::Measurement::offset_s`] is RFC 5905's theta: the server's
//! clock less the local clock, positive when the local clock is behind.
//! Anyway's servos (`anyway-ptp-servo`) take local less reference, so a
//! caller feeding one passes `-offset_s`.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod access;
pub mod client;
pub mod filter;
pub mod leap;
pub mod net;
pub mod onwire;
pub mod packet;
pub mod peers;
pub mod pool;
pub mod rate;
pub mod ratelimit;
pub mod refclock;
pub mod select;
pub mod server;
pub mod service;
pub mod source;
pub mod system;
pub mod time;

pub use client::{Reject, Request, Response};
pub use onwire::{Measurement, Timestamps};
pub use packet::{
    DecodeError, EncodeError, ExtensionField, Header, Leap, Mac, Mode, Packet, ReferenceId,
};
pub use server::ServerState;
pub use time::{Interval, Short, Timestamp};

/// The NTP port (RFC 5905 section 7.2).
pub const PORT: u16 = 123;
/// The protocol version this crate speaks (RFC 5905 section 7.2).
pub const VERSION: u8 = 4;
/// The frequency tolerance PHI, seconds per second (RFC 5905 section 7.2).
pub const PHI: f64 = 15e-6;
/// The largest dispersion, seconds (RFC 5905 section 7.2).
pub const MAXDISP: f64 = 16.0;
/// The largest stratum; 16 means unsynchronised (RFC 5905 section 7.2 and
/// Figure 11).
pub const MAXSTRAT: u8 = 16;
/// The smallest poll exponent (RFC 5905 section 7.2): 16 s.
pub const MINPOLL: i8 = 4;
/// The largest poll exponent (RFC 5905 section 7.2): 36 h.
pub const MAXPOLL: i8 = 17;
