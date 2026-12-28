// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! When the clock leaves "locked", what it may say meanwhile, and when it
//! is back: one rule for the PTP class and for NTP's stratum.
//!
//! - **Losing it.** Class 6 is left as soon as no believed ts2phc sample
//!   is [`FRESH`] (3 s). A clock whose lock has stood for [`SETTLED`]
//!   without such a gap has earned its holdover: it says class 7 for as
//!   long as it can show that it is within AES67's holdover specification
//!   ([`crate::quality::AES67_HOLDOVER_NS`]), counted from the last
//!   believed sample. It shows that with the stated holdover drift
//!   ([`crate::quality::within_holdover`]), or, for [`COAST`] at most, with
//!   the drift it measured itself in the minute before
//!   ([`crate::ts2phc::Coast`]). Otherwise, and once out of
//!   it, it says the degraded class (187).
//! - **Coming back.** It keeps the class it fell to until ts2phc has been
//!   locked for [`BACK`] without a gap. Class 7 or 187 said by a clock that
//!   is being steered again is less than it could show, never more; and a
//!   receiver that comes and goes does not make the class come and go.
//! - A clock that was never locked, or whose lock was forgotten or
//!   doubted, takes class 6 at its next believed lock: it has nothing to
//!   flap from (a doubt has its own hold, `gnss.alarm_hold_s`).

use std::time::Duration;

use crate::quality::{self, Gnss, Oscillator, Policy, State};
use crate::ts2phc::{Coast, Recent};

/// The oldest a ts2phc sample may be and still show a lock: ts2phc logs
/// once a second, and nothing when it uses no pulse.
pub const FRESH: Duration = Duration::from_secs(3);

/// How long the lock must have stood without a gap before its loss is
/// holdover: the servo has then learnt the oscillator's frequency.
pub const SETTLED: Duration = Duration::from_secs(60);

/// How long, after a loss, the lock must have stood without a gap before
/// the clock says class 6 again.
pub const BACK: Duration = Duration::from_secs(120);

/// The longest the drift measured in the last minute vouches for a
/// clock without a pulse. A longer holdover needs a stated drift
/// (`oscillator.holdover_drift_ppb`).
pub const COAST: Duration = Duration::from_secs(10);

/// What the clock says about its lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    /// Not locked yet, or the lock forgotten.
    #[default]
    New,
    /// Locked.
    Locked,
    /// Lost, and in holdover (class 7) until out of it or back.
    Holdover,
    /// Out of the holdover specification until back.
    Degraded,
}

impl Phase {
    const ALL: [(Phase, &'static str); 4] = [
        (Phase::New, "new"),
        (Phase::Locked, "locked"),
        (Phase::Holdover, "holdover"),
        (Phase::Degraded, "degraded"),
    ];
}

/// What a pass saw.
#[derive(Debug, Clone, Copy)]
pub struct Seen<'a> {
    /// GNSS now.
    pub gnss: Gnss,
    /// A sanity alarm holds.
    pub doubted: bool,
    /// Since the last believed lock (None: never, or not known).
    pub since_lock: Option<Duration>,
    /// A fresh sample shows the card's clock out of the holdover
    /// specification, or the servo stepping: no holdover, whatever the
    /// time since the lock.
    pub contradicted: bool,
    /// The receiver says it has no fix: its pulse steers the card's clock,
    /// so the drift measured before does not describe it.
    pub no_fix: bool,
    /// ts2phc's last minutes (None: not read; the lock is then taken as
    /// it is, with no history to hold it back).
    pub recent: Option<&'a Recent>,
}

/// The rule's memory from pass to pass.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Hold {
    /// What the clock says about its lock.
    pub phase: Phase,
    /// The lock has stood for [`SETTLED`] since the clock last fell out of
    /// holdover, or since it was new.
    pub settled: bool,
    /// The longest time without a believed sample since class 6 was left:
    /// the accuracy announced is that of the worst moment, so it does not
    /// come and go either.
    pub worst: Duration,
    /// The drift measured when the lock was last believed.
    coast: Option<Coast>,
}

impl Hold {
    /// For a single look at a clock (no history): a known last lock is
    /// taken as one that had settled.
    pub fn once(since_lock: Option<Duration>) -> Hold {
        Hold {
            settled: since_lock.is_some(),
            ..Hold::default()
        }
    }

    /// Takes one pass into account and gives the clock's state.
    pub fn step(&mut self, seen: &Seen, osc: &Oscillator, policy: &Policy) -> State {
        if seen.gnss == Gnss::Absent {
            *self = Hold::default();
            return State::FreeRunning;
        }
        if seen.doubted {
            // ts2phc steers the card's clock from a GNSS that is not
            // believed: the lock before is no ground for anything.
            *self = Hold::default();
            return State::Doubted(seen.since_lock);
        }
        if matches!(seen.gnss, Gnss::Locked { offset_ns }
            if offset_ns.unsigned_abs() <= policy.lock_limit_ns)
        {
            let unbroken = seen.recent.map_or(BACK, |r| r.unbroken);
            self.settled |= unbroken >= SETTLED;
            self.coast = seen.recent.and_then(|r| r.coast);
            let since = seen.since_lock.unwrap_or_default();
            self.worst = self.worst.max(since);
            match self.phase {
                Phase::Holdover if unbroken < BACK => return State::Holdover(since),
                Phase::Degraded if unbroken < BACK => return State::Degraded(since),
                _ => {}
            }
            self.phase = Phase::Locked;
            self.worst = Duration::ZERO;
            return State::Locked;
        }
        let Some(since) = seen.since_lock else {
            *self = Hold::default();
            return State::FreeRunning;
        };
        self.worst = self.worst.max(since);
        if self.phase != Phase::Degraded
            && self.settled
            && !seen.contradicted
            && (quality::within_holdover(since, osc, policy) || self.coasts(seen, since, policy))
        {
            self.phase = Phase::Holdover;
            State::Holdover(since)
        } else {
            self.phase = Phase::Degraded;
            self.settled = false;
            State::Degraded(since)
        }
    }

    /// Whether the drift measured before the loss still shows the card's
    /// clock within the holdover specification.
    fn coasts(&self, seen: &Seen, since: Duration, policy: &Policy) -> bool {
        // Not read now (journalctl failed): from the last believed sample.
        let budget = match seen.recent.map(|r| r.coast) {
            Some(now) => now.map(|c| c.budget_ns(policy.lock_limit_ns, c.age)),
            None => self.coast.map(|c| c.budget_ns(policy.lock_limit_ns, since)),
        };
        !seen.no_fix
            && since <= COAST.min(policy.holdover)
            && budget.is_some_and(|b| b <= quality::AES67_HOLDOVER_NS)
    }

    /// One line for a file, so that `status` judges as `serve` does.
    pub fn encode(&self) -> String {
        let name = Phase::ALL
            .iter()
            .find(|(p, _)| *p == self.phase)
            .map_or("new", |(_, n)| n);
        format!(
            "{name} {} {}\n",
            u8::from(self.settled),
            self.worst.as_millis()
        )
    }

    /// Reads [`Hold::encode`]'s line; None when it is not one.
    pub fn decode(text: &str) -> Option<Hold> {
        let mut w = text.split_whitespace();
        let name = w.next()?;
        let phase = Phase::ALL.iter().find(|(_, n)| *n == name)?.0;
        let settled = match w.next()? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        let worst = Duration::from_millis(w.next()?.parse().ok()?);
        w.next().is_none().then_some(Hold {
            phase,
            settled,
            worst,
            coast: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::{Degradation, OscillatorKind};

    const POLICY: Policy = Policy {
        lock_limit_ns: 100,
        holdover: Duration::from_secs(300),
        degradation: Degradation::B,
        receiver_accuracy_ns: None,
    };

    fn osc(drift: Option<f64>) -> Oscillator {
        Oscillator {
            kind: OscillatorKind::Tcxo,
            adev: None,
            adev_tau: 1.0,
            timestamp_noise_ns: None,
            holdover_drift_ppb: drift,
            tolerance_ppm: None,
        }
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// A lock that has stood for `unbroken` seconds; the last sample
    /// `age` seconds old.
    fn recent(unbroken: u64, ppb: f64, age: u64) -> Recent {
        Recent {
            unbroken: secs(unbroken),
            coast: Some(Coast {
                offset_ns: 5,
                age: secs(age),
                ppb,
            }),
            ..Recent::default()
        }
    }

    struct Clock {
        hold: Hold,
        drift: Option<f64>,
    }

    impl Clock {
        fn new(drift: Option<f64>) -> Clock {
            Clock {
                hold: Hold::default(),
                drift,
            }
        }
        fn see(&mut self, gnss: Gnss, since: Option<u64>, r: Recent) -> State {
            self.with(gnss, since, r, |_| ())
        }
        fn with(
            &mut self,
            gnss: Gnss,
            since: Option<u64>,
            r: Recent,
            change: impl Fn(&mut Seen),
        ) -> State {
            let mut seen = Seen {
                gnss,
                doubted: false,
                since_lock: since.map(secs),
                contradicted: false,
                no_fix: false,
                recent: Some(&r),
            };
            change(&mut seen);
            self.hold.step(&seen, &osc(self.drift), &POLICY)
        }
        fn locked(&mut self, unbroken: u64) -> State {
            self.see(
                Gnss::Locked { offset_ns: 5 },
                Some(0),
                recent(unbroken, 40.0, 0),
            )
        }
        fn lost(&mut self, since: u64) -> State {
            self.see(Gnss::Unlocked, Some(since), recent(0, 40.0, since))
        }
    }

    #[test]
    fn a_clock_locked_for_an_hour_is_in_holdover_when_4_s_are_missing() {
        // No drift stated: 40 ppb measured, so 100 + 40 x 4 = 260 ns.
        let mut c = Clock::new(None);
        assert_eq!(c.locked(3600), State::Locked);
        assert_eq!(c.lost(4), State::Holdover(secs(4)));
        // Back: class 7 stays until two minutes without a gap.
        assert_eq!(c.locked(0), State::Holdover(secs(0)));
        assert_eq!(c.locked(119), State::Holdover(secs(0)));
        assert_eq!(c.hold.worst, secs(4));
        assert_eq!(c.locked(120), State::Locked);
        assert_eq!(c.hold.worst, secs(0));
    }

    #[test]
    fn the_measured_drift_vouches_for_10_s_and_the_bound_at_most() {
        let mut c = Clock::new(None);
        c.locked(3600);
        assert_eq!(c.lost(10), State::Holdover(secs(10)));
        assert_eq!(c.lost(11), State::Degraded(secs(11)));
        // Out of it: 187 until two minutes back, not 7 in between.
        assert_eq!(c.locked(0), State::Degraded(secs(0)));
        assert_eq!(c.lost(4), State::Degraded(secs(4)));
        assert_eq!(c.locked(119), State::Degraded(secs(0)));
        assert_eq!(c.locked(120), State::Locked);
        assert_eq!(c.lost(4), State::Holdover(secs(4)));
        // 100 ppb: 4 s are 500 ns, 5 s 600 ns, out of 520.8 ns.
        let mut c = Clock::new(None);
        let r = |age| recent(3600, 100.0, age);
        c.see(Gnss::Locked { offset_ns: 5 }, Some(0), r(0));
        assert_eq!(
            c.see(Gnss::Unlocked, Some(4), r(4)),
            State::Holdover(secs(4))
        );
        assert_eq!(
            c.see(Gnss::Unlocked, Some(5), r(5)),
            State::Degraded(secs(5))
        );
    }

    #[test]
    fn a_sample_just_out_of_the_lock_limit_is_no_long_absence() {
        // Seen on the real board: 4 s without a sample, then one of 120 ns.
        // The last good one is 4 s old, the card's clock steered just now.
        let mut c = Clock::new(None);
        c.locked(3600);
        let r = Recent {
            coast: Some(Coast {
                offset_ns: 120,
                age: secs(0),
                ppb: 125.0,
            }),
            ..Recent::default()
        };
        assert_eq!(c.see(Gnss::Unlocked, Some(4), r), State::Holdover(secs(4)));
    }

    #[test]
    fn a_stated_drift_holds_longer_but_also_only_for_a_settled_clock() {
        // 10 ppb: 42 s inside the bound.
        let mut c = Clock::new(Some(10.0));
        c.locked(60);
        assert_eq!(c.lost(42), State::Holdover(secs(42)));
        assert_eq!(c.lost(43), State::Degraded(secs(43)));
        let mut c = Clock::new(Some(10.0));
        assert_eq!(c.locked(59), State::Locked);
        assert_eq!(c.lost(4), State::Degraded(secs(4)));
    }

    #[test]
    fn a_drift_measured_before_the_journal_failed_still_counts() {
        let mut c = Clock::new(None);
        c.locked(3600);
        let s = c.with(Gnss::Unknown, Some(2), Recent::default(), |s| {
            s.recent = None
        });
        assert_eq!(s, State::Holdover(secs(2)));
    }

    #[test]
    fn no_holdover_against_the_evidence() {
        // The servo steps, or the offset is out of the specification.
        let mut c = Clock::new(Some(10.0));
        c.locked(3600);
        let s = c.with(Gnss::Unlocked, Some(1), recent(0, 40.0, 1), |s| {
            s.contradicted = true
        });
        assert_eq!(s, State::Degraded(secs(1)));
        // No fix: the pulse may run free, and it steers the card.
        let mut c = Clock::new(None);
        c.locked(3600);
        let s = c.with(Gnss::Unlocked, Some(1), recent(0, 40.0, 1), |s| {
            s.no_fix = true
        });
        assert_eq!(s, State::Degraded(secs(1)));
    }

    #[test]
    fn new_doubted_and_absent() {
        let mut c = Clock::new(Some(10.0));
        let none = Recent::default();
        assert_eq!(c.see(Gnss::NoPulse, None, none), State::FreeRunning);
        // The first lock is said at once.
        assert_eq!(c.locked(0), State::Locked);
        c.locked(3600);
        // A doubt forgets that the lock had settled.
        let ok = Gnss::Locked { offset_ns: 5 };
        let s = c.with(ok, Some(1), recent(3600, 40.0, 0), |s| s.doubted = true);
        assert_eq!(s, State::Doubted(Some(secs(1))));
        assert_eq!(c.hold, Hold::default());
        assert_eq!(c.lost(4), State::Degraded(secs(4)));
        // Cleared with GNSS there: locked.
        let mut c = Clock::new(None);
        c.with(ok, Some(1), recent(3600, 40.0, 0), |s| s.doubted = true);
        assert_eq!(c.locked(3600), State::Locked);
        assert_eq!(c.see(Gnss::Absent, Some(1), none), State::FreeRunning);
    }

    #[test]
    fn the_line_for_status() {
        let mut c = Clock::new(None);
        c.locked(3600);
        c.lost(4);
        let text = c.hold.encode();
        assert_eq!(text, "holdover 1 4000\n");
        let h = Hold::decode(&text).unwrap();
        assert_eq!(
            (h.phase, h.settled, h.worst),
            (Phase::Holdover, true, secs(4))
        );
        for bad in [
            "",
            "holdover",
            "held 1 0",
            "locked 2 0",
            "locked 1 x",
            "locked 1 0 0",
        ] {
            assert_eq!(Hold::decode(bad), None, "{bad:?}");
        }
    }
}
