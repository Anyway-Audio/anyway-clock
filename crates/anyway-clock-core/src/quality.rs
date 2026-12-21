// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The honest clock quality: what this clock should announce, from what it
//! can show.
//!
//! The rule (the owner's, for every Anyway clock): rank clocks by their true
//! quality. A clock tells the truth in clockClass, clockAccuracy and
//! offsetScaledLogVariance; any forcing of rank is done with priority1 alone
//! (see [`crate::pin`]).
//!
//! - **clockClass** (IEEE 1588-2019 Table 4): 6 while locked to GNSS and
//!   no GNSS sanity alarm holds ([`crate::sanity`]). 7 in holdover while
//!   within its holdover specification: inside `holdover_s` and with the
//!   drift budget (the lock limit plus the stated holdover drift times the
//!   time since the lock) within ±5 % of a 96 kHz word-clock period, the
//!   bound AES67-2023 A.2.2 (Table A.2 note) sets for every class. No
//!   stated drift: no budget can be shown, so no 7. Out of that
//!   specification after a lock: 187, degradation alternative B (the
//!   IEEE 1588-2008 7.6.2.4 default), or by choice the AES67 Table A.2
//!   class for the stated free-running tolerance (150 within ±1 ppm, AES11
//!   5.2.1.1; 158 within ±10 ppm, AES11 5.2.1.2; else 166). Never locked,
//!   or the lock forgotten: 248.
//! - **clockAccuracy** (Table 5, 7.6.2.6): the smallest enumeration that
//!   covers the error bound. Locked: the lock limit (the servo offset bound
//!   that defines "locked"). Holdover: that limit plus the drift the stated
//!   oscillator can gather in the time since the lock. Not stated, or free
//!   running: 0xFE, unknown, as 7.6.2.6 asks when the information is not
//!   available.
//! - **offsetScaledLogVariance** (7.6.3): from the oscillator's stated Allan
//!   deviation at its observation interval, as a PTP variance
//!   `τ²/3 · σy²(τ)` (Equation 4) plus the square of any stated
//!   timestamping noise, in the representation of 7.6.3.3. Not stated:
//!   0xFFFF, "not computed". A constant worst case is one of the forms
//!   7.6.3.5 allows, so no hysteresis is needed.

use std::fmt;
use std::time::Duration;

use crate::pmc::ClockQuality;

/// The kind of oscillator the clock runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OscillatorKind {
    /// A plain crystal (a computer's, a Raspberry Pi's own).
    Xo,
    /// A temperature-compensated crystal (the TimeHAT's).
    Tcxo,
    /// An oven-controlled crystal.
    Ocxo,
}

impl OscillatorKind {
    /// Its name, as in the settings file.
    pub fn name(self) -> &'static str {
        match self {
            OscillatorKind::Xo => "xo",
            OscillatorKind::Tcxo => "tcxo",
            OscillatorKind::Ocxo => "ocxo",
        }
    }
}

/// What is stated about the oscillator. Every figure is optional: a figure
/// not stated is not guessed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Oscillator {
    /// The kind.
    pub kind: OscillatorKind,
    /// Allan deviation σy(τ) at `adev_tau`, dimensionless (from the data
    /// sheet or a measurement).
    pub adev: Option<f64>,
    /// The observation interval τ of `adev`, seconds.
    pub adev_tau: f64,
    /// RMS timestamping noise, nanoseconds, added to the variance.
    pub timestamp_noise_ns: Option<f64>,
    /// Worst-case frequency error in holdover, parts per billion.
    pub holdover_drift_ppb: Option<f64>,
    /// Free-running frequency tolerance, parts per million, from the data
    /// sheet (over temperature and ageing). Only used for the AES67
    /// classes 150 and 158 after holdover.
    pub tolerance_ppm: Option<f64>,
}

/// Whether the GNSS time source is locked, as seen now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gnss {
    /// This clock has no GNSS receiver (the plain profile).
    Absent,
    /// The servo is locked and its offset within the lock limit.
    Locked {
        /// The servo's offset, nanoseconds.
        offset_ns: i64,
    },
    /// Pulses arrive but the servo is not locked, or out of the limit.
    Unlocked,
    /// No pulse in the window.
    NoPulse,
    /// Could not be read (no permission, ts2phc not running).
    Unknown,
}

/// The clock's state, from which class and accuracy follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Locked to GNSS.
    Locked,
    /// Lost GNSS this long ago, still within the holdover specification.
    Holdover(Duration),
    /// Was locked this long ago, now out of the holdover specification.
    Degraded(Duration),
    /// A GNSS sanity alarm holds: GNSS is not believed. ts2phc still
    /// steers the card's clock from it, so this is not holdover either.
    /// The time since the last believed lock (None: none known).
    Doubted(Option<Duration>),
    /// Never locked, or the lock is not known: free running.
    FreeRunning,
}

impl State {
    /// A label for metrics.
    pub fn label(self) -> &'static str {
        match self {
            State::Locked => "locked",
            State::Holdover(_) => "holdover",
            State::Degraded(_) => "degraded",
            State::Doubted(_) => "doubted",
            State::FreeRunning => "free_running",
        }
    }

    /// The time since the last believed lock, when there is one.
    pub fn since_lock(self) -> Option<Duration> {
        match self {
            State::Holdover(d) | State::Degraded(d) | State::Doubted(Some(d)) => Some(d),
            _ => None,
        }
    }

    /// Every label, for metrics.
    pub const LABELS: [&'static str; 5] =
        ["locked", "holdover", "degraded", "doubted", "free_running"];
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            State::Locked => f.write_str("locked to GNSS"),
            State::Holdover(d) => write!(f, "holdover, {} s since lock", d.as_secs()),
            State::Degraded(d) => write!(
                f,
                "out of holdover specification, {} s since lock",
                d.as_secs()
            ),
            State::Doubted(Some(d)) => write!(
                f,
                "GNSS doubted (sanity alarm), {} s since the last believed lock",
                d.as_secs()
            ),
            State::Doubted(None) => {
                f.write_str("GNSS doubted (sanity alarm), never believed locked")
            }
            State::FreeRunning => f.write_str("free running"),
        }
    }
}

/// AES67-2023 A.2.2 (the note under Table A.2): the holdover
/// specification of every class is ±5 % of a 96 kHz word-clock period,
/// in nanoseconds (about 520.8 ns).
pub const AES67_HOLDOVER_NS: f64 = 0.05 * 1e9 / 96_000.0;

/// The class announced once out of the holdover specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
pub enum Degradation {
    /// 187: degradation alternative B (IEEE 1588-2019 Table 4), the
    /// IEEE 1588-2008 7.6.2.4 default. May still be a follower.
    #[serde(rename = "b")]
    B,
    /// The AES67-2023 Table A.2 class for the stated free-running
    /// tolerance: 150 (±1 ppm), 158 (±10 ppm), else 166 (unspecified).
    /// Our interpretation: Table A.2's 150 and 158 describe a clock whose
    /// frequency is synchronized to a reference of that accuracy; here
    /// the oscillator's own stated free-running tolerance stands in for
    /// the reference.
    #[serde(rename = "aes67")]
    Aes67,
}

impl Degradation {
    /// Its name, as in the settings file.
    pub fn name(self) -> &'static str {
        match self {
            Degradation::B => "b",
            Degradation::Aes67 => "aes67",
        }
    }
}

/// The figures that turn evidence into a state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Policy {
    /// The servo offset bound, nanoseconds, within which GNSS counts as
    /// locked.
    pub lock_limit_ns: u64,
    /// The longest the clock may say holdover (class 7) after losing lock,
    /// whatever the drift budget says.
    pub holdover: Duration,
    /// The class once out of the holdover specification.
    pub degradation: Degradation,
    /// The receiver's stated pulse error against UTC plus what the antenna
    /// cable correction leaves, nanoseconds. None: not stated, and the
    /// accuracy is then unknown even while locked (the lock limit bounds
    /// the card's clock against the pulse, not against UTC).
    pub receiver_accuracy_ns: Option<f64>,
}

/// The phase error, nanoseconds, the clock can have gathered `since` the
/// lock: the lock limit plus the stated holdover drift times the time.
/// None when no drift is stated. It bounds the clock against the
/// reference it was locked to (the GNSS pulse), not against UTC: the
/// receiver's own error is excluded here, as AES67's holdover
/// specification is about drift from the lock; the accuracy adds it
/// separately.
pub fn holdover_budget_ns(since: Duration, osc: &Oscillator, policy: &Policy) -> Option<f64> {
    let ppb = osc
        .holdover_drift_ppb
        .filter(|p| p.is_finite() && *p > 0.0)?;
    Some(policy.lock_limit_ns as f64 + ppb * since.as_secs_f64())
}

/// Whether the clock is within its holdover specification `since` the
/// lock: inside `holdover_s` and with the budget within
/// [`AES67_HOLDOVER_NS`].
pub fn within_holdover(since: Duration, osc: &Oscillator, policy: &Policy) -> bool {
    since <= policy.holdover
        && holdover_budget_ns(since, osc, policy).is_some_and(|b| b <= AES67_HOLDOVER_NS)
}

/// Decides the state from what is seen now, how long ago GNSS was last
/// locked (None: never, or not known), and whether a GNSS sanity alarm
/// holds (`doubted`: GNSS is then not believed, whatever ts2phc says, and
/// the state is [`State::Doubted`]).
pub fn state(
    gnss: Gnss,
    since_lock: Option<Duration>,
    doubted: bool,
    osc: &Oscillator,
    policy: &Policy,
) -> State {
    match gnss {
        Gnss::Absent => State::FreeRunning,
        _ if doubted => State::Doubted(since_lock),
        Gnss::Locked { offset_ns } if offset_ns.unsigned_abs() <= policy.lock_limit_ns => {
            State::Locked
        }
        _ => match since_lock {
            Some(d) if within_holdover(d, osc, policy) => State::Holdover(d),
            Some(d) => State::Degraded(d),
            None => State::FreeRunning,
        },
    }
}

/// The class once out of the holdover specification.
pub fn degraded_class(osc: &Oscillator, policy: &Policy) -> u8 {
    match policy.degradation {
        Degradation::B => 187,
        Degradation::Aes67 => match osc.tolerance_ppm {
            Some(t) if t.is_finite() && t > 0.0 && t <= 1.0 => 150,
            Some(t) if t.is_finite() && t > 0.0 && t <= 10.0 => 158,
            _ => 166,
        },
    }
}

/// The clockAccuracy enumeration (IEEE 1588-2019 Table 5) as (code, bound
/// in nanoseconds), finest first.
pub const ACCURACY_TABLE: [(u8, f64); 27] = [
    (0x17, 0.001),
    (0x18, 0.0025),
    (0x19, 0.01),
    (0x1A, 0.025),
    (0x1B, 0.1),
    (0x1C, 0.25),
    (0x1D, 1.0),
    (0x1E, 2.5),
    (0x1F, 10.0),
    (0x20, 25.0),
    (0x21, 100.0),
    (0x22, 250.0),
    (0x23, 1_000.0),
    (0x24, 2_500.0),
    (0x25, 10_000.0),
    (0x26, 25_000.0),
    (0x27, 100_000.0),
    (0x28, 250_000.0),
    (0x29, 1_000_000.0),
    (0x2A, 2_500_000.0),
    (0x2B, 10_000_000.0),
    (0x2C, 25_000_000.0),
    (0x2D, 100_000_000.0),
    (0x2E, 250_000_000.0),
    (0x2F, 1_000_000_000.0),
    (0x30, 10_000_000_000.0),
    (0x31, f64::INFINITY),
];

/// clockAccuracy "unknown".
pub const ACCURACY_UNKNOWN: u8 = 0xFE;
/// offsetScaledLogVariance "not computed".
pub const VARIANCE_UNKNOWN: u16 = 0xFFFF;

/// The smallest clockAccuracy whose bound covers `bound_ns`.
pub fn accuracy_for(bound_ns: f64) -> u8 {
    if !bound_ns.is_finite() || bound_ns < 0.0 {
        return ACCURACY_UNKNOWN;
    }
    ACCURACY_TABLE
        .iter()
        .find(|(_, b)| bound_ns <= *b)
        .map(|(c, _)| *c)
        .unwrap_or(0x31)
}

/// The bound, nanoseconds, of a clockAccuracy code; None when unknown or
/// reserved.
pub fn accuracy_bound_ns(code: u8) -> Option<f64> {
    ACCURACY_TABLE
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, b)| *b)
}

/// offsetScaledLogVariance of a PTP variance in s² (IEEE 1588-2019
/// 7.6.3.3): log2, times 2^8, plus 0x8000, clamped to 0..=0xFFFE.
pub fn scaled_log_variance(variance_s2: f64) -> u16 {
    if variance_s2.is_nan() || variance_s2 <= 0.0 || variance_s2.is_infinite() {
        return VARIANCE_UNKNOWN;
    }
    // Rounded up: never a smaller (better) figure than the variance.
    let scaled = (variance_s2.log2() * 256.0).ceil() + 32768.0;
    scaled.clamp(0.0, 65534.0) as u16
}

/// The PTP variance (s²) of an oscillator: τ²/3 · σy²(τ) (Equation 4), plus
/// the timestamping noise squared. None when no Allan deviation is stated.
pub fn ptp_variance(osc: &Oscillator) -> Option<f64> {
    let adev = osc.adev?;
    if adev.is_nan() || adev <= 0.0 || osc.adev_tau.is_nan() || osc.adev_tau <= 0.0 {
        return None;
    }
    let tau = osc.adev_tau;
    let noise = osc.timestamp_noise_ns.unwrap_or(0.0) * 1e-9;
    Some(tau * tau / 3.0 * adev * adev + noise * noise)
}

/// The honest quality, and why.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Honest {
    /// The state it follows from.
    pub state: State,
    /// What to announce.
    pub quality: ClockQuality,
    /// timeTraceable: locked to GNSS, or in holdover from it within the
    /// holdover specification.
    pub time_traceable: bool,
    /// timeSource: 0x20 GNSS while locked or in holdover, else 0xA0
    /// internal oscillator (doubted GNSS included).
    pub time_source: u8,
}

/// The quality to announce in `state` with `osc` and `policy`.
pub fn honest(state: State, osc: &Oscillator, policy: &Policy) -> Honest {
    let variance = ptp_variance(osc)
        .map(scaled_log_variance)
        .unwrap_or(VARIANCE_UNKNOWN);
    let (class, accuracy, traceable) = match state {
        State::Locked => {
            let accuracy = match policy.receiver_accuracy_ns {
                Some(r) => accuracy_for(policy.lock_limit_ns as f64 + r),
                None => ACCURACY_UNKNOWN,
            };
            (6, accuracy, true)
        }
        State::Holdover(since) => (7, holdover_accuracy(since, osc, policy), true),
        State::Degraded(since) => (
            degraded_class(osc, policy),
            holdover_accuracy(since, osc, policy),
            false,
        ),
        // Doubted: nothing about the error is known, since the card's
        // clock follows a GNSS that is not believed.
        State::Doubted(Some(_)) => (degraded_class(osc, policy), ACCURACY_UNKNOWN, false),
        State::Doubted(None) | State::FreeRunning => (248, ACCURACY_UNKNOWN, false),
    };
    Honest {
        state,
        quality: ClockQuality {
            class,
            accuracy,
            variance,
        },
        time_traceable: traceable,
        time_source: if traceable { 0x20 } else { 0xA0 },
    }
}

/// The accuracy `since` the lock: the lock limit, the receiver's figure
/// and the stated drift; unknown when either figure is not stated.
fn holdover_accuracy(since: Duration, osc: &Oscillator, policy: &Policy) -> u8 {
    match (
        policy.receiver_accuracy_ns,
        holdover_budget_ns(since, osc, policy),
    ) {
        (Some(r), Some(b)) => accuracy_for(b + r),
        _ => ACCURACY_UNKNOWN,
    }
}

/// Names a clockAccuracy for people: "within 100 ns", "unknown".
pub fn accuracy_text(code: u8) -> String {
    match accuracy_bound_ns(code) {
        Some(b) if b.is_infinite() => "worse than 10 s".into(),
        Some(b) if b >= 1e9 => format!("within {} s", b / 1e9),
        Some(b) if b >= 1e6 => format!("within {} ms", b / 1e6),
        Some(b) if b >= 1e3 => format!("within {} us", b / 1e3),
        Some(b) if b >= 1.0 => format!("within {b} ns"),
        Some(b) => format!("within {} ps", b * 1e3),
        None if code == ACCURACY_UNKNOWN => "unknown".into(),
        None => format!("0x{code:02x} (reserved or profile-defined)"),
    }
}

/// Names a clockClass for people.
pub fn class_text(class: u8) -> &'static str {
    match class {
        6 => "locked to a primary reference (GNSS)",
        7 => "holdover, within its limit",
        13 => "locked to an application-specific source",
        14 => "holdover from an application-specific source",
        52 => "out of holdover specification (degradation A)",
        187 => "out of holdover specification (degradation B)",
        150 => "out of holdover, free running within 1 ppm (AES67 Table A.2)",
        158 => "out of holdover, free running within 10 ppm (AES67 Table A.2)",
        166 => "out of holdover, free running, tolerance unspecified (AES67 Table A.2)",
        58 | 193 => "holdover from an application-specific source, beyond its limit",
        135 | 140 | 160 | 165 => "a profile's degraded class",
        248 => "default: free running, no traceable source",
        255 => "follower only",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POLICY: Policy = Policy {
        lock_limit_ns: 100,
        holdover: Duration::from_secs(300),
        degradation: Degradation::B,
        receiver_accuracy_ns: Some(20.0),
    };

    fn tcxo() -> Oscillator {
        Oscillator {
            kind: OscillatorKind::Tcxo,
            adev: None,
            adev_tau: 1.0,
            timestamp_noise_ns: None,
            holdover_drift_ppb: None,
            tolerance_ppm: None,
        }
    }

    /// A TCXO with a stated holdover drift of 10 ppb: from the 100 ns lock
    /// limit, (520.83 - 100) / 10 = 42.08 s inside the AES67 bound.
    fn stated() -> Oscillator {
        Oscillator {
            holdover_drift_ppb: Some(10.0),
            ..tcxo()
        }
    }

    #[test]
    fn the_standards_own_example_of_the_variance_representation() {
        // IEEE 1588-2019 7.6.3.3 NOTE 1: 1.414 x 2^-73 s² gives 0x3780.
        let v = std::f64::consts::SQRT_2 * 2f64.powi(-73);
        assert_eq!(scaled_log_variance(v), 0x3780);
        // NOTE 2: the smallest is 2^-128, 0x0000.
        assert_eq!(scaled_log_variance(2f64.powi(-128)), 0x0000);
        assert_eq!(scaled_log_variance(0.0), VARIANCE_UNKNOWN);
        assert_eq!(scaled_log_variance(f64::NAN), VARIANCE_UNKNOWN);
        assert_eq!(scaled_log_variance(1e300), 0xFFFE);
    }

    #[test]
    fn variance_from_an_allan_deviation() {
        let mut o = tcxo();
        assert_eq!(ptp_variance(&o), None);
        o.adev = Some(1e-10);
        // τ²/3 · σ² = 1/3 · 1e-20
        let v = ptp_variance(&o).unwrap();
        assert!((v - 1e-20 / 3.0).abs() < 1e-30);
        assert_eq!(scaled_log_variance(v), 0x3BFA);
        o.timestamp_noise_ns = Some(8.0);
        // (8 ns)² = 6.4e-17 dominates
        assert!(scaled_log_variance(ptp_variance(&o).unwrap()) > 0x3BFA);
        o.adev_tau = 0.0;
        assert_eq!(ptp_variance(&o), None);
    }

    #[test]
    fn accuracy_codes_cover_their_bound() {
        assert_eq!(accuracy_for(100.0), 0x21);
        assert_eq!(accuracy_for(100.1), 0x22);
        assert_eq!(accuracy_for(0.0), 0x17);
        assert_eq!(accuracy_for(30e9), 0x31);
        assert_eq!(accuracy_for(f64::NAN), ACCURACY_UNKNOWN);
        assert_eq!(accuracy_for(-1.0), ACCURACY_UNKNOWN);
        assert_eq!(accuracy_text(0x21), "within 100 ns");
        assert_eq!(accuracy_text(0x27), "within 100 us");
        assert_eq!(accuracy_text(0xFE), "unknown");
        assert_eq!(accuracy_text(0x31), "worse than 10 s");
    }

    #[test]
    fn locked_holdover_and_free_running() {
        let o = stated();
        let st = |g, since, doubted| state(g, since, doubted, &o, &POLICY);
        assert_eq!(
            st(Gnss::Locked { offset_ns: -40 }, None, false),
            State::Locked
        );
        // Locked but out of the limit is not locked; never locked before.
        assert_eq!(
            st(Gnss::Locked { offset_ns: 250 }, None, false),
            State::FreeRunning
        );
        let s60 = Some(Duration::from_secs(20));
        assert_eq!(
            st(Gnss::NoPulse, s60, false),
            State::Holdover(Duration::from_secs(20))
        );
        assert_eq!(st(Gnss::Unknown, None, false), State::FreeRunning);
        // A clock with no receiver never claims holdover.
        assert_eq!(
            st(Gnss::Absent, Some(Duration::from_secs(1)), false),
            State::FreeRunning
        );
        // A doubted lock is not a lock, nor holdover: ts2phc still
        // steers from the doubted GNSS.
        let two = Some(Duration::from_secs(2));
        assert_eq!(
            st(Gnss::Locked { offset_ns: 3 }, two, true),
            State::Doubted(two)
        );
        assert_eq!(st(Gnss::NoPulse, two, true), State::Doubted(two));
        assert_eq!(
            st(Gnss::Locked { offset_ns: 3 }, None, true),
            State::Doubted(None)
        );
        // No receiver: nothing to doubt.
        assert_eq!(st(Gnss::Absent, two, true), State::FreeRunning);
        let mut o2 = o;
        o2.holdover_drift_ppb = Some(1.0);
        let pol = Policy {
            receiver_accuracy_ns: Some(0.0),
            ..POLICY
        };
        let h = honest(State::Doubted(two), &o2, &pol);
        assert_eq!((h.quality.class, h.quality.accuracy), (187, 0xFE));
        assert!(!h.time_traceable);
        assert_eq!(h.time_source, 0xA0);
        let h = honest(State::Doubted(None), &o2, &pol);
        assert_eq!((h.quality.class, h.quality.accuracy), (248, 0xFE));
    }

    #[test]
    fn class_7_ends_where_the_drift_budget_passes_the_aes67_bound() {
        assert!((AES67_HOLDOVER_NS - 520.833).abs() < 0.001);
        let o = stated();
        let st = |secs: u64| {
            state(
                Gnss::NoPulse,
                Some(Duration::from_secs(secs)),
                false,
                &o,
                &POLICY,
            )
        };
        // 100 + 10 x 42 = 520 ns: inside. 43 s: 530 ns, outside.
        assert_eq!(st(42), State::Holdover(Duration::from_secs(42)));
        assert_eq!(st(43), State::Degraded(Duration::from_secs(43)));
        assert_eq!(
            holdover_budget_ns(Duration::from_secs(43), &o, &POLICY),
            Some(530.0)
        );
        // A slow enough drift is still cut at holdover_s.
        let slow = Oscillator {
            holdover_drift_ppb: Some(0.001),
            ..tcxo()
        };
        let at = |secs| {
            state(
                Gnss::NoPulse,
                Some(Duration::from_secs(secs)),
                false,
                &slow,
                &POLICY,
            )
        };
        assert_eq!(at(300), State::Holdover(Duration::from_secs(300)));
        assert_eq!(at(301), State::Degraded(Duration::from_secs(301)));
        // No drift stated: no budget can be shown, so no 7 at all.
        assert_eq!(
            state(
                Gnss::NoPulse,
                Some(Duration::from_secs(1)),
                false,
                &tcxo(),
                &POLICY
            ),
            State::Degraded(Duration::from_secs(1))
        );
        // A lock limit above the bound never allows 7.
        let wide = Policy {
            lock_limit_ns: 600,
            ..POLICY
        };
        assert_eq!(
            state(Gnss::NoPulse, Some(Duration::ZERO), false, &o, &wide),
            State::Degraded(Duration::ZERO)
        );
    }

    #[test]
    fn the_class_after_holdover() {
        let mut o = tcxo();
        assert_eq!(degraded_class(&o, &POLICY), 187);
        let aes = Policy {
            degradation: Degradation::Aes67,
            ..POLICY
        };
        assert_eq!(degraded_class(&o, &aes), 166);
        o.tolerance_ppm = Some(10.0);
        assert_eq!(degraded_class(&o, &aes), 158);
        o.tolerance_ppm = Some(1.5);
        assert_eq!(degraded_class(&o, &aes), 158);
        o.tolerance_ppm = Some(1.0001);
        assert_eq!(degraded_class(&o, &aes), 158);
        o.tolerance_ppm = Some(10.01);
        assert_eq!(degraded_class(&o, &aes), 166);
        o.tolerance_ppm = Some(1.0);
        assert_eq!(degraded_class(&o, &aes), 150);
        o.tolerance_ppm = Some(0.5);
        assert_eq!(degraded_class(&o, &aes), 150);
        // B ignores the tolerance.
        assert_eq!(degraded_class(&o, &POLICY), 187);
        let h = honest(State::Degraded(Duration::from_secs(600)), &o, &aes);
        assert_eq!(h.quality.class, 150);
        assert!(!h.time_traceable);
        assert_eq!(h.time_source, 0xA0);
    }

    #[test]
    fn honest_quality_in_each_state() {
        let mut o = tcxo();
        // The lock limit (100 ns) plus the receiver's stated 20 ns.
        let h = honest(State::Locked, &o, &POLICY);
        assert_eq!(
            h.quality,
            ClockQuality {
                class: 6,
                accuracy: 0x22,
                variance: VARIANCE_UNKNOWN
            }
        );
        // No receiver figure: locked, but accuracy unknown.
        let unstated = Policy {
            receiver_accuracy_ns: None,
            ..POLICY
        };
        let h0 = honest(State::Locked, &o, &unstated);
        assert_eq!((h0.quality.class, h0.quality.accuracy), (6, 0xFE));
        assert!(h.time_traceable);
        assert_eq!(h.time_source, 0x20);

        // Holdover with no stated drift: accuracy unknown.
        let h = honest(State::Holdover(Duration::from_secs(60)), &o, &POLICY);
        assert_eq!((h.quality.class, h.quality.accuracy), (7, 0xFE));
        // With a stated drift of 50 ppb, 60 s gathers 3000 ns: 3120 ns in all.
        o.holdover_drift_ppb = Some(50.0);
        let h = honest(State::Holdover(Duration::from_secs(60)), &o, &POLICY);
        assert_eq!(h.quality.accuracy, 0x25);
        // 1 s: 170 ns.
        let h = honest(State::Holdover(Duration::from_secs(1)), &o, &POLICY);
        assert_eq!(h.quality.accuracy, 0x22);
        assert!(h.time_traceable);
        // No receiver figure: unknown in holdover too.
        let h = honest(State::Holdover(Duration::from_secs(1)), &o, &unstated);
        assert_eq!(h.quality.accuracy, 0xFE);
        // Out of specification: 187, the accuracy still from the drift.
        let h = honest(State::Degraded(Duration::from_secs(60)), &o, &POLICY);
        assert_eq!((h.quality.class, h.quality.accuracy), (187, 0x25));
        assert!(!h.time_traceable);

        let h = honest(State::FreeRunning, &o, &POLICY);
        assert_eq!((h.quality.class, h.quality.accuracy), (248, 0xFE));
        assert!(!h.time_traceable);
        assert_eq!(h.time_source, 0xA0);
    }
}
