// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! NTPv4, written from the RFCs alone (clean room: no code of chrony,
//! ntpd or ntpd-rs was read). The base of Anyway's own NTP daemon; the
//! design is `docs/design/ntp-daemon.md`.
//!
//! This first slice:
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
pub mod leap;
pub mod net;
pub mod onwire;
pub mod packet;
pub mod ratelimit;
pub mod server;
pub mod service;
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
