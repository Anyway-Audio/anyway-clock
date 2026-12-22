// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! When a leap second may be announced: on the last day of a UTC month
//! only (RFC 8633 section 3.7). An announcement held past midnight must
//! not go on, or its receivers insert a second leap second.

use crate::packet::Leap;

/// The leap indicator to act on and to serve at `unix_s` (UTC seconds):
/// `leap` on the last day of a month, none on any other day.
pub fn effective_leap(leap: Leap, unix_s: i64) -> Leap {
    match leap {
        Leap::Insert | Leap::Delete if is_last_day_of_month(unix_s) => leap,
        Leap::Insert | Leap::Delete => Leap::None,
        other => other,
    }
}

/// Whether `unix_s` falls on the last day of its UTC month.
pub fn is_last_day_of_month(unix_s: i64) -> bool {
    let (_, m, _) = civil_date(unix_s.div_euclid(86_400));
    let (_, m2, _) = civil_date(unix_s.div_euclid(86_400) + 1);
    m != m2
}

/// Whether `unix_s` is within `margin_s` of the end of a UTC month, where
/// two clocks' readings may straddle a leap second.
pub fn near_month_end(unix_s: i64, margin_s: i64) -> bool {
    let month = |t: i64| civil_date(t.div_euclid(86_400)).1;
    month(unix_s - margin_s) != month(unix_s + margin_s)
}

/// The proleptic Gregorian (year, month, day) of a count of days since
/// 1970-01-01, by the usual era arithmetic (400-year eras of 146 097 days).
pub fn civil_date(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_on_the_last_day_of_a_month() {
        // 2016-12-31 23:59:59 and one second later.
        let last = 1_483_228_799;
        assert_eq!(effective_leap(Leap::Insert, last), Leap::Insert);
        assert_eq!(effective_leap(Leap::Insert, last + 1), Leap::None);
        assert_eq!(effective_leap(Leap::Delete, last - 86_400), Leap::None);
        assert_eq!(effective_leap(Leap::Unknown, last + 1), Leap::Unknown);
        assert!(near_month_end(last - 1, 3) && near_month_end(last + 2, 3));
        assert!(!near_month_end(last - 5, 3) && !near_month_end(last + 86_400, 3));
        assert_eq!(civil_date(0), (1970, 1, 1));
        assert_eq!(civil_date(19_782), (2024, 2, 29));
    }
}
