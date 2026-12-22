// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Reading the machine's clocks together: what an offer is stamped with
//! and what the server checks it against on every answer
//! ([`ClockReading`]).

use std::io;

use anyway_ntp::service::ClockReading;
use nix::time::{ClockId, clock_gettime};

/// A reading this tight is taken at once, ns.
const TIGHT_NS: i64 = 2_000;
/// Tries at a tight one (a thread may lose the processor in between).
const TRIES: usize = 10;

fn ns(id: ClockId) -> io::Result<i64> {
    let t = clock_gettime(id)?;
    Ok(t.tv_sec() * 1_000_000_000 + t.tv_nsec())
}

/// Reads the boot-time, wall and monotonic clocks as one moment: between
/// two readings of the boot-time clock, the tightest of a few tries.
pub fn read() -> io::Result<ClockReading> {
    let mut best: Option<ClockReading> = None;
    for _ in 0..TRIES {
        let before = ns(ClockId::CLOCK_BOOTTIME)?;
        let wall = ns(ClockId::CLOCK_REALTIME)?;
        let mono = ns(ClockId::CLOCK_MONOTONIC)?;
        let after = ns(ClockId::CLOCK_BOOTTIME)?;
        let middle = before + (after - before) / 2;
        let r = ClockReading {
            boot_s: middle as f64 * 1e-9,
            wall_minus_boot_ns: wall - middle,
            suspended_ns: middle - mono,
            spread_ns: (after - before).max(0),
        };
        if best.is_none_or(|b| r.spread_ns < b.spread_ns) {
            best = Some(r);
        }
        if r.spread_ns <= TIGHT_NS {
            break;
        }
    }
    best.ok_or_else(|| io::Error::other("no reading"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readings_agree_while_nothing_steps_the_clock() {
        let first = read().unwrap();
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let now = read().unwrap();
            assert_eq!(first.broken_by(&now), None, "{first:?} {now:?}");
        }
    }
}
