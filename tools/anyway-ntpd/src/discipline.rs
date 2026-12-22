// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The client's updates steer a clock through the discipline shared with
//! Anyway Stream (`anyway-clock-discipline`'s `SysSync`, with the NTP
//! settings `SysConfig::ntp`): nothing here is a second discipline.
//!
//! An [`Update`]'s offset to steer by (`steer_offset_s`, the survivors'
//! newest samples combined; server less local) becomes a
//! reading of `Method::Ntp` whose reference time is the local time plus
//! theta; `SysSync` answers with a step (only on its first decision, only
//! past 125 ms) and a frequency, which go to the [`SteeredClock`].
//!
//! Two clocks: [`VirtualClock`], the system clock's reading plus an offset
//! and a frequency of its own, which touches nothing (the default, and
//! what every test uses); and, on Linux, the system clock itself
//! ([`SystemClock`]), only when the settings say `steer = "system"`.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyway_clock_discipline::Action;
use anyway_clock_discipline::ServoKind;
#[cfg(target_os = "linux")]
pub use anyway_clock_discipline::linux::ClockErrors;
use anyway_clock_discipline::sys::{Method, Reading, SysConfig, SysState, SysStatus, SysSync};
use anyway_ntp::packet::Leap;
use anyway_ntp::system::Update;
use anyway_ntp::time::Timestamp;

/// A clock the discipline steers.
pub trait SteeredClock: Send {
    /// Its time now, ns since 1970.
    fn unix_ns(&self) -> i128;
    /// Its time at a system clock reading `system_unix_ns` taken just now
    /// (a kernel receive timestamp), ns since 1970.
    fn at_system(&self, system_unix_ns: i128) -> i128;
    /// Adds `by_ns`.
    fn step_ns(&mut self, by_ns: i64) -> io::Result<()>;
    /// Sets its frequency adjustment, ppb.
    fn set_frequency_ppb(&mut self, ppb: f64) -> io::Result<()>;
    /// Its frequency adjustment, ppb.
    fn frequency_ppb(&self) -> io::Result<f64>;
    /// Arms (or disarms) a leap second at the end of the UTC day.
    fn set_leap(&mut self, leap: Leap) -> io::Result<()>;

    /// Says how far off it may be to whoever else reads it, or that it has
    /// no time. A virtual clock has no reader.
    fn set_errors(&mut self, _errors: Option<ClockErrors>) -> io::Result<()> {
        Ok(())
    }

    /// Its time now as an NTP timestamp.
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_ns(self.unix_ns())
    }
}

fn system_unix_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

/// The state of a [`VirtualClock`], shared so a test can read it.
#[derive(Clone, Debug)]
pub struct VirtualState {
    /// Its offset from the system clock at `since`, ns.
    pub offset_ns: f64,
    /// Its frequency adjustment, ppb.
    pub freq_ppb: f64,
    /// When `offset_ns` was last brought up to date.
    pub since: Instant,
    /// Steps made, ns each.
    pub steps: Vec<i64>,
    /// The leap second armed.
    pub leap: Leap,
}

/// The system clock's reading plus an offset that grows at a frequency
/// of its own: steered as if it were the system clock, touching nothing.
#[derive(Clone, Debug)]
pub struct VirtualClock(pub Arc<Mutex<VirtualState>>);

impl VirtualClock {
    /// A virtual clock `offset_s` from the system clock.
    pub fn new(offset_s: f64) -> Self {
        VirtualClock(Arc::new(Mutex::new(VirtualState {
            offset_ns: offset_s * 1e9,
            freq_ppb: 0.0,
            since: Instant::now(),
            steps: Vec::new(),
            leap: Leap::None,
        })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, VirtualState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Its offset from the system clock now, ns.
    pub fn offset_ns(&self) -> f64 {
        let s = self.state();
        s.offset_ns + s.freq_ppb * s.since.elapsed().as_secs_f64()
    }

    fn settle(s: &mut VirtualState) {
        s.offset_ns += s.freq_ppb * s.since.elapsed().as_secs_f64();
        s.since = Instant::now();
    }
}

impl SteeredClock for VirtualClock {
    fn unix_ns(&self) -> i128 {
        system_unix_ns() + self.offset_ns() as i128
    }
    fn at_system(&self, system_unix_ns: i128) -> i128 {
        system_unix_ns + self.offset_ns() as i128
    }
    fn step_ns(&mut self, by_ns: i64) -> io::Result<()> {
        let mut s = self.state();
        Self::settle(&mut s);
        s.offset_ns += by_ns as f64;
        s.steps.push(by_ns);
        Ok(())
    }
    fn set_frequency_ppb(&mut self, ppb: f64) -> io::Result<()> {
        let mut s = self.state();
        Self::settle(&mut s);
        s.freq_ppb = ppb;
        Ok(())
    }
    fn frequency_ppb(&self) -> io::Result<f64> {
        Ok(self.state().freq_ppb)
    }
    fn set_leap(&mut self, leap: Leap) -> io::Result<()> {
        self.state().leap = leap;
        Ok(())
    }
}

/// How far off the clock is, as Anyway Base has it for Linux.
#[cfg(not(target_os = "linux"))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockErrors {
    /// The estimated error, ns.
    pub estimated_ns: f64,
    /// The largest it can be, ns.
    pub max_ns: f64,
}

/// The system clock (`CLOCK_REALTIME`) through `clock_adjtime`: needs
/// `CAP_SYS_TIME`. Never used by a test.
#[cfg(target_os = "linux")]
pub struct SystemClock(anyway_clock_discipline::linux::SystemClock);

#[cfg(target_os = "linux")]
impl SystemClock {
    /// Takes the clock over from the kernel's own discipline (and from a
    /// slew another program left), keeping no stale leap second.
    pub fn take_over() -> io::Result<SystemClock> {
        let c = anyway_clock_discipline::linux::SystemClock;
        c.take_over(false)?;
        // Another program's "synchronized" is not this one's.
        c.set_errors(None)?;
        Ok(SystemClock(c))
    }
}

#[cfg(target_os = "linux")]
impl SteeredClock for SystemClock {
    fn unix_ns(&self) -> i128 {
        system_unix_ns()
    }
    fn at_system(&self, system_unix_ns: i128) -> i128 {
        system_unix_ns
    }
    fn step_ns(&mut self, by_ns: i64) -> io::Result<()> {
        self.0.step_ns(by_ns)
    }
    fn set_frequency_ppb(&mut self, ppb: f64) -> io::Result<()> {
        self.0.set_frequency_ppb(ppb)
    }
    fn frequency_ppb(&self) -> io::Result<f64> {
        self.0.frequency_ppb()
    }
    fn set_leap(&mut self, leap: Leap) -> io::Result<()> {
        use anyway_clock_discipline::utc_offset::Leap as KLeap;
        self.0.set_leap(match leap {
            Leap::Insert => KLeap::Insert,
            Leap::Delete => KLeap::Delete,
            Leap::None | Leap::Unknown => KLeap::None,
        })
    }
    fn set_errors(&mut self, errors: Option<ClockErrors>) -> io::Result<()> {
        self.0.set_errors(errors)
    }
}

/// What one update did to the clock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Applied {
    /// A step, ns.
    pub step_ns: Option<i64>,
    /// The frequency set, ppb.
    pub freq_ppb: f64,
}

/// The state in words, never without its error: "locked: readings within
/// 5.0 ms; estimated error 2.1 ms, at most 48.0 ms". "Locked" is said of
/// the readings, which all fell inside `window_s`, not of the true error.
/// `estimated_s` is what the servo makes of that, and `max_s` the root
/// distance, which also covers what the readings share and cannot show.
pub fn in_words(
    state: SysState,
    window_s: f64,
    estimated_s: Option<f64>,
    max_s: Option<f64>,
) -> String {
    let time = |s: f64| match s.abs() {
        a if a < 1e-3 => format!("{:.1} µs", s * 1e6),
        a if a < 1.0 => format!("{:.1} ms", s * 1e3),
        _ => format!("{s:.1} s"),
    };
    let mut words = format!("{}: ", state.name());
    if state == SysState::Locked {
        words += &format!("readings within {}; ", time(window_s));
    }
    // An estimate past the bound is worth no more than the bound.
    let estimated_s = match (estimated_s, max_s) {
        (Some(e), Some(m)) => Some(e.min(m)),
        (e, _) => e,
    };
    words += &match estimated_s {
        Some(e) => format!("estimated error {}", time(e)),
        None => "estimated error not known".into(),
    };
    if let Some(m) = max_s {
        words += &format!(", at most {}", time(m));
    }
    words
}

/// What is added when the reference clock followed is contradicted by
/// `off_s`.
pub fn contradicted_in_words(off_s: Option<f64>) -> String {
    off_s.map_or(String::new(), |s| {
        format!(
            "; its reference is {:.1} ms from what the other sources say",
            s * 1e3
        )
    })
}

/// The servo may steer this much away from a reading, ppb.
const MOST_AWAY_PPB: f64 = 20_000.0;
/// How far a crystal of which nothing is known yet may be off, s/s.
const UNLEARNT_RATE: f64 = 100e-6;

/// Readings after which the frequency learnt is better than none.
pub const LEARNT_READINGS: u32 = 8;

/// The adjustment at which the clock would neither gain nor lose, from what
/// two readings in a row say and what was set between them. (The servo has
/// a better one, which it does not show.)
struct Crystal {
    ppb: f64,
    /// Its variance, ppb².
    var: f64,
    /// The last reading: when (the steered clock's time), the offset, s, and
    /// the adjustment set from it on. `None` when that was not kept to.
    last: Option<(i64, f64, f64)>,
}

impl Crystal {
    /// How far the adjustment found may be from the right one, ppb.
    const FOUND_STD_PPB: f64 = 20_000.0;
    /// What a crystal wanders in 1000 s (its temperature), ppb.
    const WANDER_PPB: f64 = 1000.0;
    /// A reading's noise is never taken for less, s.
    const LEAST_NOISE_S: f64 = 10e-6;

    fn new(ppb: f64) -> Crystal {
        Crystal {
            ppb,
            var: Self::FOUND_STD_PPB.powi(2),
            last: None,
        }
    }

    /// How far the right adjustment may be from `ppb`: three deviations.
    fn give_ppb(&self) -> f64 {
        3.0 * self.var.sqrt() + 1000.0
    }

    /// A reading of `offset_s` at `now_ns`, its noise `std_s`; `set_ppb` is
    /// set from here on.
    fn reading(&mut self, now_ns: i64, offset_s: f64, std_s: f64, set_ppb: f64) {
        if let Some((then_ns, before_s, ppb)) = self.last {
            let dt_s = (now_ns - then_ns) as f64 * 1e-9;
            if dt_s >= 1.0 {
                self.var += Self::WANDER_PPB.powi(2) * dt_s / 1000.0;
                let seen_ppb = ppb + (offset_s - before_s) * 1e9 / dt_s;
                let noise_ppb = std_s.max(Self::LEAST_NOISE_S) * 1e9 / dt_s;
                let seen_var = 2.0 * noise_ppb.powi(2);
                // (Held to three of its deviations: two readings may be of
                // different servers.)
                let most = 3.0 * (self.var + seen_var).sqrt();
                let gain = self.var / (self.var + seen_var);
                self.ppb += gain * (seen_ppb - self.ppb).clamp(-most, most);
                self.var *= 1.0 - gain;
            }
        }
        self.last = Some((now_ns, offset_s, set_ppb));
    }
}

/// The discipline. See the module documentation.
pub struct Discipline {
    sync: SysSync,
    /// Readings the servo has taken since it started or was restarted.
    readings: u32,
    /// Which servo, to start another.
    servo: ServoKind,
    /// Whether it ever took [`LEARNT_READINGS`] in a row.
    learnt: bool,
    /// Whether the last update had nothing to steer by.
    blind: bool,
    /// Whether the servo has made its first decision, to step or not.
    decided: bool,
    crystal: Crystal,
    leap: Leap,
}

impl Discipline {
    /// A discipline with `servo`, first at a poll of `poll_s`, starting from
    /// the clock's frequency adjustment `freq_ppb`.
    pub fn new(servo: ServoKind, poll_s: f64, freq_ppb: f64) -> Self {
        Discipline {
            sync: SysSync::new(
                {
                    let mut c = SysConfig::ntp(poll_s);
                    c.servo = servo;
                    c
                },
                freq_ppb,
            ),
            leap: Leap::None,
            readings: 0,
            servo,
            learnt: false,
            blind: false,
            decided: false,
            crystal: Crystal::new(freq_ppb),
        }
    }

    /// Whether the servo has made its first decision, to step or not: on
    /// its second reading.
    pub fn decided(&self) -> bool {
        self.decided
    }

    /// Whether the clock is about to be stepped by an offset of `offset_s`:
    /// that takes a second reading.
    pub fn step_to_come(&self, offset_s: f64) -> bool {
        !self.decided() && offset_s.abs() * 1e9 > self.sync.steps().first_step_threshold_ns
    }

    /// Steers `clock` from `update`, the system peer polled every
    /// `poll_s`; `leap` is the leap second to arm (already limited to the
    /// last day of the month).
    pub fn apply(
        &mut self,
        update: &Update,
        poll_s: f64,
        leap: Leap,
        clock: &mut dyn SteeredClock,
    ) -> io::Result<Applied> {
        // The servo takes a holdover to have begun at the last reading. It
        // begins some polls later, and until then the clock was steered: by
        // tens of milliseconds, if a large offset was being steered out. It
        // would hold a right reading for an outlier, and go the wrong way.
        if self.sync.status().state == SysState::Holdover {
            let ppb = self.of_a_crystal(clock.frequency_ppb()?);
            let may_step = !self.decided;
            self.begin(ppb, may_step);
        }
        if (self.sync.interval_s() - poll_s).abs() > 1e-9 {
            self.sync.set_interval(poll_s);
        }
        self.blind = update.steer_offset_s.is_none();
        let Some(offset_s) = update.steer_offset_s else {
            return Ok(Applied {
                step_ns: None,
                freq_ppb: clock.frequency_ppb()?,
            });
        };
        let sys_ns = clock.unix_ns() as i64;
        let reading = Reading {
            sys_ns,
            phc_ns: sys_ns + (offset_s * 1e9).round() as i64,
            window_ns: (update.root_delay_s * 1e9).round() as i64,
            method: Method::Ntp,
        };
        let mut applied = Applied {
            step_ns: None,
            freq_ppb: 0.0,
        };
        self.readings = self.readings.saturating_add(1);
        self.decided |= self.readings >= 2;
        self.learnt |= self.readings >= LEARNT_READINGS;
        // How noisy the readings are: the filters' jitter, which for the
        // first reading is the burst's, 14 s of samples that no movement of
        // the clock has touched.
        self.sync.set_noise(update.jitter_s * 1e9);
        for a in self.sync.reading(reading) {
            match a {
                Action::Step(by) => {
                    clock.step_ns(by)?;
                    applied.step_ns = Some(by);
                }
                Action::SetFrequency(f) => {
                    clock.set_frequency_ppb(f)?;
                    applied.freq_ppb = f;
                }
                other => {
                    return Err(io::Error::other(format!("an unknown action: {other:?}")));
                }
            }
        }
        // Away from where the reading says: the servo has learnt from a
        // source that was wrong, or two that differ, and holds this one for
        // an outlier. (Its own estimate may differ from one reading by the
        // noise.)
        let by_ppb = applied.freq_ppb - self.crystal.ppb;
        let clear = offset_s.abs() > 4.0 * update.jitter_s;
        if by_ppb.abs() > self.crystal.give_ppb().max(MOST_AWAY_PPB)
            && (applied.step_ns.is_some() || (clear && by_ppb * offset_s < 0.0))
        {
            let ppb = self.crystal.ppb;
            self.begin(ppb, false);
            clock.set_frequency_ppb(ppb)?;
            applied.freq_ppb = ppb;
        }
        self.crystal
            .reading(sys_ns, offset_s, update.jitter_s, applied.freq_ppb);
        if applied.step_ns.is_some() {
            self.crystal.last = None;
        }
        if leap != self.leap {
            clock.set_leap(leap)?;
            self.leap = leap;
        }
        Ok(applied)
    }

    /// What it was led by has ended, or something else leads now: the
    /// clock goes on at the frequency learnt, without the part that was
    /// steering an offset out, which nobody would now stop in time; and the
    /// servo starts afresh there. The two leaders differ by some constant,
    /// which it would take for a drift of the clock.
    pub fn hand_over(&mut self, clock: &mut dyn SteeredClock) -> io::Result<()> {
        let ppb = self.best_ppb();
        self.begin(ppb, false);
        clock.set_frequency_ppb(ppb)
    }

    /// What it was led by was wrong: the servo starts afresh at the
    /// crystal's frequency, and its next decision may be a step.
    pub fn begin_again(&mut self, clock: &mut dyn SteeredClock) -> io::Result<()> {
        let ppb = self.crystal.ppb;
        self.begin(ppb, true);
        clock.set_frequency_ppb(ppb)
    }

    /// The frequency to go on at with nobody to follow.
    fn best_ppb(&mut self) -> f64 {
        if self.readings < LEARNT_READINGS {
            return self.crystal.ppb;
        }
        let ppb = self.sync.leave();
        self.of_a_crystal(ppb)
    }

    /// `ppb` as the crystal's frequency; or what is known of that, when
    /// `ppb` is too far from it: learnt from a source that was wrong, or
    /// while a large offset was being steered out.
    fn of_a_crystal(&self, ppb: f64) -> f64 {
        if (ppb - self.crystal.ppb).abs() > self.crystal.give_ppb() {
            self.crystal.ppb
        } else {
            ppb
        }
    }

    fn begin(&mut self, ppb: f64, may_step: bool) {
        let mut c = SysConfig::ntp(self.sync.interval_s());
        c.servo = self.servo;
        if !may_step {
            c.steps.first_step_threshold_ns = 0.0;
        }
        self.sync = SysSync::new(c, ppb);
        self.crystal.last = None;
        self.decided &= !may_step;
        self.readings = 0;
    }

    /// The clock was set by someone else, or the machine slept: the next
    /// decision is a first one again; the frequency learnt is kept.
    pub fn restart(&mut self) {
        self.sync.restart();
        self.crystal.last = None;
        (self.readings, self.decided) = (0, false);
    }

    /// The frequency to leave the clock on when the client stops, set on
    /// it: the one learnt, without the part that was steering an offset
    /// out; or `before`, what it had at the start, when too few readings
    /// have been taken to have learnt one.
    pub fn leave(&mut self, before: f64, clock: &mut dyn SteeredClock) -> io::Result<f64> {
        let ppb = if self.learnt { self.best_ppb() } else { before };
        clock.set_frequency_ppb(ppb)?;
        Ok(ppb)
    }

    /// No update could be made at `now_s` (seconds counter): holdover
    /// when it lasts.
    pub fn failed(&mut self, now_s: f64, clock: &mut dyn SteeredClock) -> io::Result<()> {
        for a in self.sync.failed(now_s) {
            if let Action::SetFrequency(f) = a {
                clock.set_frequency_ppb(self.of_a_crystal(f))?;
                self.crystal.last = None;
            }
        }
        Ok(())
    }

    /// The discipline's status, `elapsed_s` seconds after the last update:
    /// the estimated error grows, and "locked" ends with it.
    pub fn status(&self, elapsed_s: f64) -> SysStatus {
        let mut status = self.sync.status_after(elapsed_s);
        // A servo that starts afresh in the middle of a run: until its
        // first reading nobody is followed.
        if self.decided && status.state == SysState::Starting {
            status.state = SysState::Holdover;
        }
        status
    }

    /// How fast the clock is being moved, s/s: what its frequency
    /// adjustment is beyond what its crystal needs.
    pub fn slewing(&self, clock: &dyn SteeredClock) -> io::Result<f64> {
        Ok((clock.frequency_ppb()? - self.crystal.ppb) * 1e-9)
    }

    /// How fast the clock may leave the right time from now on, s/s: PHI,
    /// or more while the servo does not know the frequency to that. (Three
    /// of its standard deviations, over a minute.)
    /// And what is being steered, if nothing says any more to what end.
    pub fn drift_rate(&self, clock: &dyn SteeredClock) -> f64 {
        let blind = if self.blind {
            self.slewing(clock).unwrap_or(0.0).abs()
        } else {
            0.0
        };
        blind + self.unknown_rate()
    }

    fn unknown_rate(&self) -> f64 {
        const OVER_S: f64 = 64.0;
        let at = |s| self.sync.estimated_error_ns(s);
        match (at(0.0), at(OVER_S)) {
            (Some(now), Some(then)) => ((then - now) * 1e-9 / OVER_S).max(anyway_ntp::PHI),
            _ if self.servo == ServoKind::Pi => anyway_ntp::PHI,
            _ => UNLEARNT_RATE,
        }
    }

    /// The window the last readings have to be within for "locked", s.
    pub fn lock_window_s(&self) -> f64 {
        self.sync.lock_window_ns() * 1e-9
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_is_never_said_without_its_error() {
        assert_eq!(
            in_words(SysState::Locked, 0.005, Some(0.0042), Some(0.048)),
            "locked: readings within 5.0 ms; estimated error 4.2 ms, at most 48.0 ms"
        );
        assert_eq!(
            in_words(SysState::Holdover, 0.001, Some(83e-6), Some(1.5)),
            "holdover: estimated error 83.0 µs, at most 1.5 s"
        );
        assert_eq!(
            in_words(SysState::Locking, 0.001, Some(0.09), Some(0.048)),
            "locking: estimated error 48.0 ms, at most 48.0 ms"
        );
        assert_eq!(
            in_words(SysState::Starting, 0.001, None, None),
            "starting: estimated error not known"
        );
    }
}
