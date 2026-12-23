// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The clock filter of one source (RFC 5905 section 10), with no I/O.
//!
//! Eight stages of (offset, delay, dispersion, time of arrival), newest
//! first, each starting as the dummy tuple (0, MAXDISP, MAXDISP, 0). A
//! stage's dispersion grows at PHI from the time it arrived. On each new
//! tuple the stages are sorted by delay; the least-delay stage gives the
//! offset and delay, the peer dispersion is the sum of the sorted
//! dispersions weighted 1/2, 1/4, ... 1/256, and the jitter is the RMS
//! difference between the first offset and the others (over the valid
//! stages, at least the precision). If the least-delay stage is not newer
//! than the one used last, no new estimate is given (section 10: "the
//! routine exits without affecting the current peer variables").
//!
//! A departure, on by default ([`ClockFilter::set_refresh`]): the peer
//! dispersion and jitter still follow every sample then. Read to the
//! letter, a first sample that happens to have the least delay keeps its
//! dispersion of nearly 8 s (seven dummies), and the source stays past
//! MAXDIST until that sample leaves the filter, eight polls on. (The
//! RFC's Appendix A, which is not normative, computes them every time.)
//!
//! The jitter is computed as the RMS average the text of section 10
//! describes, sqrt(sum / (n - 1)).

use crate::{MAXDISP, PHI};

/// The number of stages (RFC 5905 section 10: an 8-stage shift register).
pub const NSTAGE: usize = 8;

/// One stage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stage {
    /// Offset theta, s (server less local).
    pub offset_s: f64,
    /// Round-trip delay delta, s.
    pub delay_s: f64,
    /// Dispersion epsilon at `at_s`, s.
    pub dispersion_s: f64,
    /// Time of arrival on the seconds counter, s.
    pub at_s: f64,
    /// Whether it came from the network (not the dummy).
    pub valid: bool,
}

impl Stage {
    /// The dummy tuple (0, MAXDISP, MAXDISP, 0).
    pub const DUMMY: Stage = Stage {
        offset_s: 0.0,
        delay_s: MAXDISP,
        dispersion_s: MAXDISP,
        at_s: 0.0,
        valid: false,
    };

    /// Its dispersion at `now_s`: it grows at PHI.
    pub fn dispersion_at(&self, now_s: f64) -> f64 {
        if self.valid {
            (self.dispersion_s + PHI * (now_s - self.at_s).max(0.0)).min(MAXDISP)
        } else {
            MAXDISP
        }
    }
}

/// What the filter gives: the peer variables of section 10, Figure 19.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Estimate {
    /// Offset theta, s.
    pub offset_s: f64,
    /// Delay delta, s.
    pub delay_s: f64,
    /// Peer dispersion epsilon at `at_s`, s.
    pub dispersion_s: f64,
    /// Jitter psi, s.
    pub jitter_s: f64,
    /// When it was made: what the dispersion grows from.
    pub at_s: f64,
    /// The arrival time of the sample it came from (p.t of section 10).
    pub sample_at_s: f64,
}

impl Estimate {
    /// The peer dispersion at `now_s`: it grows at PHI (section 10).
    pub fn dispersion_at(&self, now_s: f64) -> f64 {
        (self.dispersion_s + PHI * (now_s - self.at_s).max(0.0)).min(MAXDISP)
    }
}

/// The filter.
#[derive(Clone, Debug)]
pub struct ClockFilter {
    stages: [Stage; NSTAGE],
    precision_s: f64,
    last_used_at_s: Option<f64>,
    estimate: Option<Estimate>,
    refresh: bool,
}

impl ClockFilter {
    /// An empty filter (all dummies) for a system of precision
    /// `precision_s` (the jitter's floor).
    pub fn new(precision_s: f64) -> Self {
        ClockFilter {
            stages: [Stage::DUMMY; NSTAGE],
            precision_s,
            last_used_at_s: None,
            estimate: None,
            refresh: true,
        }
    }

    /// Whether the dispersion and jitter follow a sample that gives no new
    /// offset (true, the default), or section 10 is kept to the letter.
    pub fn set_refresh(&mut self, refresh: bool) {
        self.refresh = refresh;
    }

    /// Back to all dummies (section 10: after eight polls with nothing,
    /// "the register returns to the initial condition").
    pub fn clear(&mut self) {
        self.stages = [Stage::DUMMY; NSTAGE];
        self.last_used_at_s = None;
        self.estimate = None;
    }

    /// The clock was moved ahead by `by_s` by steering it: every offset kept
    /// is that much less now, give or take `within_s` more than PHI allows
    /// for.
    pub fn slewed(&mut self, by_s: f64, within_s: f64) {
        for s in self.stages.iter_mut().filter(|s| s.valid) {
            s.offset_s -= by_s;
            s.dispersion_s += within_s;
        }
        if let Some(e) = &mut self.estimate {
            e.offset_s -= by_s;
            e.dispersion_s += within_s;
        }
    }

    /// Whether the sample to come, `offset_s` give or take `within_s` at
    /// `now_s`, cannot be true together with one kept, each allowed
    /// `its_s` more for the server's own error: then the server's clock was
    /// set in between.
    pub fn contradicted_by(&self, offset_s: f64, within_s: f64, its_s: f64, now_s: f64) -> bool {
        self.stages.iter().filter(|s| s.valid).any(|s| {
            let give = within_s + s.delay_s / 2.0 + s.dispersion_at(now_s) + 2.0 * its_s;
            (offset_s - s.offset_s).abs() > give
        })
    }

    /// Moves what is kept to a new sample that contradicts it
    /// ([`Self::contradicted_by`]): the server's clock was set, or this one
    /// ran off by more than PHI, and one answer does not show which. Either
    /// way the new offset is the one to go by. What they differ by, up to
    /// `most_s`, is added to the dispersion, so that the doubt lasts until
    /// newer samples have taken their place; but the server stays fit to
    /// use, or a clock that runs off would lose all of its servers at once,
    /// again and again, and with them what would correct it.
    pub fn move_to(&mut self, offset_s: f64, delay_s: f64, most_s: f64) {
        for s in self.stages.iter_mut().filter(|s| s.valid) {
            s.dispersion_s += (offset_s - s.offset_s).abs().min(most_s);
            s.offset_s = offset_s;
            // (Of the least delay is then the new one.)
            s.delay_s = s.delay_s.max(delay_s);
        }
    }

    /// The stages, newest first.
    pub fn stages(&self) -> &[Stage; NSTAGE] {
        &self.stages
    }

    /// How many stages hold a sample from the network.
    pub fn valid(&self) -> usize {
        self.stages.iter().filter(|s| s.valid).count()
    }

    /// The newest stage from the network, if the newest stage is one.
    pub fn newest(&self) -> Option<Stage> {
        Some(self.stages[0]).filter(|s| s.valid)
    }

    /// The last estimate given.
    pub fn estimate(&self) -> Option<Estimate> {
        self.estimate
    }

    /// Shifts in a sample that arrived at `at_s` and returns a new
    /// estimate, or `None` when the least-delay stage was used already.
    pub fn add(
        &mut self,
        offset_s: f64,
        delay_s: f64,
        dispersion_s: f64,
        at_s: f64,
    ) -> Option<Estimate> {
        self.shift(Stage {
            offset_s,
            delay_s,
            dispersion_s,
            at_s,
            valid: true,
        });
        self.update(at_s)
    }

    /// Shifts in the dummy tuple, as the poll process does when three
    /// polls pass without an answer (section 13.2); `now_s` is the time.
    pub fn add_dummy(&mut self, now_s: f64) -> Option<Estimate> {
        self.shift(Stage::DUMMY);
        self.update(now_s)
    }

    fn shift(&mut self, s: Stage) {
        self.stages.rotate_right(1);
        self.stages[0] = s;
    }

    fn update(&mut self, now_s: f64) -> Option<Estimate> {
        let mut sorted = self.stages;
        // By delay; the dummies (delay MAXDISP) last, ties by dispersion.
        sorted.sort_by(|a, b| {
            let key = |s: &Stage| if s.valid { s.delay_s } else { f64::INFINITY };
            key(a)
                .total_cmp(&key(b))
                .then(a.dispersion_at(now_s).total_cmp(&b.dispersion_at(now_s)))
        });
        let first = sorted[0];
        if !first.valid {
            return None;
        }
        let dispersion: f64 = sorted
            .iter()
            .enumerate()
            .map(|(i, s)| s.dispersion_at(now_s) / f64::powi(2.0, i as i32 + 1))
            .sum();
        let valid: Vec<&Stage> = sorted.iter().filter(|s| s.valid).collect();
        let n = valid.len();
        let jitter = if n > 1 {
            let ss: f64 = valid[1..]
                .iter()
                .map(|s| (first.offset_s - s.offset_s).powi(2))
                .sum();
            (ss / (n - 1) as f64).sqrt()
        } else {
            0.0
        }
        .max(self.precision_s);
        if self.last_used_at_s.is_some_and(|t| first.at_s <= t) {
            // The departure from section 10 (module documentation). Held as
            // of the estimate's own time.
            if let Some(e) = self.estimate.as_mut().filter(|_| self.refresh) {
                e.dispersion_s = (dispersion - PHI * (now_s - e.at_s)).max(0.0);
                e.jitter_s = jitter;
            }
            return None;
        }
        self.last_used_at_s = Some(first.at_s);
        // The dispersion is that of `now_s`; held as of `now_s`.
        let e = Estimate {
            offset_s: first.offset_s,
            delay_s: first.delay_s,
            dispersion_s: dispersion,
            jitter_s: jitter,
            at_s: now_s,
            sample_at_s: first.at_s,
        };
        self.estimate = Some(e);
        Some(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sample_that_is_not_the_least_delay_still_lowers_the_dispersion() {
        let mut f = ClockFilter::new(1e-6);
        assert!(f.add(0.001, 0.001, 0.0, 0.0).is_some());
        let before = f.estimate().unwrap().dispersion_at(2.0);
        assert!(before > 7.0, "seven dummies: {before}");
        // Longer delays: the first sample stays the least-delay one.
        for i in 1..4 {
            assert_eq!(f.add(0.001, 0.002, 0.0, 2.0 * f64::from(i)), None);
        }
        let after = f.estimate().unwrap().dispersion_at(6.0);
        assert!(after < 1.1, "four samples: {after}");

        // Section 10 to the letter: nothing changes but the ageing.
        let mut f = ClockFilter::new(1e-6);
        f.set_refresh(false);
        assert!(f.add(0.001, 0.001, 0.0, 0.0).is_some());
        for i in 1..4 {
            assert_eq!(f.add(0.001, 0.002, 0.0, 2.0 * f64::from(i)), None);
        }
        assert!(f.estimate().unwrap().dispersion_at(6.0) > 7.0);
    }

    #[test]
    fn empty_is_nearly_maxdisp_and_gives_nothing() {
        let mut f = ClockFilter::new(1e-6);
        assert_eq!(f.add_dummy(10.0), None);
        assert_eq!(f.valid(), 0);
    }

    #[test]
    fn each_sample_halves_the_dispersion_about() {
        let mut f = ClockFilter::new(1e-6);
        let mut last = MAXDISP;
        for k in 0..4 {
            let e = f.add(0.001, 0.010, 0.0, 64.0 * k as f64).unwrap();
            assert!(e.dispersion_s < last * 0.51, "{k}: {}", e.dispersion_s);
            last = e.dispersion_s;
        }
        // After the fourth, a little under 1 s (section 10, note (c)).
        assert!(last < 1.0 && last > 0.9, "{last}");
    }

    #[test]
    fn the_least_delay_sample_wins_and_jitter_is_rms() {
        let mut f = ClockFilter::new(1e-9);
        f.add(0.004, 0.030, 0.0, 0.0).unwrap();
        // Less delay: taken.
        let e = f.add(0.001, 0.010, 0.0, 16.0).unwrap();
        assert_eq!((e.offset_s, e.delay_s), (0.001, 0.010));
        let j = ((0.001f64 - 0.004).powi(2) / 1.0).sqrt();
        assert!((e.jitter_s - j).abs() < 1e-12);
        // More delay, newer: the least-delay stage is the one used last,
        // so no new estimate (section 10).
        assert_eq!(f.add(0.009, 0.050, 0.0, 32.0), None);
        assert_eq!(f.estimate().unwrap().offset_s, 0.001);
    }

    #[test]
    fn old_samples_fall_out_after_eight() {
        let mut f = ClockFilter::new(1e-9);
        f.add(0.5, 0.001, 0.0, 0.0).unwrap();
        for k in 1..=8 {
            f.add(0.0, 0.002, 0.0, k as f64).ok_or(()).ok();
        }
        assert!(f.stages().iter().all(|s| s.offset_s == 0.0));
        assert_eq!(f.estimate().unwrap().offset_s, 0.0);
    }

    #[test]
    fn dispersion_grows_at_phi() {
        let mut f = ClockFilter::new(1e-9);
        let e = f.add(0.0, 0.001, 0.001, 0.0).unwrap();
        let later = e.dispersion_at(1000.0);
        assert!((later - e.dispersion_s - PHI * 1000.0).abs() < 1e-12);
    }

    #[test]
    fn dummies_push_it_back_out() {
        let mut f = ClockFilter::new(1e-9);
        for k in 0..8 {
            f.add(0.0, 0.001, 0.0, k as f64);
        }
        for k in 0..8 {
            f.add_dummy(100.0 + k as f64);
        }
        assert_eq!(f.valid(), 0);
    }

    #[test]
    fn jitter_is_at_least_the_precision() {
        let mut f = ClockFilter::new(2e-6);
        let e = f.add(0.0, 0.001, 0.0, 0.0).unwrap();
        assert_eq!(e.jitter_s, 2e-6);
    }
}
