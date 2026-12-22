// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The kernel's monotonic clock as a number: the clock the journal stamps
//! its entries with, so the age of a ts2phc sample is a difference on one
//! clock that no step of the system clock moves.

use anyway_clock_core::status::Programs;

/// CLOCK_MONOTONIC now, seconds (clock_gettime(2)). Not `/proc/uptime`:
/// that counts time asleep, and the journal's stamps do not.
pub fn monotonic() -> Result<f64, String> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the call's duration,
    // and CLOCK_MONOTONIC is a clock every Linux has.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 {
        return Err(format!(
            "clock_gettime(CLOCK_MONOTONIC): {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9)
}

/// The helper programs, with sample ages measured on CLOCK_MONOTONIC.
pub fn programs() -> Programs {
    Programs {
        monotonic,
        ..Programs::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_monotonic_clock_runs_forward_and_is_not_the_wall_clock() {
        let a = monotonic().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let b = monotonic().unwrap();
        assert!(b > a && b - a < 5.0, "{a} then {b}");
        // Never ahead of the time since boot (which also counts sleep).
        let up = anyway_clock_core::ts2phc::uptime().unwrap();
        assert!(b <= up + 1.0, "{b} against uptime {up}");
        // Seconds since boot, not since 1970.
        assert!(b < 1e9, "{b}");
    }
}
