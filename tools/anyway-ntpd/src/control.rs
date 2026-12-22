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
//! * `withdraw`: not synchronised from now, and no offer made before it is
//!   taken after it;
//! * `sources`: the client's sources (with a `[client]`);
//! * `tracking`: the client's last update and the discipline's state;
//! * `refclock`: a reference clock sample ([`RefclockSample`]);
//! * `grant`: a gated reference clock may be used for `for_s` seconds
//!   ([`Grant`]; 0 takes the grant away).
//!
//! Every answer has `"ok"`; a refused request has `"error"` too. A
//! connection has [`DEADLINE`] in all to send its request, and as long
//! to take the answer; the daemon serves them side by side and drops the
//! oldest when there are too many, so no peer can hold up another's
//! `withdraw`.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use anyway_ntp::packet::{Leap, ReferenceId};
use anyway_ntp::server::ServerState;
use anyway_ntp::service::{ClockReading, Offer};
use anyway_ntp::time::{Interval, Timestamp};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, UnixAddr, socket};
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

/// A reference clock sample, taken as of `made`. One that is more than
/// an interval old (a second at least), out of order, or from before a
/// step of the system clock or a suspend is refused.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RefclockSample {
    /// The clocks when it was read.
    pub made: Made,
    /// The reference clock's ID, as configured ("GNSS").
    pub reference_id: String,
    /// The reference less the steered clock, s.
    pub offset_s: f64,
    /// The reference's own stated error, s (served as root dispersion).
    pub error_s: f64,
    /// The leap second it announces: "none", "insert" or "delete".
    pub leap: String,
}

/// A grant, counted from `made`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    /// The clocks when the reference was judged.
    pub made: Made,
    /// The reference clock's ID.
    pub reference_id: String,
    /// How long, s (0 to 90, as an offer; 0 revokes).
    pub for_s: f64,
}

/// How long a connection may take over its request, and again over its
/// answer; also how long [`ask`] waits in all, twice over.
pub const DEADLINE: Duration = Duration::from_secs(2);
/// The longest request, bytes: no more of a line than this is kept.
pub const MAX_REQUEST: usize = 65_536;
/// The longest answer [`ask`] takes (it may list a million clients).
const MAX_ANSWER: usize = 256 << 20;

/// The clocks as an offer's maker read them ([`crate::clocks::read`]) when
/// it judged its clock: the offer's lease and dispersion count from then,
/// and it ends when the system clock is stepped or the machine suspended.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Made {
    /// `CLOCK_BOOTTIME`, s.
    pub boot_s: f64,
    /// `CLOCK_REALTIME` less `CLOCK_BOOTTIME`, ns.
    pub wall_minus_boot_ns: i64,
    /// `CLOCK_BOOTTIME` less `CLOCK_MONOTONIC`, ns.
    pub suspended_ns: i64,
    /// The time the readings took, ns.
    pub spread_ns: i64,
}

impl Made {
    /// A reading made now.
    pub fn now() -> io::Result<Made> {
        crate::clocks::read().map(Made::from)
    }
}

impl From<ClockReading> for Made {
    fn from(r: ClockReading) -> Made {
        Made {
            boot_s: r.boot_s,
            wall_minus_boot_ns: r.wall_minus_boot_ns,
            suspended_ns: r.suspended_ns,
            spread_ns: r.spread_ns,
        }
    }
}

impl From<Made> for ClockReading {
    fn from(m: Made) -> ClockReading {
        ClockReading {
            boot_s: m.boot_s,
            wall_minus_boot_ns: m.wall_minus_boot_ns,
            suspended_ns: m.suspended_ns,
            spread_ns: m.spread_ns,
        }
    }
}

/// An offer as the maker sends it. The maker runs on the same machine and
/// states the clocks it read.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OfferRequest {
    /// The clocks when the figures below were judged.
    pub made: Made,
    /// "none", "insert" or "delete".
    pub leap: String,
    /// 1 to 15 (16 or more: not synchronised).
    pub stratum: u8,
    /// log2 s.
    pub precision: i8,
    /// Seconds.
    pub root_delay_s: f64,
    /// Seconds, as of `made`.
    pub root_dispersion_s: f64,
    /// Up to four uppercase letters or digits ("GNSS"), or eight hex digits
    /// for an address-style ID ("C0000201").
    pub reference_id: String,
    /// How long ago the clock was last set or corrected, seconds.
    pub reference_age_s: f64,
    /// Root dispersion added per second from `made`, s/s (below PHI, 15e-6,
    /// it counts as PHI).
    pub dispersion_rate: f64,
    /// How long the offer holds from `made`, seconds (at most 90).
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
    /// The offer, checked (that it still holds is for the server to say).
    pub fn to_offer(&self) -> Result<Offer, String> {
        if !self.reference_age_s.is_finite() || self.reference_age_s < 0.0 {
            return Err("reference_age_s: a finite figure, 0 or more".into());
        }
        let made = ClockReading::from(self.made);
        if !made.boot_s.is_finite() || made.boot_s.abs() > 1e9 {
            return Err("made: not a reading of the clocks".into());
        }
        let wall = Timestamp::from_unix_ns(
            i128::from(made.wall_minus_boot_ns) + (made.boot_s * 1e9) as i128,
        );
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
            made,
            dispersion_rate: self.dispersion_rate,
            valid_for_s: self.valid_for_s,
        };
        offer.check()?;
        Ok(offer)
    }
}

fn connect(path: &Path, until: Instant) -> io::Result<UnixStream> {
    // Not UnixStream::connect: it blocks while the daemon's queue is full.
    let fd = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        None,
    )?;
    let to = UnixAddr::new(path)?;
    loop {
        match nix::sys::socket::connect(fd.as_raw_fd(), &to) {
            Ok(()) => break,
            Err(nix::errno::Errno::EAGAIN | nix::errno::Errno::EINTR) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e.into()),
        }
    }
    let s = UnixStream::from(fd);
    s.set_nonblocking(false)?;
    Ok(s)
}

fn left(until: Instant) -> io::Result<Duration> {
    until
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "too slow"))
}

/// Reads one line (without its end) of at most `max` bytes before
/// `until`, however it comes in. A longer one is an error as soon as it is
/// longer: the peer does not decide how much memory is used.
pub fn read_line(s: &UnixStream, until: Instant, max: usize) -> io::Result<String> {
    let mut line = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        s.set_read_timeout(Some(left(until)?))?;
        let n = match (&*s).read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let end = buf[..n].iter().position(|b| *b == b'\n');
        let more = &buf[..end.unwrap_or(n)];
        if line.len() + more.len() > max {
            return Err(io::Error::other("the line is too long"));
        }
        line.extend_from_slice(more);
        if end.is_some() {
            break;
        }
    }
    String::from_utf8(line).map_err(io::Error::other)
}

/// Writes `line` and a line end before `until`.
pub fn write_line(s: &UnixStream, line: &str, until: Instant) -> io::Result<()> {
    let bytes = [line.as_bytes(), b"\n"].concat();
    let mut rest = &bytes[..];
    while !rest.is_empty() {
        s.set_write_timeout(Some(left(until)?))?;
        match (&*s).write(rest) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => rest = &rest[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Reads a request's line.
pub fn parse(line: &str) -> Result<Request, String> {
    if line.len() > MAX_REQUEST {
        return Err("request: too long".into());
    }
    serde_json::from_str(line).map_err(|e| format!("request: {e}"))
}

/// Sends one request to the daemon at `path` and reads its answer, in at
/// most twice [`DEADLINE`].
pub fn ask(path: &Path, request: &Request) -> io::Result<Value> {
    let until = Instant::now() + 2 * DEADLINE;
    let s = connect(path, until)?;
    let line = serde_json::to_string(request).map_err(io::Error::other)?;
    write_line(&s, &line, until)?;
    let answer = read_line(&s, until, MAX_ANSWER)?;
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
            made: Made {
                boot_s: 50.0,
                wall_minus_boot_ns: 1_797_900_000_000_000_000,
                suspended_ns: 0,
                spread_ns: 100,
            },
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
        let o = offer().to_offer().unwrap();
        assert_eq!(o.made.boot_s, 50.0);
        assert_eq!(o.state.reference_id, ReferenceId(*b"GNSS"));
        assert_eq!(
            o.state.reference_time,
            Timestamp::from_unix_ns(1_797_900_049_000_000_000)
        );
        let mut ip = offer();
        ip.reference_id = "C0000201".into();
        ip.stratum = 2;
        assert_eq!(ip.to_offer().unwrap().state.reference_id.0, [192, 0, 2, 1]);
        for edit in [
            |o: &mut OfferRequest| o.leap = "maybe".into(),
            |o: &mut OfferRequest| o.reference_id = "gnss".into(),
            |o: &mut OfferRequest| o.reference_age_s = -1.0,
            |o: &mut OfferRequest| o.dispersion_rate = f64::NAN,
            |o: &mut OfferRequest| o.valid_for_s = 0.0,
            |o: &mut OfferRequest| o.stratum = 0,
            |o: &mut OfferRequest| o.made.boot_s = 1e300,
            |o: &mut OfferRequest| o.made.spread_ns = -1,
        ] {
            let mut o = offer();
            edit(&mut o);
            assert!(o.to_offer().is_err(), "{o:?}");
        }
    }
}
