// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A reference clock as a source, with no I/O: samples of a reference
//! against the local clock (a card's clock read against the system
//! clock, a pulse per second, a GNSS receiver's time) go through a clock
//! filter of their own and come out as a stratum 0 candidate, so the
//! system serves at stratum 1 with it as system peer.
//!
//! A gated reference clock is a candidate only while a grant is live
//! ([`Refclock::grant`]): Anyway Clock's `serve` grants the card's clock
//! only while its GNSS state is locked, for 90 s at a time, so a stopped
//! or hung `serve` lets the grant run out (design: "The gate").
//!
//! A pulse per second gives only the phase of the second: its offset is
//! taken to the nearest second, and it is a candidate only while the
//! caller says the local clock is within [`PPS_LOCK_S`] of the right
//! second (from the other sources).

use crate::MAXDISP;
use crate::filter::{ClockFilter, Estimate};
use crate::packet::{Leap, ReferenceId};
use crate::select::Candidate;
use crate::source::Unfit;
use crate::system::PeerVars;
use crate::time::{Timestamp, log2_seconds};

/// How close the local clock must be to the right second for a pulse
/// per second to be numbered, s.
pub const PPS_LOCK_S: f64 = 0.4;
/// A reference clock with no sample for this many of its intervals is
/// not a candidate.
pub const STALE_INTERVALS: f64 = 8.0;

/// What kind of reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefclockKind {
    /// A full time (a card's clock, a receiver's time).
    Time,
    /// The phase of a pulse per second only.
    Pps,
}

/// Settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RefclockConfig {
    /// The reference ID it serves under (RFC 9748 section 3: upper-case
    /// letters and digits; GNSS, PPS, PHC).
    pub reference_id: ReferenceId,
    /// What kind.
    pub kind: RefclockKind,
    /// Its precision exponent.
    pub precision: i8,
    /// Seconds between samples.
    pub interval_s: f64,
    /// A candidate only while granted.
    pub gated: bool,
}

/// One reference clock.
#[derive(Clone, Debug)]
pub struct Refclock {
    cfg: RefclockConfig,
    filter: ClockFilter,
    error_s: f64,
    leap: Leap,
    last_s: Option<f64>,
    grant_until_s: Option<f64>,
}

impl Refclock {
    /// A reference clock with these settings.
    pub fn new(cfg: RefclockConfig) -> Self {
        Refclock {
            cfg,
            filter: ClockFilter::new(log2_seconds(cfg.precision)),
            error_s: MAXDISP,
            leap: Leap::None,
            last_s: None,
            grant_until_s: None,
        }
    }

    /// Its settings.
    pub fn config(&self) -> RefclockConfig {
        self.cfg
    }

    /// A sample at `now_s`: the reference less the local clock, s
    /// (server less local, as NTP's theta), with the reference's own
    /// stated error (its root dispersion), s, and the leap second it
    /// announces. A pulse's offset is taken to the nearest second.
    pub fn add(&mut self, offset_s: f64, error_s: f64, leap: Leap, now_s: f64) -> Option<Estimate> {
        let offset_s = match self.cfg.kind {
            RefclockKind::Time => offset_s,
            RefclockKind::Pps => offset_s - offset_s.round(),
        };
        self.error_s = error_s.max(0.0);
        self.leap = leap;
        self.last_s = Some(now_s);
        // The delay of a reference read on this machine is nil.
        self.filter.add(offset_s, 0.0, 0.0, now_s)
    }

    /// The local clock was stepped: the samples say nothing any more.
    pub fn reset(&mut self) {
        self.filter.clear();
        self.last_s = None;
    }

    /// Lets it be a candidate until `until_s` (a gated clock).
    pub fn grant(&mut self, until_s: f64) {
        self.grant_until_s = Some(until_s);
    }

    /// Takes the grant away.
    pub fn revoke(&mut self) {
        self.grant_until_s = None;
    }

    /// Whether a grant is live at `now_s` (always true when not gated).
    pub fn granted(&self, now_s: f64) -> bool {
        !self.cfg.gated || self.grant_until_s.is_some_and(|t| now_s < t)
    }

    /// The filter's last estimate.
    pub fn estimate(&self) -> Option<Estimate> {
        self.filter.estimate()
    }

    /// The reference's own stated error and the filter's jitter, s: how far
    /// it should be from another that is right. Without the filter's
    /// dispersion, which is seconds at first, and with no more than 1 ms of
    /// jitter: a clock that jumps would excuse itself with either.
    pub fn stated_error_s(&self) -> Option<f64> {
        Some(self.error_s + self.estimate()?.jitter_s.min(1e-3))
    }

    /// The clock was moved ahead by `by_s` by steering it, give
    /// or take `within_s`.
    pub fn slewed(&mut self, by_s: f64, within_s: f64) {
        self.filter.slewed(by_s, within_s);
    }

    /// The samples kept, newest first.
    pub fn stages(&self) -> [crate::filter::Stage; crate::filter::NSTAGE] {
        *self.filter.stages()
    }

    /// The newest sample, if the newest stage holds one.
    pub fn newest(&self) -> Option<crate::filter::Stage> {
        self.filter.newest()
    }

    /// Root distance at `now_s`: its stated error, the filter's dispersion
    /// and jitter.
    pub fn root_distance_s(&self, now_s: f64) -> Option<f64> {
        let e = self.estimate()?;
        Some(self.error_s + e.dispersion_at(now_s) + e.jitter_s)
    }

    /// As candidate `id` at `now_s`; `numbered` says whether the local
    /// clock is known to be within [`PPS_LOCK_S`] of the right second
    /// (used for a pulse per second only).
    pub fn candidate(&self, id: usize, now_s: f64, numbered: bool) -> Result<Candidate, Unfit> {
        if !self.granted(now_s) {
            return Err(Unfit::Stopped);
        }
        let Some(e) = self.estimate() else {
            return Err(Unfit::NoData);
        };
        if self
            .last_s
            .is_none_or(|t| now_s - t > STALE_INTERVALS * self.cfg.interval_s)
        {
            return Err(Unfit::Unreachable);
        }
        if self.cfg.kind == RefclockKind::Pps && !numbered {
            return Err(Unfit::NoData);
        }
        Ok(Candidate {
            id,
            offset_s: e.offset_s,
            root_distance_s: self.root_distance_s(now_s).unwrap_or(MAXDISP),
            jitter_s: e.jitter_s,
            stratum: 0,
        })
    }

    /// Its variables for the system process at `now_s`.
    pub fn vars(&self, now_s: f64, reference_time: Timestamp) -> Option<PeerVars> {
        let e = self.estimate()?;
        Some(PeerVars {
            leap: self.leap,
            stratum: 0,
            root_delay_s: 0.0,
            root_dispersion_s: self.error_s,
            delay_s: 0.0,
            dispersion_s: e.dispersion_at(now_s),
            jitter_s: e.jitter_s,
            at_s: e.at_s,
            sample_at_s: e.sample_at_s,
            reference_id: self.cfg.reference_id,
            reference_time,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(kind: RefclockKind, gated: bool) -> RefclockConfig {
        RefclockConfig {
            reference_id: ReferenceId::from_ascii("GNSS").unwrap(),
            kind,
            precision: -24,
            interval_s: 1.0,
            gated,
        }
    }

    #[test]
    fn a_gated_clock_is_a_candidate_only_while_granted() {
        let mut r = Refclock::new(cfg(RefclockKind::Time, true));
        for k in 0..8 {
            r.add(1e-6, 1e-7, Leap::None, k as f64);
        }
        assert_eq!(r.candidate(0, 8.0, true), Err(Unfit::Stopped));
        r.grant(98.0);
        let c = r.candidate(0, 8.0, true).unwrap();
        assert_eq!(c.stratum, 0);
        assert!(c.root_distance_s < 1e-3);
        // Silent past eight intervals: stale.
        assert_eq!(r.candidate(0, 20.0, true), Err(Unfit::Unreachable));
        r.add(1e-6, 1e-7, Leap::None, 99.0);
        assert_eq!(
            r.candidate(0, 99.0, true),
            Err(Unfit::Stopped),
            "grant ran out"
        );
    }

    #[test]
    fn a_pulse_is_numbered_to_the_nearest_second() {
        let mut r = Refclock::new(cfg(RefclockKind::Pps, false));
        let e = r.add(3.000_002, 0.0, Leap::None, 0.0).unwrap();
        assert!((e.offset_s - 0.000_002).abs() < 1e-9);
        assert_eq!(r.candidate(0, 0.5, false), Err(Unfit::NoData));
        assert!(r.candidate(0, 0.5, true).is_ok());
    }
}
