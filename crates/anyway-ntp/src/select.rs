// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The mitigation algorithms of the system process (RFC 5905 section
//! 11.2), with no I/O: selection (11.2.1) casts off the falsetickers,
//! cluster (11.2.2) prunes outliers and ranks the survivors, combine
//! (11.2.3) gives the system offset and jitter.

/// One source offered to the algorithms.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candidate {
    /// The caller's identifier for the source.
    pub id: usize,
    /// Its offset theta, s (server less local).
    pub offset_s: f64,
    /// Its root synchronization distance lambda, s (the half-width of its
    /// correctness interval).
    pub root_distance_s: f64,
    /// Its jitter psi, s.
    pub jitter_s: f64,
    /// Its stratum.
    pub stratum: u8,
}

/// The largest group of `candidates` whose intervals all have a point in
/// common, if it is more than half of them, and what they have in common.
///
/// [`select`] asks more (section 11.2.1): that the middles lie in there
/// too, so that two servers a little further apart than either's distance
/// are no majority. To set a clock by them that is right; to say that a
/// third is wrong it is enough that they can both be right.
pub fn overlap(candidates: &[Candidate]) -> Option<(Vec<Candidate>, (f64, f64))> {
    let low = |c: &Candidate| c.offset_s - c.root_distance_s;
    let high = |c: &Candidate| c.offset_s + c.root_distance_s;
    // The common part of the largest group begins where one of them does.
    let at = |x: f64| {
        candidates
            .iter()
            .filter(move |c| low(c) <= x && x <= high(c))
    };
    let best = candidates
        .iter()
        .map(low)
        .max_by(|a, b| at(*a).count().cmp(&at(*b).count()).then(b.total_cmp(a)))?;
    let group: Vec<Candidate> = at(best).copied().collect();
    if 2 * group.len() <= candidates.len() {
        return None;
    }
    let from = group.iter().map(low).fold(f64::NEG_INFINITY, f64::max);
    let to = group.iter().map(high).fold(f64::INFINITY, f64::min);
    Some((group, (from, to)))
}

/// The distance threshold MAXDIST, s (RFC 5905 section 7.2), the
/// stratum's weight in the cluster's merit factor (11.2.2).
pub const MAXDIST: f64 = 1.0;
/// The fewest survivors the cluster algorithm prunes to (NMIN, Figure 23).
pub const NMIN: usize = 3;

/// The selection algorithm (11.2.1): the truechimers, those whose offset
/// lies in the intersection interval of a majority clique, with the
/// interval; `None` without a majority.
pub fn select(candidates: &[Candidate]) -> Option<(Vec<Candidate>, (f64, f64))> {
    let m = candidates.len();
    if m == 0 {
        return None;
    }
    // (edge, type): -1 low, 0 middle, +1 high.
    let mut edges: Vec<(f64, i8)> = Vec::with_capacity(3 * m);
    for c in candidates {
        edges.push((c.offset_s - c.root_distance_s, -1));
        edges.push((c.offset_s, 0));
        edges.push((c.offset_s + c.root_distance_s, 1));
    }
    // Low before middle before high at the same edge.
    edges.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut f = 0usize;
    while 2 * f < m {
        let mut d = 0usize;
        let (mut c, mut low) = (0isize, None);
        for &(e, t) in &edges {
            match t {
                -1 => c += 1,
                1 => c -= 1,
                _ => d += 1,
            }
            if c >= (m - f) as isize {
                low = Some(e);
                break;
            }
        }
        let (mut c, mut high) = (0isize, None);
        for &(e, t) in edges.iter().rev() {
            match t {
                1 => c += 1,
                -1 => c -= 1,
                _ => d += 1,
            }
            if c >= (m - f) as isize {
                high = Some(e);
                break;
            }
        }
        if let (Some(l), Some(u)) = (low, high)
            && d <= f
            && l < u
        {
            let truechimers: Vec<Candidate> = candidates
                .iter()
                .filter(|c| c.offset_s >= l && c.offset_s <= u)
                .copied()
                .collect();
            return Some((truechimers, (l, u)));
        }
        f += 1;
    }
    None
}

/// The cluster algorithm (11.2.2): prunes the truechimers to at least
/// `nmin` survivors, ranked best first by merit (stratum × MAXDIST + root
/// distance), and the selection jitter PSI_s.
pub fn cluster(truechimers: &[Candidate], nmin: usize) -> (Vec<Candidate>, f64) {
    let mut v: Vec<Candidate> = truechimers.to_vec();
    let merit = |c: &Candidate| f64::from(c.stratum) * MAXDIST + c.root_distance_s;
    v.sort_by(|a, b| merit(a).total_cmp(&merit(b)));
    loop {
        let n = v.len();
        if n <= 1 {
            return (v, 0.0);
        }
        let psi_s: Vec<f64> = v
            .iter()
            .map(|s| {
                let ss: f64 = v.iter().map(|j| (s.offset_s - j.offset_s).powi(2)).sum();
                (ss / (n - 1) as f64).sqrt()
            })
            .collect();
        let (worst, psi_max) = psi_s
            .iter()
            .copied()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .expect("n > 1");
        let psi_min = v.iter().map(|c| c.jitter_s).fold(f64::INFINITY, f64::min);
        if psi_max < psi_min || n <= nmin {
            return (v, psi_max);
        }
        v.remove(worst);
    }
}

/// What the combine algorithm gives.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Combined {
    /// The system offset THETA, s.
    pub offset_s: f64,
    /// The system peer jitter PSI_p, s.
    pub peer_jitter_s: f64,
    /// The system jitter PSI, s: (PSI_s² + PSI_p²)^½.
    pub jitter_s: f64,
}

/// The combine algorithm (11.2.3): each survivor weighted by the
/// reciprocal of its root distance. `selection_jitter_s` is PSI_s from
/// [`cluster`].
pub fn combine(survivors: &[Candidate], selection_jitter_s: f64) -> Option<Combined> {
    if survivors.is_empty() {
        return None;
    }
    let w: Vec<f64> = survivors
        .iter()
        .map(|c| 1.0 / c.root_distance_s.max(1e-9))
        .collect();
    let total: f64 = w.iter().sum();
    let offset: f64 = survivors
        .iter()
        .zip(&w)
        .map(|(c, w)| c.offset_s * w)
        .sum::<f64>()
        / total;
    let peer_jitter = (survivors
        .iter()
        .zip(&w)
        .map(|(c, w)| c.jitter_s.powi(2) * w)
        .sum::<f64>()
        / total)
        .sqrt();
    Some(Combined {
        offset_s: offset,
        peer_jitter_s: peer_jitter,
        jitter_s: (selection_jitter_s.powi(2) + peer_jitter.powi(2)).sqrt(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(id: usize, offset_s: f64, root_distance_s: f64) -> Candidate {
        Candidate {
            id,
            offset_s,
            root_distance_s,
            jitter_s: 0.0001,
            stratum: 2,
        }
    }

    #[test]
    fn overlapping_intervals_agree_without_their_middles() {
        let c = |id, offset_s, root_distance_s| Candidate {
            id,
            offset_s,
            root_distance_s,
            jitter_s: 1e-4,
            stratum: 1,
        };
        let two = [c(0, -0.029, 0.002), c(1, -0.026, 0.0015)];
        assert!(select(&two).is_none(), "no middle in the common part");
        let (g, (low, high)) = overlap(&two).unwrap();
        assert_eq!(g.len(), 2);
        assert!((low + 0.0275).abs() < 1e-12 && (high + 0.027).abs() < 1e-12);
        // Apart, or half against half: nobody is believed.
        assert!(overlap(&[c(0, 0.0, 0.001), c(1, 0.1, 0.001)]).is_none());
        let four = [
            c(0, 0.0, 0.01),
            c(1, 0.001, 0.01),
            c(2, 1.0, 0.01),
            c(3, 1.001, 0.01),
        ];
        assert!(overlap(&four).is_none());
        assert_eq!(overlap(&four[..3]).unwrap().0.len(), 2);
        assert!(overlap(&[]).is_none());
    }

    #[test]
    fn agreeing_sources_are_all_truechimers() {
        let v = [c(0, 0.001, 0.01), c(1, -0.002, 0.01), c(2, 0.0, 0.02)];
        let (t, (l, u)) = select(&v).unwrap();
        assert_eq!(t.len(), 3);
        assert!(l <= -0.002 && u >= 0.001);
    }

    #[test]
    fn one_falseticker_of_four_is_cast_off() {
        let v = [
            c(0, 0.001, 0.01),
            c(1, -0.001, 0.01),
            c(2, 0.0, 0.01),
            c(3, 0.050, 0.01),
        ];
        let (t, _) = select(&v).unwrap();
        assert_eq!(t.iter().map(|c| c.id).collect::<Vec<_>>(), [0, 1, 2]);
    }

    #[test]
    fn two_against_two_has_no_majority() {
        let v = [
            c(0, 0.0, 0.001),
            c(1, 0.0, 0.001),
            c(2, 0.5, 0.001),
            c(3, 0.5, 0.001),
        ];
        assert!(select(&v).is_none());
    }

    #[test]
    fn one_source_is_its_own_majority() {
        let (t, _) = select(&[c(7, 0.3, 0.05)]).unwrap();
        assert_eq!(t[0].id, 7);
    }

    #[test]
    fn two_disjoint_sources_have_no_majority() {
        assert!(select(&[c(0, 0.0, 0.001), c(1, 1.0, 0.001)]).is_none());
    }

    #[test]
    fn cluster_drops_the_outlier_and_keeps_nmin() {
        let mut v: Vec<Candidate> = (0..5).map(|i| c(i, 0.0001 * i as f64, 0.02)).collect();
        v.push(c(9, 0.008, 0.02));
        let (s, psi_s) = cluster(&v, NMIN);
        assert!(s.iter().all(|c| c.id != 9));
        assert!(s.len() >= NMIN);
        assert!(psi_s > 0.0);
    }

    #[test]
    fn cluster_ranks_lower_stratum_first() {
        let mut a = c(0, 0.0, 0.05);
        a.stratum = 1;
        let b = c(1, 0.0, 0.001);
        let (s, _) = cluster(&[b, a], NMIN);
        assert_eq!(s[0].id, 0);
    }

    #[test]
    fn combine_weights_by_inverse_distance() {
        let v = [c(0, 0.0, 0.01), c(1, 0.003, 0.02)];
        let k = combine(&v, 0.0).unwrap();
        assert!((k.offset_s - 0.001).abs() < 1e-12);
        assert!(combine(&[], 0.0).is_none());
    }
}
