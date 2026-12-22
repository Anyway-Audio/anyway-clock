// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The control socket: a local Unix stream socket, one JSON request per
//! line, one JSON answer per line. No network control protocol at all
//! (RFC 8633 section 3.4); who may connect is the socket file's
//! permissions.
//!
//! Requests (`{"command": ...}`):
//!
//! * `serverstats`: the counts since start;
//! * `clients`: the clients heard, most recent first;
//! * `state`: what an answer would carry now, and the offer's time left;
//! * `offer`: a new [`OfferRequest`], which runs for its `valid_for_s`;
//! * `withdraw`: not synchronised from now;
//! * `sources`: the client's sources (with a `[client]`);
//! * `tracking`: the client's last update and the discipline's state;
//! * `refclock`: a reference clock sample ([`RefclockSample`]);
//! * `grant`: a gated reference clock may be used for `for_s` seconds
//!   ([`Grant`]; 0 takes the grant away).
//!
//! Every answer has `"ok"`; a refused request has `"error"` too.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use anyway_ntp::packet::{Leap, ReferenceId};
use anyway_ntp::server::ServerState;
use anyway_ntp::service::Offer;
use anyway_ntp::time::{Interval, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A request.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "command", rename_all = "lowercase")]
pub enum Request {
    /// The counts.
    Serverstats,
    /// The clients.
    Clients,
    /// The state now.
    State,
    /// A new offer.
    Offer(OfferRequest),
    /// Withdraw the offer.
    Withdraw,
    /// The client's sources.
    Sources,
    /// The client's last update.
    Tracking,
    /// A reference clock sample.
    Refclock(RefclockSample),
    /// A grant for a gated reference clock.
    Grant(Grant),
}

/// A reference clock sample, taken as of when the daemon reads it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RefclockSample {
    /// The reference clock's ID, as configured ("GNSS").
    pub reference_id: String,
    /// The reference less the steered clock, s.
    pub offset_s: f64,
    /// The reference's own stated error, s (served as root dispersion).
    pub error_s: f64,
    /// The leap second it announces: "none", "insert" or "delete".
    pub leap: String,
}

/// A grant.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    /// The reference clock's ID.
    pub reference_id: String,
    /// How long, s (0 to 3600; 0 revokes).
    pub for_s: f64,
}

/// An offer as the maker sends it. Times are relative, so the maker and
/// the daemon need not share a clock: the offer runs from when the daemon
/// takes it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OfferRequest {
    /// "none", "insert" or "delete".
    pub leap: String,
    /// 1 to 15 (16 or more: not synchronised).
    pub stratum: u8,
    /// log2 s.
    pub precision: i8,
    /// Seconds.
    pub root_delay_s: f64,
    /// Seconds, as of now.
    pub root_dispersion_s: f64,
    /// Up to four uppercase letters or digits ("GNSS"), or eight hex digits
    /// for an address-style ID ("C0000201").
    pub reference_id: String,
    /// How long ago the clock was last set or corrected, seconds.
    pub reference_age_s: f64,
    /// Root dispersion added per second from now, s/s.
    pub dispersion_rate: f64,
    /// How long the offer holds, seconds.
    pub valid_for_s: f64,
}

/// Reads a leap indicator's name.
pub fn parse_leap(s: &str) -> Result<Leap, String> {
    match s {
        "none" => Ok(Leap::None),
        "insert" => Ok(Leap::Insert),
        "delete" => Ok(Leap::Delete),
        _ => Err(format!("leap {s:?}: none, insert or delete")),
    }
}

/// The leap indicator's name.
pub fn leap_name(l: Leap) -> &'static str {
    match l {
        Leap::None => "none",
        Leap::Insert => "insert",
        Leap::Delete => "delete",
        Leap::Unknown => "unknown",
    }
}

fn parse_refid(s: &str) -> Result<ReferenceId, String> {
    if let Some(id) = ReferenceId::from_ascii(s) {
        return Ok(id);
    }
    if s.len() == 8
        && let Ok(v) = u32::from_str_radix(s, 16)
    {
        return Ok(ReferenceId(v.to_be_bytes()));
    }
    Err(format!(
        "reference_id {s:?}: up to 4 uppercase letters or digits, or 8 hex digits"
    ))
}

impl OfferRequest {
    /// The offer, made at `now_s` on the daemon's monotonic clock with the
    /// system clock reading `wall`. Checked.
    pub fn to_offer(&self, now_s: f64, wall: Timestamp) -> Result<Offer, String> {
        if !self.reference_age_s.is_finite() || self.reference_age_s < 0.0 {
            return Err("reference_age_s: a finite figure, 0 or more".into());
        }
        let offer = Offer {
            state: ServerState {
                leap: parse_leap(&self.leap)?,
                stratum: self.stratum,
                precision: self.precision,
                root_delay_s: self.root_delay_s,
                root_dispersion_s: self.root_dispersion_s,
                reference_id: parse_refid(&self.reference_id)?,
                reference_time: wall.add(Interval::from_seconds(-self.reference_age_s)),
            },
            as_of_s: now_s,
            dispersion_rate: self.dispersion_rate,
            valid_for_s: self.valid_for_s,
        };
        offer.check()?;
        Ok(offer)
    }
}

/// Sends one request to the daemon at `path` and reads its answer.
pub fn ask(path: &Path, request: &Request) -> io::Result<Value> {
    let mut s = UnixStream::connect(path)?;
    let mut line = serde_json::to_string(request).map_err(io::Error::other)?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let mut answer = String::new();
    BufReader::new(s).read_line(&mut answer)?;
    serde_json::from_str(&answer).map_err(io::Error::other)
}

/// A refusal.
pub fn error(why: impl std::fmt::Display) -> Value {
    json!({"ok": false, "error": why.to_string()})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer() -> OfferRequest {
        OfferRequest {
            leap: "none".into(),
            stratum: 1,
            precision: -24,
            root_delay_s: 0.0,
            root_dispersion_s: 1e-6,
            reference_id: "GNSS".into(),
            reference_age_s: 1.0,
            dispersion_rate: 1e-8,
            valid_for_s: 90.0,
        }
    }

    #[test]
    fn requests_read_from_json() {
        let r: Request = serde_json::from_str(r#"{"command":"serverstats"}"#).unwrap();
        assert!(matches!(r, Request::Serverstats));
        let text = serde_json::to_string(&Request::Offer(offer())).unwrap();
        let back: Request = serde_json::from_str(&text).unwrap();
        assert!(matches!(back, Request::Offer(o) if o == offer()));
        assert!(serde_json::from_str::<Request>(r#"{"command":"reboot"}"#).is_err());
        // A misspelt offer field is refused, not ignored.
        let typo = text.replace("valid_for_s", "valid_for");
        assert!(serde_json::from_str::<Request>(&typo).is_err());
    }

    #[test]
    fn an_offer_request_becomes_an_offer() {
        let wall = Timestamp::from_parts(3_975_000_000, 0);
        let o = offer().to_offer(50.0, wall).unwrap();
        assert_eq!(o.as_of_s, 50.0);
        assert_eq!(o.state.reference_id, ReferenceId(*b"GNSS"));
        assert_eq!(
            o.state.reference_time,
            Timestamp::from_parts(3_974_999_999, 0)
        );
        let mut ip = offer();
        ip.reference_id = "C0000201".into();
        ip.stratum = 2;
        assert_eq!(
            ip.to_offer(0.0, wall).unwrap().state.reference_id.0,
            [192, 0, 2, 1]
        );
        for edit in [
            |o: &mut OfferRequest| o.leap = "maybe".into(),
            |o: &mut OfferRequest| o.reference_id = "gnss".into(),
            |o: &mut OfferRequest| o.reference_age_s = -1.0,
            |o: &mut OfferRequest| o.dispersion_rate = f64::NAN,
            |o: &mut OfferRequest| o.valid_for_s = 0.0,
            |o: &mut OfferRequest| o.stratum = 0,
        ] {
            let mut o = offer();
            edit(&mut o);
            assert!(o.to_offer(0.0, wall).is_err(), "{o:?}");
        }
    }
}
