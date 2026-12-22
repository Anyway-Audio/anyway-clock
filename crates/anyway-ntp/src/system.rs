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
    /// The system peer sample's time (s.t).
    pub at_s: f64,
    /// The offset to steer by, s: the survivors' newest samples combined
    /// the same way (see [`crate::peers`]); `None` until the caller sets
    /// it. [`Update::offset_s`] comes from each filter's least-delay
    /// sample, which may be several polls old.
    pub steer_offset_s: Option<f64>,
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
        self.update_with(candidates, vars, now_s, allow_panic, true)
    }

    /// [`System::update`], with the rule that the system peer's sample be
    /// newer than the last one used (section 11.2.3) only if
    /// `require_new`; a caller that keeps its own rule passes false.
    pub fn update_with(
        &mut self,
        candidates: &[Candidate],
        vars: impl Fn(usize) -> PeerVars,
        now_s: f64,
        allow_panic: bool,
        require_new: bool,
    ) -> Result<Update, NoUpdate> {
        if candidates.is_empty() {
            return Err(NoUpdate::NoCandidates);
        }
        let (truechimers, _) = select(candidates).ok_or(NoUpdate::NoMajority)?;
        if truechimers.len() < self.cfg.min_candidates.max(1) {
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
        if require_new && self.last_at_s.is_some_and(|t| p.at_s <= t) {
            return Err(NoUpdate::Stale);
        }
        if combined.offset_s.abs() > PANICT && !allow_panic {
            return Err(NoUpdate::Panic(combined.offset_s));
        }
        self.last_at_s = Some(p.at_s);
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
        let increment = (p.dispersion_s
            + p.jitter_s
            + PHI * (now_s - p.at_s).max(0.0)
            + combined.offset_s.abs())
        .max(MINDISP);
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
            at_s: p.at_s,
            steer_offset_s: None,
        })
    }
}

/// The leap indicator to act on and to serve at `unix_s` (UTC seconds):
/// `leap` on the last day of a month, none before (RFC 8633 section 3.7;
/// RFC 5905 applies leap seconds only at the end of a month).
pub fn effective_leap(leap: Leap, unix_s: i64) -> Leap {
    match leap {
        Leap::Insert | Leap::Delete if is_last_day_of_month(unix_s) => leap,
        Leap::Insert | Leap::Delete => Leap::None,
        other => other,
    }
}

/// Whether `unix_s` falls on the last day of its UTC month.
pub fn is_last_day_of_month(unix_s: i64) -> bool {
    let (_, m, _) = civil_date(unix_s.div_euclid(86_400));
    let (_, m2, _) = civil_date(unix_s.div_euclid(86_400) + 1);
    m != m2
}

/// The proleptic Gregorian (year, month, day) of a count of days since
/// 1970-01-01, by the usual era arithmetic (400-year eras of 146 097 days).
pub fn civil_date(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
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
