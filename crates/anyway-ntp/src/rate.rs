// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The rate of the steered clock's crystal, as one source shows it: two of
//! its samples, and by how much the clock was adjusted between them. What
//! the source is off by, as long as it stays that, is in both and drops
//! out; so a server that lies by a constant shows the rate as well as any,
//! where samples of several sources taken for one would show their
//! differences.

/// Two samples closer than this say little of a rate, s.
const LEAST_APART_S: f64 = 16.0;
/// What a sample is never taken to be better than, s, and as a share of
/// its delay.
const LEAST_NOISE_S: f64 = 10e-6;
const LEAST_NOISE_SHARE: f64 = 0.005;
/// A sample this many times noisier than the one kept is not compared, for
/// so long, s.
const NOISIER: f64 = 4.0;
const WAIT_S: f64 = 4096.0;

/// What the clock's adjustment has to be for it to neither gain nor lose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rate {
    /// The adjustment, s/s.
    pub needed: f64,
    /// Its standard deviation, s/s.
    pub std: f64,
}

/// One sample kept.
#[derive(Clone, Copy, Debug)]
struct Kept {
    at_s: f64,
    offset_s: f64,
    std_s: f64,
    adjusted_s: f64,
}

/// Watches one source.
#[derive(Clone, Copy, Debug, Default)]
pub struct Watch(Option<Kept>);

impl Watch {
    /// Forgets (the clock was stepped).
    pub fn clear(&mut self) {
        self.0 = None;
    }

    /// A sample of `offset_s` (server less local) at `now_s`, its
    /// noise `noise_s` (one standard deviation). `adjusted_s` is by how much the clock was adjusted
    /// ahead in all, since any fixed moment.
    pub fn sample(
        &mut self,
        offset_s: f64,
        noise_s: f64,
        delay_s: f64,
        adjusted_s: f64,
        now_s: f64,
    ) -> Option<Rate> {
        let std_s = noise_s.max(LEAST_NOISE_SHARE * delay_s).max(LEAST_NOISE_S);
        let new = Kept {
            at_s: now_s,
            offset_s,
            std_s,
            adjusted_s,
        };
        let Some(old) = self.0 else {
            self.0 = Some(new);
            return None;
        };
        let dt_s = now_s - old.at_s;
        if dt_s < LEAST_APART_S {
            // (A burst: its best.)
            if std_s < old.std_s {
                self.0 = Some(new);
            }
            return None;
        }
        if std_s > NOISIER * old.std_s && dt_s < WAIT_S {
            return None;
        }
        self.0 = Some(new);
        // The offset grows by what the clock loses.
        let needed = (new.offset_s - old.offset_s + new.adjusted_s - old.adjusted_s) / dt_s;
        let std = old.std_s.hypot(new.std_s) / dt_s;
        Some(Rate { needed, std })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_constant_lie_drops_out_and_the_adjustment_counts() {
        // The crystal gains 30 ppm; the adjustment is 0 at first and then
        // +100 ppm. The source is 0.3 s wrong.
        let mut w = Watch::default();
        let (mut clock_s, mut adjusted_s) = (0.0, 0.0);
        let mut t = 0.0;
        for (dt_s, set) in [(0.0, 0.0), (64.0, 0.0), (64.0, 100e-6), (1024.0, 100e-6)] {
            t += dt_s;
            clock_s += (30e-6 + set) * dt_s;
            adjusted_s += set * dt_s;
            if let Some(r) = w.sample(0.3 - clock_s, 0.0, 0.001, adjusted_s, t) {
                assert!((r.needed + 30e-6).abs() < 1e-12, "{r:?}");
                assert!(r.std < 1e-6, "{r:?}");
            } else {
                assert_eq!(t, 0.0);
            }
        }
    }

    #[test]
    fn a_slow_answer_is_not_compared_and_a_burst_keeps_its_best() {
        let mut w = Watch::default();
        assert_eq!(w.sample(0.010, 0.01, 0.02, 0.0, 0.0), None);
        assert_eq!(w.sample(0.0, 0.0, 0.01, 0.0, 2.0), None);
        assert_eq!(w.sample(0.010, 0.01, 0.02, 0.0, 4.0), None);
        assert_eq!(w.sample(0.010, 0.01, 0.02, 0.0, 66.0), None);
        let r = w.sample(0.0, 0.0, 0.01, 0.0, 130.0).unwrap();
        assert_eq!(r.needed, 0.0);
    }
}
