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
//! - **clockClass** (IEEE 1588-2019 Table 4): 6 while locked to GNSS, 7 in
//!   holdover within its stated limit after a lock, 248 otherwise.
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
    /// Lost GNSS this long ago, still within the holdover limit.
    Holdover(Duration),
    /// Neither: free running (or never locked).
    FreeRunning,
}

impl State {
    /// A label for metrics.
    pub fn label(self) -> &'static str {
        match self {
            State::Locked => "locked",
            State::Holdover(_) => "holdover",
            State::FreeRunning => "free_running",
        }
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            State::Locked => f.write_str("locked to GNSS"),
            State::Holdover(d) => write!(f, "holdover, {} s since lock", d.as_secs()),
            State::FreeRunning => f.write_str("free running"),
        }
    }
}

/// The figures that turn evidence into a state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Policy {
    /// The servo offset bound, nanoseconds, within which GNSS counts as
    /// locked.
    pub lock_limit_ns: u64,
    /// How long after losing lock the clock may say holdover (class 7).
    pub holdover: Duration,
    /// The receiver's stated pulse error against UTC plus what the antenna
    /// cable correction leaves, nanoseconds. None: not stated, and the
    /// accuracy is then unknown even while locked (the lock limit bounds
    /// the card's clock against the pulse, not against UTC).
    pub receiver_accuracy_ns: Option<f64>,
}

/// Decides the state from what is seen now and how long ago GNSS was last
/// locked (None: never, or not known).
pub fn state(gnss: Gnss, since_lock: Option<Duration>, policy: &Policy) -> State {
    match gnss {
        Gnss::Locked { offset_ns } if offset_ns.unsigned_abs() <= policy.lock_limit_ns => {
            State::Locked
        }
        Gnss::Absent => State::FreeRunning,
        _ => match since_lock {
            Some(d) if d <= policy.holdover => State::Holdover(d),
            _ => State::FreeRunning,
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
    /// timeTraceable: locked to GNSS, or in holdover from it.
    pub time_traceable: bool,
    /// timeSource: 0x20 GNSS while it has (or had) a lock, else 0xA0
    /// internal oscillator.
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
        State::Holdover(since) => {
            let accuracy = match (policy.receiver_accuracy_ns, osc.holdover_drift_ppb) {
                (Some(r), Some(ppb)) if ppb > 0.0 => {
                    let drift_ns = ppb * since.as_secs_f64();
                    accuracy_for(policy.lock_limit_ns as f64 + r + drift_ns)
                }
                _ => ACCURACY_UNKNOWN,
            };
            (7, accuracy, true)
        }
        State::FreeRunning => (248, ACCURACY_UNKNOWN, false),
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
        52 | 187 => "holdover, beyond its limit (degradation A)",
        58 | 193 => "holdover from an application-specific source, beyond its limit",
        135 | 140 | 150 | 160 | 165 => "a profile's degraded class",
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
        receiver_accuracy_ns: Some(20.0),
    };

    fn tcxo() -> Oscillator {
        Oscillator {
            kind: OscillatorKind::Tcxo,
            adev: None,
            adev_tau: 1.0,
            timestamp_noise_ns: None,
            holdover_drift_ppb: None,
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
        let locked = state(Gnss::Locked { offset_ns: -40 }, None, &POLICY);
        assert_eq!(locked, State::Locked);
        // Locked but out of the limit is not locked.
        assert_eq!(
            state(Gnss::Locked { offset_ns: 250 }, None, &POLICY),
            State::FreeRunning
        );
        let h = state(Gnss::NoPulse, Some(Duration::from_secs(60)), &POLICY);
        assert_eq!(h, State::Holdover(Duration::from_secs(60)));
        assert_eq!(
            state(Gnss::Unlocked, Some(Duration::from_secs(301)), &POLICY),
            State::FreeRunning
        );
        assert_eq!(state(Gnss::Unknown, None, &POLICY), State::FreeRunning);
        // A clock with no receiver never claims holdover.
        assert_eq!(
            state(Gnss::Absent, Some(Duration::from_secs(1)), &POLICY),
            State::FreeRunning
        );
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

        // Holdover with no stated drift: class 7, accuracy unknown.
        let h = honest(State::Holdover(Duration::from_secs(60)), &o, &POLICY);
        assert_eq!((h.quality.class, h.quality.accuracy), (7, 0xFE));
        // With a stated drift of 50 ppb, 60 s gathers 3000 ns: 3120 ns in all.
        o.holdover_drift_ppb = Some(50.0);
        let h = honest(State::Holdover(Duration::from_secs(60)), &o, &POLICY);
        assert_eq!(h.quality.accuracy, 0x25);
        // 1 s: 170 ns.
        let h = honest(State::Holdover(Duration::from_secs(1)), &o, &POLICY);
        assert_eq!(h.quality.accuracy, 0x22);
        // No receiver figure: unknown in holdover too.
        let h = honest(State::Holdover(Duration::from_secs(1)), &o, &unstated);
        assert_eq!(h.quality.accuracy, 0xFE);

        let h = honest(State::FreeRunning, &o, &POLICY);
        assert_eq!((h.quality.class, h.quality.accuracy), (248, 0xFE));
        assert!(!h.time_traceable);
        assert_eq!(h.time_source, 0xA0);
    }
}
