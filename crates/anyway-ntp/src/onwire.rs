// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The on-wire calculations (RFC 5905 section 8, with the dispersion of
//! section 9.2).
//!
//! From the four timestamps of one exchange (T1 the request left the
//! client, T2 it reached the server, T3 the answer left the server, T4 it
//! reached the client):
//!
//! * offset theta = ((T2 - T1) + (T3 - T4)) / 2, the server's clock less
//!   the client's;
//! * delay delta = (T4 - T1) - (T3 - T2), at least the system precision
//!   (section 8: a client's frequency error can make it negative);
//! * dispersion epsilon = rho(server) + rho(client) + PHI * (T4 - T1),
//!   which then grows at PHI per second (section 9.2).
//!
//! The first-order differences are taken on the 64-bit timestamps as
//! twos-complement and only then turned to floating point (section 8), so
//! an exchange that spans the 2036 era boundary is measured right, and the
//! unambiguous range is 68 years.

use crate::PHI;
use crate::time::{Timestamp, log2_seconds};

/// The four timestamps of one exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timestamps {
    /// The request left the client (client's clock).
    pub t1: Timestamp,
    /// The request reached the server (server's clock).
    pub t2: Timestamp,
    /// The answer left the server (server's clock).
    pub t3: Timestamp,
    /// The answer reached the client (client's clock).
    pub t4: Timestamp,
}

/// What one exchange measured.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Measurement {
    /// theta: the server's clock less the client's, seconds. Positive: the
    /// client is behind.
    pub offset_s: f64,
    /// delta: the round-trip delay, seconds, never below the client's
    /// precision.
    pub delay_s: f64,
    /// epsilon at T4: the largest error from reading the two clocks and
    /// from the client's frequency tolerance over the exchange, seconds.
    pub dispersion_s: f64,
}

impl Timestamps {
    /// Offset, delay and dispersion. `server_precision` is the answer's
    /// precision field and `client_precision` the client's own, both log2
    /// seconds.
    pub fn measure(&self, server_precision: i8, client_precision: i8) -> Measurement {
        let out = self.t2.since(self.t1).to_seconds();
        let back = self.t3.since(self.t4).to_seconds();
        let round_trip = self.t4.since(self.t1).to_seconds();
        let turnaround = self.t3.since(self.t2).to_seconds();
        let rho_client = log2_seconds(client_precision);
        let rho_server = log2_seconds(server_precision);
        Measurement {
            offset_s: (out + back) / 2.0,
            delay_s: (round_trip - turnaround).max(rho_client),
            dispersion_s: rho_server + rho_client + PHI * round_trip.max(0.0),
        }
    }
}

impl Measurement {
    /// The dispersion `elapsed_s` seconds after the measurement: it grows
    /// at PHI (section 9.2).
    pub fn dispersion_after(&self, elapsed_s: f64) -> f64 {
        self.dispersion_s + PHI * elapsed_s.max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Interval;

    fn at(base: Timestamp, s: f64) -> Timestamp {
        base.add(Interval::from_seconds(s))
    }

    #[test]
    fn a_symmetric_path_gives_the_exact_offset() {
        // The server is 0.25 s ahead; 10 ms each way; 1 ms in the server.
        let c = Timestamp::from_parts(3_975_000_000, 0);
        let skew = 0.25;
        let t = Timestamps {
            t1: c,
            t2: at(c, 0.010 + skew),
            t3: at(c, 0.011 + skew),
            t4: at(c, 0.021),
        };
        let m = t.measure(-20, -20);
        assert!((m.offset_s - 0.25).abs() < 1e-9, "{m:?}");
        assert!((m.delay_s - 0.020).abs() < 1e-9, "{m:?}");
        let rho = 2.0 * 2f64.powi(-20);
        assert!((m.dispersion_s - (rho + PHI * 0.021)).abs() < 1e-12);
    }

    #[test]
    fn a_client_ahead_gives_a_negative_offset() {
        let c = Timestamp::from_parts(3_975_000_000, 0);
        let t = Timestamps {
            t1: c,
            t2: at(c, 0.001 - 3.0),
            t3: at(c, 0.001 - 3.0),
            t4: at(c, 0.002),
        };
        let m = t.measure(-20, -20);
        assert!((m.offset_s + 3.0).abs() < 1e-9);
    }

    #[test]
    fn an_asymmetric_path_errs_by_half_the_difference() {
        // 30 ms out, 10 ms back, clocks equal: theta is off by 10 ms, the
        // bound section 8's formula has (half the asymmetry).
        let c = Timestamp::from_parts(3_975_000_000, 0);
        let t = Timestamps {
            t1: c,
            t2: at(c, 0.030),
            t3: at(c, 0.030),
            t4: at(c, 0.040),
        };
        let m = t.measure(-20, -20);
        assert!((m.offset_s - 0.010).abs() < 1e-9);
        assert!((m.delay_s - 0.040).abs() < 1e-9);
    }

    #[test]
    fn a_negative_delay_is_clamped_to_the_precision() {
        // Section 8's example: a fast client over a long exchange.
        let c = Timestamp::from_parts(3_975_000_000, 0);
        let t = Timestamps {
            t1: c,
            t2: at(c, 0.0),
            t3: at(c, 64.0),
            t4: at(c, 64.0 - 0.0064),
        };
        let m = t.measure(-20, -18);
        assert_eq!(m.delay_s, 2f64.powi(-18));
    }

    #[test]
    fn an_exchange_across_the_2036_wrap() {
        let before = Timestamp::from_parts(u32::MAX, 0xF000_0000);
        let t = Timestamps {
            t1: before,
            t2: at(before, 0.5 + 0.1),
            t3: at(before, 0.5 + 0.2),
            t4: at(before, 0.3),
        };
        assert!(t.t2.seconds() < 2, "t2 is in era 1");
        let m = t.measure(-20, -20);
        assert!((m.offset_s - 0.5).abs() < 1e-9, "{m:?}");
        assert!((m.delay_s - 0.2).abs() < 1e-9, "{m:?}");
    }

    #[test]
    fn dispersion_grows_at_phi() {
        let m = Measurement {
            offset_s: 0.0,
            delay_s: 0.001,
            dispersion_s: 1e-6,
        };
        assert!((m.dispersion_after(86_400.0) - (1e-6 + 1.296)).abs() < 1e-9);
        assert_eq!(m.dispersion_after(-5.0), 1e-6);
    }
}
