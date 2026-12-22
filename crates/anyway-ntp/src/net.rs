// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! One blocking client exchange over UDP.
//!
//! Each query opens its own socket on an ephemeral port the kernel picks
//! and closes it after the answer (RFC 9109 section 4: a randomised source
//! port per association, closed after each exchange when it changes per
//! request). The socket is connected to the server, so the kernel drops
//! datagrams from any other address.
//!
//! T1 and T4 are read from the system clock in user space, just before
//! the send and just after the receive. Kernel timestamps
//! (`SO_TIMESTAMPING`) are the daemon's (the design's phase 2); this is
//! what the slice needs to prove the exchange end to end.

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use crate::client::{Reject, Request, Response};
use crate::packet::Packet;
use crate::time::Timestamp;

/// How to ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryOptions {
    /// How long to wait for a valid answer.
    pub timeout: Duration,
    /// The poll exponent to send, log2 s.
    pub poll: i8,
    /// The client's precision exponent, log2 s ([`measure_precision`]).
    pub precision: i8,
}

impl Default for QueryOptions {
    fn default() -> Self {
        QueryOptions {
            timeout: Duration::from_secs(2),
            poll: 6,
            precision: -20,
        }
    }
}

/// What went wrong with a query.
#[derive(Debug)]
pub enum QueryError {
    /// A socket call failed.
    Io(io::Error),
    /// The random number source failed.
    Random,
    /// No valid answer within the time limit. Datagrams that were not an
    /// answer to the request (unreadable, bogus, duplicate) are counted.
    Timeout {
        /// Datagrams passed over.
        ignored: u32,
    },
    /// The server answered, but the answer was refused (a kiss code among
    /// them).
    Rejected(Reject),
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QueryError::Io(e) => write!(f, "socket: {e}"),
            QueryError::Random => f.write_str("no random number for the request"),
            QueryError::Timeout { ignored } => {
                write!(f, "no answer in time ({ignored} other datagrams ignored)")
            }
            QueryError::Rejected(r) => write!(f, "answer refused: {r}"),
        }
    }
}

impl std::error::Error for QueryError {}

impl From<io::Error> for QueryError {
    fn from(e: io::Error) -> Self {
        QueryError::Io(e)
    }
}

/// A random, non-zero transmit timestamp for a request.
pub fn nonce() -> Result<Timestamp, QueryError> {
    loop {
        let n = getrandom::u64().map_err(|_| QueryError::Random)?;
        if n != 0 {
            return Ok(Timestamp::from_bits(n));
        }
    }
}

/// Asks `server` for the time once.
pub fn query(server: SocketAddr, opts: QueryOptions) -> Result<Response, QueryError> {
    let local: SocketAddr = match server {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = UdpSocket::bind(local)?;
    socket.connect(server)?;
    let nonce = nonce()?;
    let t1 = Timestamp::now();
    let (mut request, packet) = Request::new(nonce, t1, opts.poll);
    // A header-only request always encodes.
    let bytes = packet
        .encode()
        .map_err(|e| io::Error::other(e.to_string()))?;
    socket.send(&bytes)?;
    let deadline = Instant::now() + opts.timeout;
    let mut buf = [0u8; 1024];
    let mut ignored = 0;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(QueryError::Timeout { ignored });
        }
        socket.set_read_timeout(Some(left))?;
        let n = match socket.recv(&mut buf) {
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(QueryError::Timeout { ignored });
            }
            Err(e) => return Err(e.into()),
        };
        let t4 = Timestamp::now();
        let Ok(answer) = Packet::decode(&buf[..n]) else {
            ignored += 1;
            continue;
        };
        match request.accept(&answer, t4, opts.precision) {
            Ok(r) => return Ok(r),
            Err(r) if r.keep_waiting() => ignored += 1,
            Err(r) => return Err(QueryError::Rejected(r)),
        }
    }
}

/// The precision exponent from the shortest of `reads` (the time taken to
/// read the clock, RFC 5905 section 7.3), rounded up to a power of 2, and
/// never finer than the 1 ns resolution the clock reports (-29 is about
/// 1.9 ns: section 6, rho is the larger of the two). `None` with no reads.
pub fn precision_of(reads: &[Duration]) -> Option<i8> {
    let least = reads.iter().min()?.as_secs_f64().max(1e-9);
    let exponent = least.log2().ceil() as i32;
    Some(exponent.clamp(-29, 0) as i8)
}

/// The system clock's precision exponent, from 64 back-to-back readings.
pub fn measure_precision() -> i8 {
    let mut reads = Vec::with_capacity(64);
    for _ in 0..64 {
        let start = Instant::now();
        let _ = std::hint::black_box(Timestamp::now());
        reads.push(start.elapsed());
    }
    precision_of(&reads).unwrap_or(-20)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precision_rounds_up_to_a_power_of_two() {
        let us = Duration::from_micros;
        assert_eq!(precision_of(&[us(3), us(1), us(2)]), Some(-19));
        assert_eq!(precision_of(&[Duration::from_nanos(30)]), Some(-24));
        assert_eq!(precision_of(&[Duration::ZERO]), Some(-29));
        assert_eq!(precision_of(&[Duration::from_secs(3)]), Some(0));
        assert_eq!(precision_of(&[]), None);
        let p = measure_precision();
        assert!((-29..=-5).contains(&p), "{p}");
    }

    #[test]
    fn nonces_are_not_zero_and_differ() {
        let a = nonce().unwrap();
        let b = nonce().unwrap();
        assert!(!a.is_zero());
        assert_ne!(a, b);
    }
}
