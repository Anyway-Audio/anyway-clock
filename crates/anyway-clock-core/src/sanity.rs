// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! GNSS sanity: signs that the GNSS time may be jammed or spoofed (SMPTE
//! ER 1009 5.3). While any alarm holds, GNSS is doubted and the clock
//! does not announce class 6, nor 7: ts2phc keeps steering the card's
//! clock from the doubted GNSS, so it is not holding over either. It
//! announces the degraded class (187, or 248 when never believed locked),
//! accuracy unknown, not traceable, time source internal oscillator
//! ([`crate::quality::State::Doubted`]). This is the truthful-quality rule
//! applied: a clock that cannot show its lock is trustworthy does not
//! claim it.
//!
//! A check that cannot run is not a pass: `status` warns when none ran,
//! and `gnss.require_sanity_check = true` (off by default) withholds
//! class 6 the same way while no check runs.
//!
//! Three checks:
//! - **position**: the fix has moved more than `position_limit_m` from the
//!   surveyed position stored in the settings (`[gnss.survey]`);
//! - **satellites**: the satellites used fell by at least
//!   `satellites_drop_min` and by `satellites_drop_percent` against the
//!   most used within the last `window`;
//! - **ntp**: chrony's NTP sources and the card's clock (chrony's PHC
//!   reference clock, which ts2phc keeps on GNSS time) disagree by more
//!   than `ntp_limit_ms`. Both are measured against the same system
//!   clock, so the median NTP offset less the PHC's offset is NTP time
//!   less GNSS time.
//!
//! The first two need gpsd to have the receiver. On the timehat profile
//! ts2phc reads the receiver's serial port itself and gpsd sees no device,
//! so those two are then not checked, and say so. An alarm is held for
//! `hold` after its condition clears, so a flapping sign does not flap the
//! class.

use std::collections::VecDeque;
use std::fmt;
use std::time::Duration;

use crate::chrony::Source;
use crate::gpsd;

/// A position on the WGS 84 ellipsoid.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Position {
    /// Latitude, degrees north.
    pub lat_deg: f64,
    /// Longitude, degrees east.
    pub lon_deg: f64,
    /// Height above the ellipsoid, metres (None: not known; the distance
    /// is then horizontal only).
    pub alt_m: Option<f64>,
}

impl Position {
    /// Earth-centred, Earth-fixed coordinates, metres, at height `alt_m`.
    fn ecef(&self, alt_m: f64) -> [f64; 3] {
        const A: f64 = 6_378_137.0;
        const F: f64 = 1.0 / 298.257_223_563;
        let e2 = F * (2.0 - F);
        let (lat, lon) = (self.lat_deg.to_radians(), self.lon_deg.to_radians());
        let n = A / (1.0 - e2 * lat.sin().powi(2)).sqrt();
        [
            (n + alt_m) * lat.cos() * lon.cos(),
            (n + alt_m) * lat.cos() * lon.sin(),
            (n * (1.0 - e2) + alt_m) * lat.sin(),
        ]
    }

    /// The straight-line distance, metres, to `other`. Heights count only
    /// when both are known.
    pub fn distance_m(&self, other: &Position) -> f64 {
        let (ha, hb) = match (self.alt_m, other.alt_m) {
            (Some(a), Some(b)) => (a, b),
            _ => (0.0, 0.0),
        };
        let (a, b) = (self.ecef(ha), other.ecef(hb));
        ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
    }
}

/// The sanity checks' limits (from `[gnss]` in the settings).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    /// Off: no check runs and nothing is doubted.
    pub enabled: bool,
    /// The surveyed position; None: the position is not checked.
    pub survey: Option<Position>,
    /// How far the fix may be from the survey, metres.
    pub position_limit_m: f64,
    /// The fall in satellites used, per cent of the window's most, that
    /// raises the alarm.
    pub satellites_drop_percent: f64,
    /// ... and by at least this many satellites.
    pub satellites_drop_min: u32,
    /// How far back the satellite count is compared.
    pub window: Duration,
    /// How long an alarm is held after its condition clears.
    pub hold: Duration,
    /// The most NTP and GNSS time may disagree, seconds.
    pub ntp_limit_s: f64,
    /// The fewest reachable NTP sources for the NTP check.
    pub ntp_min_sources: usize,
    /// Doubt GNSS while no check could run (off by default).
    pub require_check: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            enabled: true,
            survey: None,
            position_limit_m: 100.0,
            satellites_drop_percent: 50.0,
            satellites_drop_min: 4,
            window: Duration::from_secs(60),
            hold: Duration::from_secs(60),
            ntp_limit_s: 0.1,
            ntp_min_sources: 2,
            require_check: false,
        }
    }
}

/// One of the checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// The fix against the survey.
    Position,
    /// The satellites used.
    Satellites,
    /// GNSS time against NTP time.
    Ntp,
}

impl Check {
    /// Every check, in order.
    pub const ALL: [Check; 3] = [Check::Position, Check::Satellites, Check::Ntp];

    /// A label for metrics and logs.
    pub fn label(self) -> &'static str {
        match self {
            Check::Position => "position",
            Check::Satellites => "satellites",
            Check::Ntp => "ntp",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// What one check found.
#[derive(Debug, Clone, PartialEq)]
pub enum Seen {
    /// Within its limit.
    Ok(String),
    /// Out of its limit now, or held after it.
    Alarm(String),
    /// Could not be checked, and why.
    NotChecked(String),
}

impl Seen {
    /// True for an alarm.
    pub fn alarm(&self) -> bool {
        matches!(self, Seen::Alarm(_))
    }
}

impl fmt::Display for Seen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Seen::Ok(t) | Seen::Alarm(t) => f.write_str(t),
            Seen::NotChecked(t) => write!(f, "not checked ({t})"),
        }
    }
}

/// What every check found on one pass.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Verdict {
    /// Each check run, in [`Check::ALL`] order. Empty when the clock has
    /// no receiver or the checks are off.
    pub checks: Vec<(Check, Seen)>,
    /// The fix's distance from the survey, metres, when measured.
    pub position_error_m: Option<f64>,
    /// NTP time less GNSS time, seconds, when measured.
    pub ntp_offset_s: Option<f64>,
    /// No check could run and `require_check` is set: GNSS is doubted.
    pub unchecked_withheld: bool,
}

impl Verdict {
    /// True while any alarm holds (or no check ran and one is required):
    /// GNSS is not believed.
    pub fn doubted(&self) -> bool {
        self.unchecked_withheld || self.checks.iter().any(|(_, s)| s.alarm())
    }

    /// True when the checks were asked for and not one could run.
    pub fn none_ran(&self) -> bool {
        !self.checks.is_empty()
            && self
                .checks
                .iter()
                .all(|(_, s)| matches!(s, Seen::NotChecked(_)))
    }

    /// The checks in alarm.
    pub fn alarms(&self) -> Vec<Check> {
        self.checks
            .iter()
            .filter(|(_, s)| s.alarm())
            .map(|(c, _)| *c)
            .collect()
    }

    /// What `check` found, when it ran.
    pub fn seen(&self, check: Check) -> Option<&Seen> {
        self.checks
            .iter()
            .find(|(c, _)| *c == check)
            .map(|(_, s)| s)
    }
}

/// NTP time less GNSS time, seconds, from `chronyc sources`: the median
/// offset of the reachable NTP sources less the offset of the PHC
/// reference clock (reachable, selectable or not). Err: why it cannot be
/// measured.
pub fn ntp_offset(sources: &[Source], min_sources: usize) -> Result<(f64, usize), String> {
    let phc = sources
        .iter()
        // `?` is kept for the reference clock: a `noselect` one (the card
        // before GNSS lock, when serving NTP) shows it, and is measured.
        .find(|s| s.is_refclock() && s.reach != 0)
        .ok_or("chrony has no reachable reference clock")?;
    let mut ntp: Vec<f64> = sources
        .iter()
        .filter(|s| matches!(s.mode, '^' | '=') && s.reach != 0 && s.state != '?')
        .map(|s| s.offset_s)
        .filter(|o| o.is_finite())
        .collect();
    if ntp.len() < min_sources.max(1) {
        return Err(format!(
            "{} reachable NTP sources, {} needed",
            ntp.len(),
            min_sources.max(1)
        ));
    }
    ntp.sort_by(f64::total_cmp);
    let n = ntp.len();
    let median = if n % 2 == 1 {
        ntp[n / 2]
    } else {
        (ntp[n / 2 - 1] + ntp[n / 2]) / 2.0
    };
    Ok((median - phc.offset_s, n))
}

/// What the checks keep from pass to pass: the satellite counts of the
/// window, and until when each alarm is held.
#[derive(Debug, Clone, Default)]
pub struct Tracker {
    satellites: VecDeque<(Duration, u32)>,
    held_until: [Option<Duration>; 3],
    /// GNSS was doubted since the last believed lock: ts2phc steered the
    /// card's clock from it meanwhile, so the lock before is no ground
    /// for holdover. Cleared by a fresh believed lock.
    doubted_since_lock: bool,
}

impl Tracker {
    /// True when GNSS has been doubted since the last believed lock.
    pub fn doubted_since_lock(&self) -> bool {
        self.doubted_since_lock
    }

    /// Records this pass's state: a doubt taints the lock before it; a
    /// believed lock clears the taint.
    pub fn note_state(&mut self, state: crate::quality::State) {
        match state {
            crate::quality::State::Doubted(_) => self.doubted_since_lock = true,
            crate::quality::State::Locked => self.doubted_since_lock = false,
            _ => {}
        }
    }

    /// How much longer each alarm is held after `now`, in
    /// [`Check::ALL`] order (None: not held).
    pub fn held_remaining(&self, now: Duration) -> [Option<Duration>; 3] {
        self.held_until
            .map(|u| u.and_then(|u| u.checked_sub(now)).filter(|r| !r.is_zero()))
    }

    /// Holds each alarm for `remaining` more from `now` (from
    /// [`decode_held`] after a restart).
    pub fn restore(&mut self, now: Duration, remaining: [Option<Duration>; 3]) {
        for (h, r) in self.held_until.iter_mut().zip(remaining) {
            if let Some(r) = r {
                *h = Some((*h).map_or(now + r, |u| u.max(now + r)));
            }
        }
    }

    /// Runs every check on what was read at `now` (any monotonic clock,
    /// the same from pass to pass). A fresh tracker has no history: the
    /// satellite check then has nothing to compare and passes.
    pub fn observe(
        &mut self,
        now: Duration,
        limits: &Limits,
        gpsd: &Result<gpsd::Report, String>,
        sources: &Result<Vec<Source>, String>,
    ) -> Verdict {
        let mut v = Verdict::default();
        if !limits.enabled {
            return v;
        }
        let receiver = match gpsd {
            Ok(g) if g.devices.unwrap_or(0) > 0 => Ok(g),
            Ok(_) => Err("gpsd does not have the receiver".to_string()),
            Err(e) => Err(format!("gpsd: {e}")),
        };

        // Position.
        let position = match (&receiver, &limits.survey) {
            (_, None) => Seen::NotChecked("no [gnss.survey] position in the settings".into()),
            (Err(why), _) => Seen::NotChecked(why.clone()),
            (Ok(g), Some(survey)) => match g.position() {
                None => Seen::NotChecked("no position in the fix".into()),
                Some(fix) => {
                    let d = fix.distance_m(survey);
                    v.position_error_m = Some(d);
                    if d > limits.position_limit_m {
                        Seen::Alarm(format!(
                            "the fix is {d:.0} m from the survey (limit {:.0} m)",
                            limits.position_limit_m
                        ))
                    } else {
                        Seen::Ok(format!("{d:.1} m from the survey"))
                    }
                }
            },
        };

        // Satellites used.
        let satellites = match &receiver {
            Err(why) => Seen::NotChecked(why.clone()),
            Ok(g) => match g.satellites_used {
                None => Seen::NotChecked("gpsd gave no satellite count".into()),
                Some(used) => {
                    while self
                        .satellites
                        .front()
                        .is_some_and(|(t, _)| now.saturating_sub(*t) > limits.window)
                    {
                        self.satellites.pop_front();
                    }
                    let most = self.satellites.iter().map(|(_, n)| *n).max();
                    self.satellites.push_back((now, used));
                    match most {
                        Some(most)
                            if most.saturating_sub(used) >= limits.satellites_drop_min
                                && f64::from(used)
                                    <= f64::from(most)
                                        * (1.0 - limits.satellites_drop_percent / 100.0) =>
                        {
                            Seen::Alarm(format!(
                                "satellites used fell from {most} to {used} within {} s",
                                limits.window.as_secs()
                            ))
                        }
                        _ => Seen::Ok(format!("{used} used")),
                    }
                }
            },
        };

        // GNSS against NTP.
        let ntp = match sources {
            Err(e) => Seen::NotChecked(format!("chrony sources: {e}")),
            Ok(s) => match ntp_offset(s, limits.ntp_min_sources) {
                Err(why) => Seen::NotChecked(why),
                Ok((d, n)) => {
                    v.ntp_offset_s = Some(d);
                    let ms = d * 1e3;
                    if d.abs() > limits.ntp_limit_s {
                        Seen::Alarm(format!(
                            "NTP time less GNSS time {ms:.1} ms over {n} sources (limit {:.0} ms)",
                            limits.ntp_limit_s * 1e3
                        ))
                    } else {
                        Seen::Ok(format!(
                            "NTP time less GNSS time {ms:.2} ms over {n} sources"
                        ))
                    }
                }
            },
        };

        for (check, seen) in [
            (Check::Position, position),
            (Check::Satellites, satellites),
            (Check::Ntp, ntp),
        ] {
            let i = check.index();
            let seen = if seen.alarm() {
                self.held_until[i] = Some(now + limits.hold);
                seen
            } else {
                match self.held_until[i] {
                    Some(u) if now < u => Seen::Alarm(format!(
                        "held {} s more after the alarm ({seen})",
                        (u - now).as_secs().max(1)
                    )),
                    _ => seen,
                }
            };
            v.checks.push((check, seen));
        }
        v.unchecked_withheld = limits.require_check && v.none_ran();
        v
    }
}

/// The held alarms as a small state file, so a restart of `serve` does
/// not drop them: one line per held check, `<label> <Unix second the hold
/// ends>`.
pub fn encode_held(unix_now: u64, remaining: [Option<Duration>; 3]) -> String {
    let mut s = String::new();
    for (c, r) in Check::ALL.iter().zip(remaining) {
        if let Some(r) = r {
            s.push_str(&format!(
                "{} {}\n",
                c.label(),
                unix_now + r.as_secs().max(1)
            ));
        }
    }
    s
}

/// Reads [`encode_held`]'s text back as the time left on each hold at
/// `unix_now`, never more than `hold` (a clock stepped back must not
/// stretch a hold). A clock stepped forward between the write and the
/// read shortens the hold by the step, or ends it: the file holds wall
/// clock times, and nothing monotonic survives a restart. Lines that
/// cannot be read are skipped.
pub fn decode_held(text: &str, unix_now: u64, hold: Duration) -> [Option<Duration>; 3] {
    let mut out = [None; 3];
    for line in text.lines() {
        let mut w = line.split_whitespace();
        let (Some(label), Some(until)) = (w.next(), w.next().and_then(|u| u.parse::<u64>().ok()))
        else {
            continue;
        };
        if let Some(c) = Check::ALL.iter().find(|c| c.label() == label) {
            let left = Duration::from_secs(until.saturating_sub(unix_now)).min(hold);
            if !left.is_zero() {
                out[c.index()] = Some(left);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrony::parse_sources;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    /// A made-up survey point (open water, not a real site).
    const SURVEY: Position = Position {
        lat_deg: 0.5,
        lon_deg: -30.25,
        alt_m: Some(10.0),
    };

    fn limits() -> Limits {
        Limits {
            survey: Some(SURVEY),
            ..Limits::default()
        }
    }

    fn receiver(lat: f64, lon: f64, alt: f64, used: u32) -> Result<gpsd::Report, String> {
        Ok(gpsd::Report {
            devices: Some(1),
            mode: Some(3),
            satellites_used: Some(used),
            satellites_seen: Some(used + 5),
            lat_deg: Some(lat),
            lon_deg: Some(lon),
            alt_hae_m: Some(alt),
            ..Default::default()
        })
    }

    fn no_sources() -> Result<Vec<Source>, String> {
        Err("not read".into())
    }

    #[test]
    fn distances() {
        let a = SURVEY;
        assert!(a.distance_m(&a) < 1e-6);
        // 0.001 degree of latitude near the equator is about 110.6 m.
        let b = Position {
            lat_deg: 0.501,
            ..a
        };
        let d = a.distance_m(&b);
        assert!((d - 110.6).abs() < 0.5, "{d}");
        // 50 m up.
        let c = Position {
            alt_m: Some(60.0),
            ..a
        };
        assert!((a.distance_m(&c) - 50.0).abs() < 1e-6);
        // Height unknown on one side: horizontal only.
        let h = Position { alt_m: None, ..c };
        assert!(a.distance_m(&h) < 1e-6);
    }

    #[test]
    fn a_moved_position_raises_the_alarm_and_it_is_held() {
        let l = limits();
        let mut t = Tracker::default();
        let s = Duration::from_secs;
        let v = t.observe(s(0), &l, &receiver(0.5, -30.25, 12.0, 14), &no_sources());
        assert!(!v.doubted(), "{v:?}");
        assert!(v.position_error_m.unwrap() < 3.0);
        assert_eq!(t.held_remaining(s(0)), [None, None, None]);
        // 0.002 degree (about 221 m) away.
        let v = t.observe(s(1), &l, &receiver(0.502, -30.25, 10.0, 14), &no_sources());
        assert!(v.doubted());
        assert_eq!(v.alarms(), vec![Check::Position]);
        assert_eq!(t.held_remaining(s(1))[0], Some(s(60)));
        // A restart keeps the hold: a fresh tracker restored from the file.
        let file = encode_held(1_000, t.held_remaining(s(1)));
        assert_eq!(file, "position 1060\n");
        let mut r = Tracker::default();
        r.restore(s(0), decode_held(&file, 1_020, l.hold));
        let v2 = r.observe(s(0), &l, &receiver(0.5, -30.25, 10.0, 14), &no_sources());
        assert!(v2.doubted(), "{v2:?}");
        let v2 = r.observe(s(41), &l, &receiver(0.5, -30.25, 10.0, 14), &no_sources());
        assert!(!v2.doubted(), "{v2:?}");
        // A clock stepped back cannot stretch a hold; junk is skipped.
        assert_eq!(
            decode_held("ntp 999999\nbogus 5\nntp x\n", 0, l.hold)[2],
            Some(l.hold)
        );
        assert_eq!(decode_held("ntp 10\n", 20, l.hold), [None, None, None]);
        // Back: still held for 60 s after the last alarm.
        let v = t.observe(s(30), &l, &receiver(0.5, -30.25, 10.0, 14), &no_sources());
        assert!(v.doubted());
        assert!(v
            .seen(Check::Position)
            .unwrap()
            .to_string()
            .starts_with("held"));
        let v = t.observe(s(61), &l, &receiver(0.5, -30.25, 10.0, 14), &no_sources());
        assert!(!v.doubted(), "{v:?}");
    }

    #[test]
    fn satellites_falling_sharply() {
        let l = limits();
        let mut t = Tracker::default();
        let s = Duration::from_secs;
        let at = |t: &mut Tracker, secs, used| {
            t.observe(
                s(secs),
                &l,
                &receiver(0.5, -30.25, 10.0, used),
                &no_sources(),
            )
        };
        assert!(!at(&mut t, 0, 14).doubted());
        // 14 to 10: a fall of 4, but not half. No alarm.
        assert!(!at(&mut t, 1, 10).doubted());
        // 14 to 7: half, and 7 fewer. Alarm.
        let v = at(&mut t, 2, 7);
        assert_eq!(v.alarms(), vec![Check::Satellites]);
        // 6 to 3: half, but only 3 fewer. Against the window's 14 it is
        // still an alarm while 14 is inside the window.
        assert!(at(&mut t, 30, 3).doubted());
        // The 14 has left the window (60 s), the alarm last held at 30 s:
        // held until 90 s.
        assert!(at(&mut t, 80, 3).doubted());
        assert!(!at(&mut t, 95, 3).doubted());
        // A small receiver: 6 to 3 is half but only 3: no alarm.
        let mut small = Tracker::default();
        assert!(!at(&mut small, 0, 6).doubted());
        assert!(!at(&mut small, 1, 3).doubted());
    }

    #[test]
    fn a_fresh_tracker_has_no_satellite_history() {
        let mut t = Tracker::default();
        let v = t.observe(
            Duration::ZERO,
            &limits(),
            &receiver(0.5, -30.25, 10.0, 2),
            &no_sources(),
        );
        assert_eq!(v.seen(Check::Satellites), Some(&Seen::Ok("2 used".into())));
    }

    #[test]
    fn gnss_against_ntp() {
        let mut l = limits();
        l.survey = None;
        // The fixture: PHC0 0.000000012 s; NTP -0.000025438, -0.002299155,
        // -0.001383258, -0.002416146: median -0.0018412065.
        let src = parse_sources(&fixture("chronyc-sources.csv")).unwrap();
        let (d, n) = ntp_offset(&src, 2).unwrap();
        assert_eq!(n, 4);
        assert!((d - (-0.0018412065 - 0.000000012)).abs() < 1e-12, "{d}");
        let mut t = Tracker::default();
        let v = t.observe(
            Duration::ZERO,
            &l,
            &Ok(gpsd::Report::default()),
            &Ok(src.clone()),
        );
        assert!(!v.doubted(), "{v:?}");
        // GNSS time half a second off: every NTP source shows it.
        let shifted: Vec<Source> = src
            .iter()
            .map(|s| {
                let mut s = s.clone();
                if !s.is_refclock() {
                    s.offset_s += 0.5;
                }
                s
            })
            .collect();
        let v = t.observe(
            Duration::from_secs(1),
            &l,
            &Ok(gpsd::Report::default()),
            &Ok(shifted),
        );
        assert_eq!(v.alarms(), vec![Check::Ntp]);
        assert!((v.ntp_offset_s.unwrap() - 0.498).abs() < 0.001);
        // One source left: not enough to judge.
        let one: Vec<Source> = src
            .iter()
            .filter(|s| s.is_refclock() || s.state == '*')
            .cloned()
            .collect();
        assert!(ntp_offset(&one, 2).is_err());
        assert!(ntp_offset(&one, 1).is_ok());
        // No reference clock: not checked.
        let none: Vec<Source> = src.iter().filter(|s| !s.is_refclock()).cloned().collect();
        assert!(ntp_offset(&none, 2)
            .unwrap_err()
            .contains("reference clock"));
        // A dead reference clock (reach 0) with a stale offset is not used.
        let dead: Vec<Source> = src
            .iter()
            .map(|s| {
                let mut s = s.clone();
                if s.is_refclock() {
                    s.reach = 0;
                    s.offset_s = 0.5;
                }
                s
            })
            .collect();
        assert!(ntp_offset(&dead, 2)
            .unwrap_err()
            .contains("reference clock"));
        // Serving NTP, the card's clock is noselect until GNSS is locked:
        // `chronyc sources` marks it `?` but still measures it, and the
        // check must still run (else a required check would keep class 6
        // withheld, and so the card unselectable, for good).
        let noselect: Vec<Source> = src
            .iter()
            .map(|s| {
                let mut s = s.clone();
                if s.is_refclock() {
                    s.state = '?';
                }
                s
            })
            .collect();
        let (d2, _) = ntp_offset(&noselect, 2).unwrap();
        assert!((d2 - d).abs() < 1e-12);
    }

    #[test]
    fn without_the_receiver_in_gpsd_two_checks_say_why() {
        let mut t = Tracker::default();
        let gpsd = Ok(gpsd::parse(&fixture("gpsd-no-device.jsonl")));
        let v = t.observe(Duration::ZERO, &limits(), &gpsd, &no_sources());
        assert!(!v.doubted());
        assert_eq!(
            v.seen(Check::Position),
            Some(&Seen::NotChecked("gpsd does not have the receiver".into()))
        );
        assert!(matches!(v.seen(Check::Ntp), Some(Seen::NotChecked(_))));
        assert!(v.none_ran());
        // Asked to require a check: none ran, so GNSS is doubted.
        let strict = Limits {
            require_check: true,
            ..limits()
        };
        let v = t.observe(Duration::ZERO, &strict, &gpsd, &no_sources());
        assert!(v.doubted() && v.unchecked_withheld);
        // One check running is enough.
        let src = parse_sources(&fixture("chronyc-sources.csv")).unwrap();
        let v = t.observe(Duration::ZERO, &strict, &gpsd, &Ok(src));
        assert!(!v.none_ran() && !v.doubted(), "{v:?}");
        // Off: nothing runs.
        let off = Limits {
            enabled: false,
            ..limits()
        };
        assert!(t
            .observe(Duration::ZERO, &off, &gpsd, &no_sources())
            .checks
            .is_empty());
    }
}
