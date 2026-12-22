// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The kernel's monotonic clock as a number: the clock the journal stamps
//! its entries with, so the age of a ts2phc sample is a difference on one
//! clock that no step of the system clock moves.

use anyway_clock_core::status::Programs;

use std::sync::Mutex;

fn read(clock: libc::clockid_t, name: &str) -> Result<f64, String> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the call's duration;
    // clock_gettime writes nothing else and keeps no pointer.
    let rc = unsafe { libc::clock_gettime(clock, &mut ts) };
    if rc != 0 {
        return Err(format!(
            "clock_gettime({name}): {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9)
}

/// How long after a sleep ts2phc's samples are not read: longer than a
/// sample may be old and still count as a lock (3 s).
const AFTER_SLEEP_S: f64 = 5.0;

/// Sees a sleep (suspend) of the machine: CLOCK_MONOTONIC stops in it and
/// CLOCK_BOOTTIME does not, so their difference grows. The journal's
/// stamps are CLOCK_MONOTONIC, and so a sample from just before the sleep
/// is, on that clock, a second old just after it. For [`AFTER_SLEEP_S`]
/// after a sleep the clock is therefore refused, which reads as "ts2phc's
/// journal not readable": no lock.
#[derive(Debug, Default)]
pub struct Sleep {
    /// The time asleep at the last look, and until when (monotonic)
    /// samples are not read.
    seen: Option<(f64, f64)>,
}

impl Sleep {
    /// `monotonic`, unless the machine slept since the last look or less
    /// than [`AFTER_SLEEP_S`] ago.
    pub fn check(&mut self, monotonic: f64, boottime: f64) -> Result<f64, String> {
        let asleep = boottime - monotonic;
        let (before, mut until) = self.seen.unwrap_or((asleep, f64::MIN));
        if asleep - before > 0.5 {
            until = monotonic + AFTER_SLEEP_S;
        }
        self.seen = Some((asleep, until));
        if monotonic < until {
            return Err(
                "the machine has just woken from sleep: samples from before it are not read".into(),
            );
        }
        Ok(monotonic)
    }
}

static SLEEP: Mutex<Sleep> = Mutex::new(Sleep { seen: None });

/// CLOCK_MONOTONIC now, seconds (clock_gettime(2)). Not `/proc/uptime`:
/// that counts time asleep, and the journal's stamps do not. Refused for
/// a few seconds after a sleep ([`Sleep`]).
pub fn monotonic() -> Result<f64, String> {
    let m = read(libc::CLOCK_MONOTONIC, "CLOCK_MONOTONIC")?;
    let b = read(libc::CLOCK_BOOTTIME, "CLOCK_BOOTTIME")?;
    match SLEEP.lock() {
        Ok(mut s) => s.check(m, b),
        Err(_) => Err("the sleep watch is poisoned".into()),
    }
}

/// The time this machine has spent asleep since boot, seconds:
/// CLOCK_BOOTTIME less CLOCK_MONOTONIC.
pub fn asleep() -> Result<f64, String> {
    Ok(read(libc::CLOCK_BOOTTIME, "CLOCK_BOOTTIME")?
        - read(libc::CLOCK_MONOTONIC, "CLOCK_MONOTONIC")?)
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
    fn samples_are_not_read_just_after_a_sleep() {
        let mut s = Sleep::default();
        // Up 100 s, never slept.
        assert_eq!(s.check(100.0, 100.0), Ok(100.0));
        assert_eq!(s.check(101.0, 101.0), Ok(101.0));
        // An hour asleep: a sample stamped 100.5 would be half a second
        // old on this clock.
        assert!(s.check(101.2, 3701.2).is_err());
        assert!(s.check(105.0, 3705.0).is_err());
        assert_eq!(s.check(106.3, 3706.3), Ok(106.3));
        // The two clocks are read one after the other: a hair apart is
        // not a sleep.
        assert_eq!(s.check(107.0, 3707.001), Ok(107.0));
        // A program started on a machine that slept long ago is not held.
        let mut s = Sleep::default();
        assert_eq!(s.check(50.0, 9000.0), Ok(50.0));
    }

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
