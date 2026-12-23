// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The system process (RFC 5905 section 11), with no I/O: the
//! candidates in, the system variables and the offset for the discipline
//! out.
//!
//! [`System::update`] runs selection, cluster and combine
//! ([`crate::select`]) over the candidates and, when the system peer has
//! a sample newer than the last one used, gives an [`Update`]: the
//! combined offset and jitter, and the system variables of Figure 25
//! (stratum one more than the system peer's, root delay and root
//! dispersion grown by its path, its reference ID and time).
//!
//! Choices beyond the RFC, each from RFC 8633 (BCP 223):
//!
//! * the leap indicator is the one a majority of the survivors give, and
//!   is passed on only on the last day of a UTC month (RFC 8633 section
//!   3.7: leap seconds apply only then); [`effective_leap`];
//! * the minimum number of candidates (CMIN, default 1 as the RFC's) is
//!   a setting, so a site may ask for several sources to agree before the
//!   clock is set (RFC 8633 section 5.2);
//! * an offset past the panic threshold (1000 s, section 11.2.3) is
//!   refused unless the caller allows it for a cold start; RFC 8633
//!   section 5.2 asks that the allowance not be given on every restart.
//!   The caller also refuses a step to before its build date.

use std::net::IpAddr;

use md5::{Digest, Md5};

pub use crate::leap::{civil_date, effective_leap, is_last_day_of_month};
use crate::packet::{Leap, ReferenceId};
use crate::select::{Candidate, NMIN, cluster, combine, select};
use crate::source::MINDISP;
use crate::time::Timestamp;
use crate::{MAXSTRAT, PHI};

/// The panic threshold PANICT, s (RFC 5905 section 11.2.3).
pub const PANICT: f64 = 1000.0;
/// The step threshold STEPT, s (RFC 5905 section 11.2.3).
pub const STEPT: f64 = 0.125;

/// The reference ID that names a server at `addr` (RFC 5905 section
/// 7.3): the IPv4 address, or the first four octets of the MD5 hash of
/// the IPv6 address. A v4-mapped IPv6 address is taken as IPv4.
pub fn reference_id_of(addr: IpAddr) -> ReferenceId {
    match addr.to_canonical() {
        IpAddr::V4(a) => ReferenceId::from_ipv4(a),
        IpAddr::V6(a) => {
            let h = Md5::digest(a.octets());
            ReferenceId([h[0], h[1], h[2], h[3]])
        }
    }
}

/// The system peer's variables as the system process needs them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeerVars {
    /// The leap indicator it gave.
    pub leap: Leap,
    /// Its stratum (0 for a reference clock).
    pub stratum: u8,
    /// Its root delay, s.
    pub root_delay_s: f64,
    /// Its root dispersion, s.
    pub root_dispersion_s: f64,
    /// The filter's delay, s.
    pub delay_s: f64,
    /// The filter's peer dispersion now, s.
    pub dispersion_s: f64,
    /// The filter's jitter, s.
    pub jitter_s: f64,
    /// When its estimate's sample arrived (seconds counter).
    pub at_s: f64,
    /// The arrival time of the sample it came from: p.t, which section
    /// 11.2.3 wants strictly later than the last one used.
    pub sample_at_s: f64,
    /// The reference ID to serve with this as system peer: its address's
    /// ([`reference_id_of`]) or a reference clock's name.
    pub reference_id: ReferenceId,
    /// Its reference time.
    pub reference_time: Timestamp,
}

/// Settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SystemConfig {
    /// The fewest truechimers to set the clock from (CMIN; default 1).
    pub min_candidates: usize,
    /// The fewest survivors the cluster algorithm prunes to (NMIN, 3).
    pub min_survivors: usize,
}

impl Default for SystemConfig {
    fn default() -> Self {
        SystemConfig {
            min_candidates: 1,
            min_survivors: NMIN,
        }
    }
}

/// One update of the system variables.
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    /// The combined offset THETA, s (server less local).
    pub offset_s: f64,
    /// The system jitter PSI, s.
    pub jitter_s: f64,
    /// The system peer's id.
    pub system_peer: usize,
    /// The survivors' ids, best first.
    pub survivors: Vec<usize>,
    /// The candidates cast off as falsetickers.
    pub falsetickers: Vec<usize>,
    /// The leap indicator a majority of the survivors give (before
    /// [`effective_leap`]).
    pub leap: Leap,
    /// The system stratum: the system peer's plus one.
    pub stratum: u8,
    /// Root delay DELTA, s.
    pub root_delay_s: f64,
    /// Root dispersion EPSILON, s.
    pub root_dispersion_s: f64,
    /// The reference ID to serve.
    pub reference_id: ReferenceId,
    /// The reference time to serve.
    pub reference_time: Timestamp,
    /// The interval the selection agreed on (section 11.2.1), offsets, s.
    pub interval_s: (f64, f64),
    /// The system peer sample's time (s.t).
    pub at_s: f64,
    /// The offset to steer by, s: the survivors' newest samples combined
    /// the same way (see [`crate::peers`]); `None` until the caller sets
    /// it. [`Update::offset_s`] comes from each filter's least-delay
    /// sample, which may be several polls old.
    pub steer_offset_s: Option<f64>,
    /// Those that passed the selection (section 11.2.1), the survivors of the
    /// clustering among them.
    pub truechimers: Vec<usize>,
    /// Whether [`Update::steer_offset_s`] is the middle of what they say,
    /// no majority of them agreeing: not a time anybody gave.
    pub middle: bool,
    /// Whether it is the word of a minority that the servers still lacking
    /// answers contradict: not to be steered by.
    pub outvoted: bool,
}

impl Update {
    /// The root distance LAMBDA = EPSILON + DELTA / 2, s.
    pub fn root_distance_s(&self) -> f64 {
        self.root_dispersion_s + self.root_delay_s / 2.0
    }
}

/// Why there was no update.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NoUpdate {
    /// No candidates.
    NoCandidates,
    /// No majority clique (section 11.2.1).
    NoMajority,
    /// Fewer truechimers than `min_candidates`.
    TooFew(usize),
    /// The system peer has no sample newer than the last used.
    Stale,
    /// The offset, s, is past the panic threshold.
    Panic(f64),
    /// So is a reference clock's, and the servers are to be heard first.
    Held(f64),
}

/// The system process.
#[derive(Clone, Debug, Default)]
pub struct System {
    cfg: SystemConfig,
    last_at_s: Option<f64>,
}

impl System {
    /// With these settings.
    pub fn new(cfg: SystemConfig) -> Self {
        System {
            cfg,
            last_at_s: None,
        }
    }

    /// Forgets the last sample time (after a step, all associations are
    /// reset: section 11.2.3).
    pub fn reset(&mut self) {
        self.last_at_s = None;
    }

    /// Runs the mitigation algorithms at `now_s` over `candidates`, with
    /// `vars(id)` giving a candidate's variables. `allow_panic` lets an
    /// offset past PANICT through (a cold start the caller vouches for).
    pub fn update(
        &mut self,
        candidates: &[Candidate],
        vars: impl Fn(usize) -> PeerVars,
        now_s: f64,
        allow_panic: bool,
    ) -> Result<Update, NoUpdate> {
        let min = self.cfg.min_candidates;
        self.update_with(candidates, vars, now_s, allow_panic, true, min)
    }

    /// [`System::update`], with the rule that the system peer's sample be
    /// newer than the last one used (section 11.2.3) only if
    /// `require_new`; a caller that keeps its own rule passes false.
    /// `min_candidates` stands in for the setting.
    pub fn update_with(
        &mut self,
        candidates: &[Candidate],
        vars: impl Fn(usize) -> PeerVars,
        now_s: f64,
        allow_panic: bool,
        require_new: bool,
        min_candidates: usize,
    ) -> Result<Update, NoUpdate> {
        if candidates.is_empty() {
            return Err(NoUpdate::NoCandidates);
        }
        let (truechimers, interval_s) = select(candidates).ok_or(NoUpdate::NoMajority)?;
        if truechimers.len() < min_candidates.max(1) {
            return Err(NoUpdate::TooFew(truechimers.len()));
        }
        let falsetickers: Vec<usize> = candidates
            .iter()
            .filter(|c| !truechimers.iter().any(|t| t.id == c.id))
            .map(|c| c.id)
            .collect();
        let (survivors, psi_s) = cluster(&truechimers, self.cfg.min_survivors);
        let combined = combine(&survivors, psi_s).expect("at least one survivor");
        let peer = survivors[0];
        let p = vars(peer.id);
        if require_new && self.last_at_s.is_some_and(|t| p.sample_at_s <= t) {
            return Err(NoUpdate::Stale);
        }
        if combined.offset_s.abs() > PANICT && !allow_panic {
            return Err(NoUpdate::Panic(combined.offset_s));
        }
        self.last_at_s = Some(p.sample_at_s);
        // The leap indicator most survivors give; ties to none.
        let mut votes = [0usize; 3];
        for s in &survivors {
            match vars(s.id).leap {
                Leap::None => votes[0] += 1,
                Leap::Insert => votes[1] += 1,
                Leap::Delete => votes[2] += 1,
                Leap::Unknown => {}
            }
        }
        let half = survivors.len() / 2;
        let leap = if votes[1] > half {
            Leap::Insert
        } else if votes[2] > half {
            Leap::Delete
        } else {
            Leap::None
        };
        // (Section 11.2.3 adds PHI times the age; `dispersion_s` is as of now
        // and has it already. Twice, it was 92 ms too much for a sample of
        // 6144 s ago.)
        let increment = (p.dispersion_s + p.jitter_s + combined.offset_s.abs()).max(MINDISP);
        Ok(Update {
            offset_s: combined.offset_s,
            jitter_s: combined.jitter_s,
            system_peer: peer.id,
            survivors: survivors.iter().map(|c| c.id).collect(),
            falsetickers,
            leap,
            stratum: (p.stratum + 1).min(MAXSTRAT),
            root_delay_s: p.root_delay_s + p.delay_s,
            root_dispersion_s: p.root_dispersion_s + increment,
            reference_id: p.reference_id,
            reference_time: p.reference_time,
            interval_s,
            at_s: p.at_s,
            steer_offset_s: None,
            outvoted: false,
            truechimers: truechimers.iter().map(|c| c.id).collect(),
            middle: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(id: usize, offset_s: f64) -> Candidate {
        Candidate {
            id,
            offset_s,
            root_distance_s: 0.01,
            jitter_s: 0.0005,
            stratum: 1,
        }
    }

    fn vars(at_s: f64, leap: Leap) -> PeerVars {
        PeerVars {
            leap,
            stratum: 1,
            root_delay_s: 0.0,
            root_dispersion_s: 0.0001,
            delay_s: 0.002,
            dispersion_s: 0.001,
            jitter_s: 0.0005,
            at_s,
            sample_at_s: at_s,
            reference_id: ReferenceId::from_ascii("GPS").unwrap(),
            reference_time: Timestamp::from_bits(1 << 63),
        }
    }

    #[test]
    fn four_sources_one_false() {
        let c = [
            cand(0, 0.001),
            cand(1, 0.0012),
            cand(2, 0.0008),
            cand(3, 0.3),
        ];
        let mut s = System::default();
        let u = s
            .update(&c, |_| vars(10.0, Leap::None), 10.0, false)
            .unwrap();
        assert_eq!(u.falsetickers, [3]);
        assert!((u.offset_s - 0.001).abs() < 0.0003, "{u:?}");
        assert_eq!(u.stratum, 2);
        assert!(u.root_dispersion_s >= 0.0001 + MINDISP);
        assert!((u.root_delay_s - 0.002).abs() < 1e-12);
        // The same sample again: stale.
        assert_eq!(
            s.update(&c, |_| vars(10.0, Leap::None), 11.0, false),
            Err(NoUpdate::Stale)
        );
    }

    #[test]
    fn cmin_and_panic() {
        let mut s = System::new(SystemConfig {
            min_candidates: 2,
            ..SystemConfig::default()
        });
        assert_eq!(
            s.update(&[cand(0, 0.0)], |_| vars(1.0, Leap::None), 1.0, false),
            Err(NoUpdate::TooFew(1))
        );
        let mut s = System::default();
        let far = [cand(0, 5000.0)];
        assert_eq!(
            s.update(&far, |_| vars(1.0, Leap::None), 1.0, false),
            Err(NoUpdate::Panic(5000.0))
        );
        assert!(s.update(&far, |_| vars(1.0, Leap::None), 1.0, true).is_ok());
    }

    #[test]
    fn leap_by_majority_and_only_at_month_end() {
        let c = [cand(0, 0.0), cand(1, 0.0), cand(2, 0.0)];
        let mut s = System::default();
        let u = s
            .update(
                &c,
                |id| vars(1.0, if id < 2 { Leap::Insert } else { Leap::None }),
                1.0,
                false,
            )
            .unwrap();
        assert_eq!(u.leap, Leap::Insert);
        // 2016-12-31 (a leap second's day) and 2016-12-30.
        let dec31 = 1_483_142_400;
        assert_eq!(effective_leap(Leap::Insert, dec31 + 3600), Leap::Insert);
        assert_eq!(effective_leap(Leap::Insert, dec31 - 3600), Leap::None);
        assert_eq!(effective_leap(Leap::Unknown, dec31), Leap::Unknown);
    }

    #[test]
    fn dates() {
        assert_eq!(civil_date(0), (1970, 1, 1));
        assert_eq!(civil_date(1_483_142_400 / 86_400), (2016, 12, 31));
        // 2024-02-29, a leap day, is the last of February.
        let feb29 = 19_782;
        assert_eq!(civil_date(feb29), (2024, 2, 29));
        assert!(is_last_day_of_month(feb29 * 86_400));
        assert!(!is_last_day_of_month((feb29 - 1) * 86_400));
        assert_eq!(civil_date(-1), (1969, 12, 31));
    }

    #[test]
    fn reference_ids() {
        let v4: IpAddr = "192.0.2.7".parse().unwrap();
        assert_eq!(reference_id_of(v4).0, [192, 0, 2, 7]);
        let mapped: IpAddr = "::ffff:192.0.2.7".parse().unwrap();
        assert_eq!(reference_id_of(mapped).0, [192, 0, 2, 7]);
        let v6: IpAddr = "2001:db8::1".parse().unwrap();
        // MD5 of the 16 octets, first four (checked with Python's hashlib).
        assert_eq!(reference_id_of(v6).0, [57, 171, 155, 55]);
    }
}
