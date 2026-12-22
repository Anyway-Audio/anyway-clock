// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The NTP time formats (RFC 5905 section 6, Figure 3).
//!
//! * [`Timestamp`]: 32 bits of seconds since the era's start and 32 bits
//!   of fraction. Era 0 starts at 0 h 1 January 1900 UTC; the seconds wrap
//!   in February 2036 into era 1. A timestamp does not carry its era: it
//!   is placed against a pivot time ([`Timestamp::to_unix_ns_near`]), which
//!   is right while the two are within 68 years.
//! * [`Interval`]: the difference of two timestamps, a signed count of
//!   2^-32 s. Section 6 allows only subtraction on timestamps, as
//!   twos-complement, which this is.
//! * [`Short`]: 16 bits of seconds and 16 of fraction, for root delay and
//!   root dispersion.
//!
//! Zero is "unknown or unsynchronised" in both timestamp formats
//! (section 6).

use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds from the NTP prime epoch (1900) to the Unix epoch (1970):
/// RFC 5905 Figure 4.
pub const UNIX_EPOCH_NTP_S: u64 = 2_208_988_800;

const NS_PER_S: i128 = 1_000_000_000;
const FRAC_PER_S: f64 = 4_294_967_296.0;

/// An NTP timestamp (RFC 5905 Figure 3): seconds in the high 32 bits,
/// fraction in the low 32.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Timestamp(u64);

impl Timestamp {
    /// Zero: unknown or unsynchronised time.
    pub const ZERO: Timestamp = Timestamp(0);

    /// From the 64 bits as they are on the wire.
    pub const fn from_bits(bits: u64) -> Self {
        Timestamp(bits)
    }

    /// The 64 bits as they go on the wire.
    pub const fn to_bits(self) -> u64 {
        self.0
    }

    /// From seconds and fraction.
    pub const fn from_parts(seconds: u32, fraction: u32) -> Self {
        Timestamp(((seconds as u64) << 32) | fraction as u64)
    }

    /// The seconds field.
    pub const fn seconds(self) -> u32 {
        (self.0 >> 32) as u32
    }

    /// The fraction field, in 2^-32 s.
    pub const fn fraction(self) -> u32 {
        self.0 as u32
    }

    /// True for zero, which means unknown time.
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// From nanoseconds since the Unix epoch (negative before 1970). The
    /// era is dropped (section 6: `timestamp = s - era * 2^32`). The
    /// fraction is rounded to the nearest 2^-32 s.
    pub fn from_unix_ns(unix_ns: i128) -> Self {
        let ntp_ns = unix_ns + UNIX_EPOCH_NTP_S as i128 * NS_PER_S;
        let secs = ntp_ns.div_euclid(NS_PER_S);
        let ns = ntp_ns.rem_euclid(NS_PER_S);
        // ns < 1e9, so the rounded fraction is at most 2^32 - 4: no carry.
        let frac = ((ns << 32) + NS_PER_S / 2) / NS_PER_S;
        Timestamp(((secs as u64 & 0xFFFF_FFFF) << 32) | frac as u64)
    }

    /// From a reading of the system clock.
    pub fn from_system_time(t: SystemTime) -> Self {
        let ns = match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        };
        Self::from_unix_ns(ns)
    }

    /// The system clock now, as an NTP timestamp.
    pub fn now() -> Self {
        Self::from_system_time(SystemTime::now())
    }

    /// Nanoseconds since the Unix epoch, taking the era that puts this
    /// timestamp nearest `pivot_unix_ns` (within 2^31 s, about 68 years,
    /// either side: section 6). Rounded to the nearest nanosecond.
    pub fn to_unix_ns_near(self, pivot_unix_ns: i128) -> i128 {
        let pivot = Self::from_unix_ns(pivot_unix_ns);
        // The pivot in 2^-32 s from the prime epoch, era included.
        let pivot_ntp_ns = pivot_unix_ns + UNIX_EPOCH_NTP_S as i128 * NS_PER_S;
        let pivot_bits = (pivot_ntp_ns.div_euclid(NS_PER_S) << 32) + pivot.fraction() as i128;
        let here = pivot_bits + self.since(pivot).0 as i128;
        let ntp_ns = (here * NS_PER_S + (1 << 31)).div_euclid(1 << 32);
        ntp_ns - UNIX_EPOCH_NTP_S as i128 * NS_PER_S
    }

    /// `self - earlier`, as twos-complement on the 64 bits (section 6):
    /// right while the two are within 2^31 s (68 years) of each other,
    /// whatever their eras.
    pub const fn since(self, earlier: Timestamp) -> Interval {
        Interval(self.0.wrapping_sub(earlier.0) as i64)
    }

    /// The timestamp `by` later (earlier when negative), wrapping into the
    /// next era as the 64 bits do.
    pub const fn add(self, by: Interval) -> Timestamp {
        Timestamp(self.0.wrapping_add(by.0 as u64))
    }
}

/// A signed time difference in 2^-32 s (about 233 ps): the difference of
/// two [`Timestamp`]s.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Interval(pub i64);

impl Interval {
    /// In seconds. Section 8: first-order differences go to floating point
    /// before they are summed.
    pub fn to_seconds(self) -> f64 {
        self.0 as f64 / FRAC_PER_S
    }

    /// From seconds, rounded to the nearest 2^-32 s, saturating at
    /// ±2^31 s. Not a number gives zero.
    pub fn from_seconds(s: f64) -> Self {
        // `as` saturates and maps NaN to 0.
        Interval((s * FRAC_PER_S).round() as i64)
    }

    /// From nanoseconds, rounded to the nearest 2^-32 s.
    pub fn from_nanos(ns: i64) -> Self {
        Interval((((ns as i128) << 32) + NS_PER_S / 2).div_euclid(NS_PER_S) as i64)
    }
}

/// The NTP short format (RFC 5905 Figure 3): 16 bits of seconds and 16 of
/// fraction, unsigned. Root delay and root dispersion travel in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Short(pub u32);

impl Short {
    /// The largest value, just under 65 536 s.
    pub const MAX: Short = Short(u32::MAX);

    /// In seconds.
    pub fn to_seconds(self) -> f64 {
        self.0 as f64 / 65_536.0
    }

    /// From seconds, rounded **up** to the next 2^-16 s (about 15 µs), so a
    /// delay or dispersion sent is never smaller than the one measured;
    /// saturating at [`Short::MAX`]. Negative or not a number gives zero.
    pub fn from_seconds_up(s: f64) -> Self {
        // `as` saturates and maps NaN to 0.
        Short((s * 65_536.0).ceil() as u32)
    }
}

/// 2 to the power `exponent`, seconds: how RFC 5905 carries the poll
/// interval and the precision (section 6, the exponent format).
pub fn log2_seconds(exponent: i8) -> f64 {
    2f64.powi(exponent as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i128 = NS_PER_S;

    #[test]
    fn the_unix_epoch_is_figure_4s_value() {
        let t = Timestamp::from_unix_ns(0);
        assert_eq!(t.seconds(), 2_208_988_800);
        assert_eq!(t.fraction(), 0);
        assert_eq!(t.to_unix_ns_near(0), 0);
    }

    #[test]
    fn the_prime_epoch_is_zero_and_1972_is_figure_4s_value() {
        assert!(Timestamp::from_unix_ns(-(UNIX_EPOCH_NTP_S as i128) * S).is_zero());
        // 1 Jan 1972: 2 272 060 800 (Figure 4), 730 days after 1970.
        let t = Timestamp::from_unix_ns(730 * 86_400 * S);
        assert_eq!(t.seconds(), 2_272_060_800);
    }

    #[test]
    fn era_1_starts_on_8_february_2036() {
        // Figure 4: 8 Feb 2036 00:00 UTC is era 1, offset 63 104. Unix
        // time of that day: 2 086 041 600.
        let feb_8_2036 = 2_086_041_600i128 * S;
        let t = Timestamp::from_unix_ns(feb_8_2036);
        assert_eq!(t.seconds(), 63_104);
        // Placed against a pivot in 2026, it lands in 2036, not 1900.
        let pivot_2026 = 1_798_000_000i128 * S;
        assert_eq!(t.to_unix_ns_near(pivot_2026), feb_8_2036);
        // And a 2035 timestamp against a pivot in 2037 stays in era 0.
        let in_2035 = 2_060_000_000i128 * S;
        let pivot_2037 = 2_120_000_000i128 * S;
        assert_eq!(
            Timestamp::from_unix_ns(in_2035).to_unix_ns_near(pivot_2037),
            in_2035
        );
    }

    #[test]
    fn nanoseconds_survive_the_round_trip() {
        for ns in [1, 499, 500_000_000, 999_999_999, 123_456_789] {
            let unix = 1_798_000_000 * S + ns;
            let back = Timestamp::from_unix_ns(unix).to_unix_ns_near(unix);
            assert_eq!(back, unix, "{ns}");
        }
        // Half a second is exactly 2^31.
        let t = Timestamp::from_unix_ns(S / 2);
        assert_eq!(t.fraction(), 1 << 31);
        // Before 1970 too.
        let before = -5 * S - 250_000_000;
        assert_eq!(Timestamp::from_unix_ns(before).to_unix_ns_near(0), before);
    }

    #[test]
    fn differences_wrap_across_the_era_boundary() {
        let last = Timestamp::from_parts(u32::MAX, 0);
        let first = Timestamp::from_parts(1, 0);
        assert_eq!(first.since(last).to_seconds(), 2.0);
        assert_eq!(last.since(first).to_seconds(), -2.0);
        assert_eq!(last.add(Interval::from_seconds(2.0)), first);
    }

    #[test]
    fn intervals_convert_both_ways() {
        assert_eq!(Interval::from_seconds(1.0).0, 1 << 32);
        assert_eq!(Interval::from_seconds(-0.5).0, -(1 << 31));
        assert_eq!(Interval::from_nanos(1_000_000_000).0, 1 << 32);
        assert_eq!(Interval::from_nanos(-500_000_000).0, -(1 << 31));
        assert_eq!(Interval::from_seconds(f64::NAN).0, 0);
        assert!((Interval::from_nanos(1).to_seconds() - 1e-9).abs() < 3e-10);
    }

    #[test]
    fn short_format_rounds_up_and_saturates() {
        assert_eq!(Short::from_seconds_up(1.0).0, 0x0001_0000);
        assert_eq!(Short::from_seconds_up(0.5).0, 0x0000_8000);
        // 1 µs is less than one unit, and goes up to one.
        assert_eq!(Short::from_seconds_up(1e-6).0, 1);
        assert_eq!(Short::from_seconds_up(0.0).0, 0);
        assert_eq!(Short::from_seconds_up(-1.0).0, 0);
        assert_eq!(Short::from_seconds_up(f64::NAN).0, 0);
        assert_eq!(Short::from_seconds_up(1e9), Short::MAX);
        assert_eq!(Short(0x0002_4000).to_seconds(), 2.25);
    }

    #[test]
    fn exponents() {
        assert_eq!(log2_seconds(6), 64.0);
        assert_eq!(log2_seconds(-1), 0.5);
        assert!((log2_seconds(-20) - 9.5367e-7).abs() < 1e-10);
    }

    #[test]
    fn the_system_clock_reads_in_this_era() {
        let now = Timestamp::now();
        // Some time after 2026 and before the 2036 wrap, or in era 1.
        assert!(now.seconds() > 3_975_000_000 || now.seconds() < 2_000_000_000);
    }
}
