// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! One NTP server as a source: the peer process and poll process of a
//! client association (RFC 5905 sections 9, 10 and 13), with no I/O.
//!
//! The caller owns the sockets and the clock. It asks [`Source::due`],
//! sends what [`Source::poll`] gives from a fresh port (RFC 9109 section
//! 4), and hands every answer to [`Source::receive`]. Times are on a
//! steady seconds counter (`now_s`); T1 and T4 are on the clock being
//! disciplined.
//!
//! * The reach register (8 bits) shifts left at each poll and gets its low
//!   bit at each good answer. With nothing for three polls, the filter
//!   takes a dummy tuple; with nothing for eight, it is cleared (section
//!   10). Unreachable for [`UNREACH`] polls, the poll interval doubles
//!   each poll up to the maximum (section 13.2).
//! * `iburst`: when the server is unreachable, a poll sends a burst of
//!   [`BCOUNT`] requests two seconds apart (section 13.2).
//! * Kiss-o'-Death (section 7.4, RFC 8633 section 5.4), taken only from an
//!   answer with the right origin timestamp (the [`crate::client`]
//!   checks run first): DENY and RSTR stop the source for good; RATE
//!   raises the poll exponent by one, or to the server's poll if that is
//!   larger, never past [`RATE_MAX_POLL`] (two hours, RFC 8633 section
//!   5.4); other codes are ignored.
//! * The poll interval otherwise moves between `minpoll` and `maxpoll` as
//!   the system process asks ([`Source::poll_up`], [`Source::poll_down`]).
//!   The default `maxpoll` is 10 (1024 s), the longest interval the
//!   shared servo has been simulated at (Stream's
//!   `anyway-ptp-servo/tests/ntp_polls.rs`).

use crate::client::{Reject, Request, Response};
use crate::filter::{ClockFilter, Estimate};
use crate::packet::{Leap, Packet, ReferenceId};
use crate::select::Candidate;
use crate::system::STEPT;
use crate::time::{Timestamp, log2_seconds};
use crate::{MAXDISP, MAXPOLL, MAXSTRAT, MINPOLL, PHI};

/// Unreachable for this many polls, the poll interval starts to double
/// (RFC 5905 Figure 29, UNREACH).
pub const UNREACH: u32 = 24;
/// Requests in a burst (RFC 5905 Figure 29, BCOUNT).
pub const BCOUNT: u8 = 8;
/// Polls without an answer after which a dummy goes into the filter
/// (section 13.2).
const DUMMY_POLLS: u32 = 3;
/// Answers in a filter that need no burst to add to them.
const FULL: usize = 6;
/// Requests when it is asked out of turn ([`Source::ask_now`]).
const ASK_COUNT: u8 = 4;
/// Seconds between the requests of a burst (section 13.2).
pub const BURST_SPACING_S: f64 = 2.0;
/// The highest poll exponent a RATE kiss raises the poll to: 13, two
/// hours (RFC 8633 section 5.4).
pub const RATE_MAX_POLL: i8 = 13;
/// The minimum dispersion increment MINDISP, s (RFC 5905 section 7.2).
pub const MINDISP: f64 = 0.005;
/// The distance threshold MAXDIST, s (RFC 5905 section 7.2).
pub const MAXDIST: f64 = 1.0;

/// The least time from the start of a burst to the next one, s: what a
/// server that allows eight at once and one every 8 s (chrony's
/// documented `ratelimit` defaults, and ours) needs to have eight again.
pub const BURST_REST_S: f64 = 64.0;
/// Polls in a row without an answer after which a source is silent.
pub const SILENT_POLLS: u32 = 3;

/// How long an answer is waited for before the round goes on without it, s.
pub const ANSWER_WAIT_S: f64 = 2.0;

/// A source's settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceConfig {
    /// The shortest poll exponent (default 6, 64 s).
    pub minpoll: i8,
    /// The longest (default 10, 1024 s).
    pub maxpoll: i8,
    /// Send a burst while unreachable (default on).
    pub iburst: bool,
    /// The filter's dispersion and jitter follow every sample (default),
    /// a departure from section 10: see [`crate::filter`].
    pub refresh_dispersion: bool,
}

impl Default for SourceConfig {
    fn default() -> Self {
        SourceConfig {
            minpoll: 6,
            maxpoll: 10,
            iburst: true,
            refresh_dispersion: true,
        }
    }
}

impl SourceConfig {
    /// Checks the exponents: MINPOLL ≤ minpoll ≤ maxpoll ≤ MAXPOLL.
    pub fn check(&self) -> Result<(), String> {
        if self.minpoll < MINPOLL || self.maxpoll > MAXPOLL || self.minpoll > self.maxpoll {
            return Err(format!(
                "poll exponents {} to {}: each from {MINPOLL} to {MAXPOLL}, the first no larger",
                self.minpoll, self.maxpoll
            ));
        }
        Ok(())
    }
}

/// Where a source stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceState {
    /// Polled.
    Active,
    /// Stopped by a DENY or RSTR kiss (section 7.4: demobilised).
    Stopped(ReferenceId),
}

/// What one answer did.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Received {
    /// A good answer; a new filter estimate if the filter gave one.
    Sample(Option<Estimate>),
    /// Not an answer to the outstanding request (bogus, duplicate, not a
    /// server): ignored, still waiting.
    Ignored(Reject),
    /// An answer refused (unsynchronised server, bad header data, an
    /// unknown kiss code): the request is used up.
    Refused(Reject),
    /// A RATE kiss: the poll exponent is now this.
    Slowed(i8),
    /// DENY or RSTR: the source is stopped.
    Stopped(ReferenceId),
    /// No request was outstanding.
    Unexpected,
}

/// The server's header variables from its last good answer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ServerVars {
    /// Leap indicator.
    pub leap: Leap,
    /// Stratum.
    pub stratum: u8,
    /// Root delay, s.
    pub root_delay_s: f64,
    /// Root dispersion, s.
    pub root_dispersion_s: f64,
    /// Reference ID.
    pub reference_id: ReferenceId,
    /// Reference time.
    pub reference_time: Timestamp,
}

/// Counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceStats {
    /// Requests made.
    pub sent: u64,
    /// Good answers.
    pub good: u64,
    /// Packets ignored (bogus, duplicate, not a server).
    pub ignored: u64,
    /// Answers refused.
    pub refused: u64,
    /// RATE kisses.
    pub rate_kisses: u64,
    /// Times an answer contradicted those before: its clock was set, or this
    /// one ran off.
    pub set: u64,
}

/// One source. See the module documentation.
#[derive(Clone, Debug)]
pub struct Source {
    cfg: SourceConfig,
    state: SourceState,
    reach: u8,
    unreach: u32,
    poll: i8,
    next_s: f64,
    burst_left: u8,
    filter: ClockFilter,
    outstanding: Option<Request>,
    asked_s: f64,
    /// Whether it was asked since it was last reset.
    asked: bool,
    /// Polls fall on this moment and whole intervals from it.
    grid_s: f64,
    /// Whether its filter is to be filled by a burst as soon as one may go.
    refill: bool,
    /// When the last burst started.
    burst_s: f64,
    /// Polls (a burst is one) since the last good answer.
    silent: u32,
    /// The shortest poll since a RATE kiss: it is not gone below again.
    rate_floor: i8,
    vars: Option<ServerVars>,
    precision: i8,
    stats: SourceStats,
}

impl Source {
    /// A source with `cfg` (checked), on a client of precision exponent
    /// `precision`, first polled at `now_s`.
    pub fn new(cfg: SourceConfig, precision: i8, now_s: f64) -> Result<Self, String> {
        cfg.check()?;
        Ok(Source {
            cfg,
            state: SourceState::Active,
            reach: 0,
            unreach: 0,
            poll: cfg.minpoll,
            next_s: now_s,
            burst_left: 0,
            filter: {
                let mut f = ClockFilter::new(log2_seconds(precision));
                f.set_refresh(cfg.refresh_dispersion);
                f
            },
            outstanding: None,
            asked_s: f64::NEG_INFINITY,
            asked: false,
            grid_s: now_s,
            refill: false,
            burst_s: f64::NEG_INFINITY,
            silent: 0,
            rate_floor: i8::MIN,
            vars: None,
            precision,
            stats: SourceStats::default(),
        })
    }

    /// Puts its polls on the grid through `grid_s`: sources that share it
    /// are asked in one round, whenever each was added or last burst, and
    /// those on a longer interval in every second or fourth of the rounds.
    pub fn set_grid(&mut self, grid_s: f64) {
        self.grid_s = grid_s;
    }

    /// Seconds to the next poll: the point of the grid nearest to an
    /// interval from now, the earlier one of two as near.
    fn next_poll_in(&self, now_s: f64) -> f64 {
        let i = self.interval_s();
        // (When the interval has just doubled, half of the new one, not one
        // and a half: nobody is to be left unasked for longer than the
        // longest poll, but for the little a request may be late by.)
        let slots = (now_s + i - self.grid_s) / i;
        let next = (slots - 0.55).ceil() * i + self.grid_s;
        next - now_s
    }

    /// Whether a request is due at `now_s`.
    pub fn due(&self, now_s: f64) -> bool {
        self.state == SourceState::Active && now_s >= self.next_s
    }

    /// When the next request is due.
    pub fn next_s(&self) -> f64 {
        self.next_s
    }

    /// The request to send now: `nonce` random, never zero; `sent` T1.
    /// `None` when stopped. The caller sends it from a fresh port and may
    /// move T1 to a better reading with [`Source::set_sent`].
    pub fn poll(&mut self, now_s: f64, nonce: Timestamp, sent: Timestamp) -> Option<Packet> {
        if self.state != SourceState::Active {
            return None;
        }
        if self.burst_left > 0 {
            self.burst_left -= 1;
            self.next_s = now_s
                + if self.burst_left > 0 {
                    BURST_SPACING_S
                } else {
                    self.next_poll_in(now_s)
                };
        } else {
            self.silent = self.silent.saturating_add(1);
            self.reach <<= 1;
            if self.reach & 0b111 == 0 {
                // Nothing for the last three polls.
                if self.filter.valid() > 0 {
                    self.filter.add_dummy(now_s);
                }
            }
            if self.reach == 0 {
                // The first request to a server that is not reachable
                // starts a burst (section 13.2); the next ones do not.
                let first = self.unreach == 0;
                if self.unreach < UNREACH {
                    self.unreach += 1;
                } else {
                    self.poll = (self.poll + 1).min(self.cfg.maxpoll.max(self.poll));
                }
                // Nothing in the last eight polls.
                if self.filter.estimate().is_some() || self.filter.valid() > 0 {
                    self.filter.clear();
                }
                if self.cfg.iburst && first && self.rate_floor == i8::MIN {
                    self.burst_left = BCOUNT - 1;
                    self.burst_s = now_s;
                }
            }
            self.next_s = now_s
                + if self.burst_left > 0 {
                    BURST_SPACING_S
                } else {
                    self.next_poll_in(now_s)
                };
        }
        let (request, packet) = Request::new(nonce, sent, self.poll);
        self.outstanding = Some(request);
        self.asked_s = now_s;
        self.asked = true;
        self.stats.sent += 1;
        Some(packet)
    }

    /// Moves T1 of the outstanding request.
    pub fn set_sent(&mut self, sent: Timestamp) {
        if let Some(r) = &mut self.outstanding {
            r.set_sent(sent);
        }
    }

    /// An answer that arrived at `received` (T4) and `now_s`.
    pub fn receive(&mut self, packet: &Packet, received: Timestamp, now_s: f64) -> Received {
        let Some(request) = &mut self.outstanding else {
            self.stats.ignored += 1;
            return Received::Unexpected;
        };
        match request.accept(packet, received, self.precision) {
            Ok(r) => {
                self.outstanding = None;
                self.good(&r, now_s)
            }
            Err(e) if e.keep_waiting() => {
                self.stats.ignored += 1;
                Received::Ignored(e)
            }
            Err(Reject::Kiss(code)) => {
                self.outstanding = None;
                match code.ascii() {
                    Some("DENY") | Some("RSTR") => {
                        self.state = SourceState::Stopped(code);
                        Received::Stopped(code)
                    }
                    Some("RATE") => {
                        self.stats.rate_kisses += 1;
                        let asked = packet.header.poll.clamp(MINPOLL, RATE_MAX_POLL);
                        self.poll = (self.poll + 1).max(asked).min(RATE_MAX_POLL);
                        self.rate_floor = self.poll;
                        self.burst_left = 0;
                        // Never sooner than it asked for.
                        self.next_s = now_s + self.next_poll_in(now_s);
                        if self.next_s - now_s < self.interval_s() {
                            self.next_s += self.interval_s();
                        }
                        Received::Slowed(self.poll)
                    }
                    _ => {
                        self.stats.refused += 1;
                        Received::Refused(Reject::Kiss(code))
                    }
                }
            }
            Err(e) => {
                self.outstanding = None;
                self.stats.refused += 1;
                Received::Refused(e)
            }
        }
    }

    fn good(&mut self, r: &Response, now_s: f64) -> Received {
        self.stats.good += 1;
        self.reach |= 1;
        // Its clock was set since it was last asked, or this one ran off: what
        // it said before is not to outweigh this, as it would for hours at
        // long polls.
        let m = r.measurement;
        let its_s = r.root_delay_s / 2.0 + r.root_dispersion_s;
        let within_s = m.delay_s / 2.0 + m.dispersion_s;
        let set = self
            .filter
            .contradicted_by(m.offset_s, within_s, its_s, now_s);
        if set {
            self.filter.move_to(m.offset_s, m.delay_s, STEPT);
            self.stats.set += 1;
        }
        // It answers again after all: a burst fills its filter, which is
        // empty, or has dummies in it since the third poll without an
        // answer, and would take hours at long polls.
        let missed =
            set || self.silent > DUMMY_POLLS || (self.unreach > 0 && self.filter.valid() == 0);
        self.refill = (self.refill && self.filter.valid() < FULL) || missed;
        if self.refill && self.cfg.iburst && self.rate_floor == i8::MIN && self.burst_left == 0 {
            if now_s - self.burst_s >= BURST_REST_S {
                self.refill = false;
                self.burst_left = BCOUNT - 1;
                self.burst_s = now_s;
                self.next_s = now_s + BURST_SPACING_S;
            } else {
                // The last one was in vain, or in part, when the network came
                // back in its middle: as soon as it has rested.
                self.next_s = self.next_s.min(self.burst_s + BURST_REST_S);
            }
        }
        self.silent = 0;
        if self.unreach > 0 {
            self.unreach = 0;
            // Back to the configured range after a back-off.
            self.poll = self
                .poll
                .clamp(self.cfg.minpoll, self.cfg.maxpoll)
                .max(self.rate_floor);
        }
        self.vars = Some(ServerVars {
            leap: r.leap,
            stratum: r.stratum,
            root_delay_s: r.root_delay_s,
            root_dispersion_s: r.root_dispersion_s,
            reference_id: r.reference_id,
            reference_time: r.reference_time,
        });
        Received::Sample(
            self.filter
                .add(m.offset_s, m.delay_s, m.dispersion_s, now_s),
        )
    }

    /// The poll exponent now.
    pub fn poll_exponent(&self) -> i8 {
        self.poll
    }

    /// The poll interval now, s.
    pub fn interval_s(&self) -> f64 {
        log2_seconds(self.poll)
    }

    /// One step longer, up to `maxpoll` (the system process asks when the
    /// clock is steady). Not while a RATE kiss holds it higher, nor while it
    /// does not answer: a reference clock may keep the clock steady, and
    /// the server is to be heard soon after it is back. (Its own back-off
    /// is [`UNREACH`].)
    pub fn poll_up(&mut self) {
        if self.poll < self.cfg.maxpoll && self.reach != 0 {
            self.poll += 1;
        }
    }

    /// Asks at least every 2^`most` s from `now_s` on, if it answers. Not
    /// more often than `minpoll` or a RATE kiss allows; and one that does
    /// not answer keeps its back-off.
    pub fn poll_at_most(&mut self, most: i8, now_s: f64) {
        let most = most.max(self.cfg.minpoll).max(self.rate_floor);
        if self.poll > most && self.reach != 0 {
            self.poll = most;
            if self.burst_left == 0 {
                self.next_s = self.next_s.min(now_s + self.next_poll_in(now_s));
            }
        }
    }

    /// One step shorter, down to `minpoll`.
    pub fn poll_down(&mut self) {
        if self.poll > self.cfg.minpoll.max(self.rate_floor) && self.poll <= self.cfg.maxpoll {
            self.poll -= 1;
        }
    }

    /// Forgets every sample (after the clock was stepped: section 11.2.3,
    /// "all associations MUST be reset"), and that the server was
    /// reachable, so that the next poll starts a burst. That poll is due at
    /// `now_s`, or, not to be rate-limited, [`BURST_REST_S`] after the last
    /// burst started, but in one shortest poll at the latest.
    pub fn reset(&mut self, now_s: f64) {
        // A server that asked for slower polls is not asked sooner.
        if self.rate_floor == i8::MIN {
            let rested = self.burst_s + BURST_REST_S;
            self.next_s = now_s.max(rested.min(now_s + log2_seconds(self.cfg.minpoll)));
        }
        self.refill = false;
        self.silent = 0;
        self.asked = false;
        self.filter.clear();
        self.outstanding = None;
        self.reach = 0;
        self.unreach = 0;
        self.burst_left = 0;
        self.vars = None;
        self.poll = self.cfg.minpoll.max(self.rate_floor);
    }

    /// Makes its next request due at `now_s`, if that is not sooner than a
    /// server may be asked: a shortest poll ([`MINPOLL`]) after the last,
    /// and never against a RATE kiss.
    pub fn ask_now(&mut self, now_s: f64) {
        if self.rate_floor == i8::MIN && self.burst_left == 0 {
            let soonest = now_s.max(self.asked_s + log2_seconds(MINPOLL));
            self.next_s = self.next_s.min(soonest);
            // (Four times, 2 s apart, if its last burst has rested: one lost
            // answer must not pass for having nothing to say.)
            if self.cfg.iburst && now_s - self.burst_s >= BURST_REST_S {
                self.burst_left = ASK_COUNT;
                self.burst_s = now_s;
            }
        }
    }

    /// The poll starts at its shortest again, from now on: after a gap in
    /// the answers there is an offset to steer out.
    pub fn poll_shortest(&mut self, now_s: f64) {
        let shortest = self.cfg.minpoll.max(self.rate_floor);
        if self.poll > shortest && self.poll <= self.cfg.maxpoll {
            self.poll = shortest;
            if self.burst_left == 0 {
                self.next_s = self.next_s.min(now_s + self.next_poll_in(now_s));
            }
        }
    }

    /// Polls in a row without an answer since the register emptied (up
    /// to [`UNREACH`]).
    pub fn unreachable_polls(&self) -> u32 {
        self.unreach
    }

    /// Puts the request due at `now_s` off by a poll: it could not be made.
    pub fn postpone(&mut self, now_s: f64) {
        self.next_s = now_s + self.next_poll_in(now_s);
    }

    /// The root distance at `now_s` of the newest sample by itself: what
    /// the server says of its clock, half the sample's own delay, and its
    /// own dispersion, without the filter's older stages. The true offset
    /// is within it, if the server is right about itself.
    pub fn newest_distance_s(&self, now_s: f64) -> Option<f64> {
        let (n, v) = (self.filter.newest()?, self.vars?);
        Some(
            v.root_delay_s / 2.0
                + v.root_dispersion_s
                + n.delay_s / 2.0
                + n.dispersion_s
                + PHI * (now_s - n.at_s).max(0.0),
        )
    }

    /// Whether it is silent: [`SILENT_POLLS`] polls and the wait for the
    /// last have gone by with no answer.
    pub fn silent(&self) -> bool {
        self.silent > SILENT_POLLS
    }

    /// Whether an answer may still come at `now_s`: a request went out less
    /// than [`ANSWER_WAIT_S`] ago.
    pub fn waiting(&self, now_s: f64) -> bool {
        self.outstanding.is_some() && now_s - self.asked_s < ANSWER_WAIT_S
    }

    /// True while a burst's requests are still to go: its answers fill
    /// the filter, and the clock waits for the last.
    pub fn in_burst(&self) -> bool {
        self.burst_left > 0
    }

    /// Whether it has been asked in full since the start or the last reset,
    /// and waited for.
    pub fn asked_in_full(&self, now_s: f64) -> bool {
        self.asked && !self.in_burst() && !self.waiting(now_s)
    }

    /// What its best answer kept says of the clock, and how far that may be
    /// off by that answer alone, without what the filter counts for the
    /// missing ones, s.
    pub fn said(&self, now_s: f64) -> Option<(f64, f64)> {
        let v = self.vars?;
        let its_s = v.root_delay_s / 2.0 + v.root_dispersion_s;
        let kept = self.filter.stages().iter().filter(|s| s.valid);
        kept.map(|s| (s.offset_s, s.delay_s / 2.0 + s.dispersion_at(now_s) + its_s))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// Whether it has been asked after `since_s`, and has not answered.
    pub fn silent_since(&self, since_s: f64, now_s: f64) -> bool {
        self.asked_s > since_s
            && self.asked_in_full(now_s)
            && self.newest().is_none_or(|n| n.at_s <= since_s)
    }

    /// The reach register.
    pub fn reach(&self) -> u8 {
        self.reach
    }

    /// Where it stands.
    pub fn state(&self) -> SourceState {
        self.state
    }

    /// The server's variables from its last good answer.
    pub fn vars(&self) -> Option<ServerVars> {
        self.vars
    }

    /// The filter's last estimate.
    pub fn estimate(&self) -> Option<Estimate> {
        self.filter.estimate()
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

    /// Counters.
    pub fn stats(&self) -> SourceStats {
        self.stats
    }

    /// The root synchronization distance at `now_s`, s: half the root
    /// delay plus the path delay (at least MINDISP), plus the root
    /// dispersion, the peer dispersion grown since, and the jitter
    /// (RFC 5905 sections 10, 11.2.1 and Figure 25).
    pub fn root_distance_s(&self, now_s: f64) -> Option<f64> {
        let (e, v) = (self.estimate()?, self.vars?);
        Some(
            (v.root_delay_s + e.delay_s).max(MINDISP) / 2.0
                + v.root_dispersion_s
                + e.dispersion_at(now_s)
                + e.jitter_s,
        )
    }

    /// Whether the system process may use it at `now_s` (the accept rules
    /// of section 11.2.1), as candidate `id`; `own` lists the reference
    /// IDs this machine serves under, so a server synchronised to this
    /// machine is refused (a timing loop).
    pub fn candidate(
        &self,
        id: usize,
        now_s: f64,
        own: &[ReferenceId],
    ) -> Result<Candidate, Unfit> {
        if self.state != SourceState::Active {
            return Err(Unfit::Stopped);
        }
        if self.reach == 0 {
            return Err(Unfit::Unreachable);
        }
        let (Some(e), Some(v)) = (self.estimate(), self.vars) else {
            return Err(Unfit::NoData);
        };
        if v.leap == Leap::Unknown || v.stratum >= MAXSTRAT {
            return Err(Unfit::Unsynchronised);
        }
        let lambda = self.root_distance_s(now_s).unwrap_or(MAXDISP);
        if lambda > MAXDIST + PHI * self.interval_s() {
            return Err(Unfit::Distance(lambda));
        }
        if v.stratum > 1 && own.contains(&v.reference_id) {
            return Err(Unfit::Loop);
        }
        Ok(Candidate {
            id,
            offset_s: e.offset_s,
            root_distance_s: lambda,
            jitter_s: e.jitter_s,
            stratum: v.stratum,
        })
    }
}

/// Why a source is not a candidate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unfit {
    /// Stopped by a kiss.
    Stopped,
    /// Not heard in the last eight polls.
    Unreachable,
    /// No estimate yet.
    NoData,
    /// The server says it is not synchronised.
    Unsynchronised,
    /// Its root distance, s, is past the threshold.
    Distance(f64),
    /// The server is synchronised to this machine.
    Loop,
    /// A reference clock that NTP contradicts
    /// ([`crate::peers::REFCLOCK_LIMIT_S`]).
    Doubted,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{ServerState, reply};
    use crate::time::Interval;

    const T0: u64 = 0xE000_0000_0000_0000;

    fn ts(s: f64) -> Timestamp {
        Timestamp::from_bits(T0).add(Interval::from_seconds(s))
    }

    fn state() -> ServerState {
        ServerState {
            leap: Leap::None,
            stratum: 2,
            precision: -20,
            root_delay_s: 0.01,
            root_dispersion_s: 0.01,
            reference_id: ReferenceId::from_ascii("GNSS").unwrap(),
            reference_time: ts(-10.0),
        }
    }

    /// One exchange at `now_s` with a server `offset_s` ahead and a
    /// symmetric `delay_s`.
    fn exchange(
        s: &mut Source,
        now_s: f64,
        offset_s: f64,
        delay_s: f64,
        st: &ServerState,
    ) -> Received {
        let nonce = Timestamp::from_bits(0x1234_5678_9abc_def0 ^ (now_s as u64));
        let req = s.poll(now_s, nonce, ts(now_s)).expect("active");
        let at_server = ts(now_s + delay_s / 2.0 + offset_s);
        let answer = reply(&req, at_server, st, at_server).unwrap();
        s.receive(&answer, ts(now_s + delay_s), now_s + delay_s)
    }

    #[test]
    fn good_answers_fill_reach_and_the_filter() {
        let mut s = Source::new(SourceConfig::default(), -20, 0.0).unwrap();
        let st = state();
        let mut now = 0.0;
        // The first poll is a burst (unreachable at the start), which does
        // not move the reach register; then eight polls fill it.
        for k in 0..BCOUNT as usize + 8 {
            assert!(s.due(now));
            assert!(matches!(
                exchange(&mut s, now, 0.25, 0.02, &st),
                Received::Sample(_)
            ));
            if k < BCOUNT as usize - 1 {
                assert_eq!(s.next_s() - now, BURST_SPACING_S);
            }
            now = s.next_s();
        }
        assert_eq!(s.reach(), 0xff);
        let e = s.estimate().unwrap();
        assert!((e.offset_s - 0.25).abs() < 1e-6, "{e:?}");
        assert_eq!(s.stats().sent, 16);
        assert_eq!(s.interval_s(), 64.0);
        let c = s.candidate(0, now, &[]).unwrap();
        assert!(c.root_distance_s < 0.1, "{c:?}");
    }

    #[test]
    fn deny_stops_it_and_rate_slows_it() {
        let mut s = Source::new(SourceConfig::default(), -20, 0.0).unwrap();
        let req = s.poll(0.0, Timestamp::from_bits(99), ts(0.0)).unwrap();
        let kiss = crate::server::kiss(&req, ReferenceId::from_ascii("RATE").unwrap()).unwrap();
        assert_eq!(s.receive(&kiss, ts(0.01), 0.01), Received::Slowed(7));
        let req = s.poll(1.0, Timestamp::from_bits(100), ts(1.0)).unwrap();
        let mut kiss = crate::server::kiss(&req, ReferenceId::from_ascii("RATE").unwrap()).unwrap();
        // A server asking for a day gets two hours at most.
        kiss.header.poll = 17;
        assert_eq!(
            s.receive(&kiss, ts(1.01), 1.01),
            Received::Slowed(RATE_MAX_POLL)
        );
        let req = s.poll(2.0, Timestamp::from_bits(101), ts(2.0)).unwrap();
        let kiss = crate::server::kiss(&req, ReferenceId::from_ascii("DENY").unwrap()).unwrap();
        assert!(matches!(
            s.receive(&kiss, ts(2.01), 2.01),
            Received::Stopped(_)
        ));
        assert!(!s.due(1e9));
        assert!(s.poll(1e9, Timestamp::from_bits(102), ts(3.0)).is_none());
    }

    #[test]
    fn a_kiss_without_the_right_origin_is_ignored() {
        let mut s = Source::new(SourceConfig::default(), -20, 0.0).unwrap();
        let req = s.poll(0.0, Timestamp::from_bits(99), ts(0.0)).unwrap();
        let mut kiss = crate::server::kiss(&req, ReferenceId::from_ascii("DENY").unwrap()).unwrap();
        kiss.header.origin = Timestamp::from_bits(98);
        assert_eq!(
            s.receive(&kiss, ts(0.01), 0.01),
            Received::Ignored(Reject::Bogus)
        );
        assert_eq!(s.state(), SourceState::Active);
    }

    #[test]
    fn silence_backs_off_to_maxpoll() {
        let cfg = SourceConfig {
            iburst: false,
            ..SourceConfig::default()
        };
        let mut s = Source::new(cfg, -20, 0.0).unwrap();
        let mut now = 0.0;
        for k in 0..40u64 {
            s.poll(now, Timestamp::from_bits(k + 1), ts(now));
            now = s.next_s();
        }
        assert_eq!(s.poll_exponent(), cfg.maxpoll);
        assert_eq!(s.candidate(0, now, &[]), Err(Unfit::Unreachable));
    }

    #[test]
    fn three_silent_polls_add_a_dummy_and_eight_clear() {
        let cfg = SourceConfig {
            iburst: false,
            ..SourceConfig::default()
        };
        let mut s = Source::new(cfg, -20, 0.0).unwrap();
        let st = state();
        exchange(&mut s, 0.0, 0.0, 0.01, &st);
        let mut now = s.next_s();
        for k in 0..9u64 {
            s.poll(now, Timestamp::from_bits(k + 10), ts(now));
            now = s.next_s();
        }
        assert_eq!(s.estimate(), None, "cleared");
    }

    #[test]
    fn a_server_synchronised_to_us_is_a_loop() {
        let mut s = Source::new(SourceConfig::default(), -20, 0.0).unwrap();
        let mut st = state();
        let me = ReferenceId::from_ipv4(std::net::Ipv4Addr::new(192, 0, 2, 1));
        st.reference_id = me;
        let mut now = 0.0;
        for _ in 0..8 {
            exchange(&mut s, now, 0.0, 0.01, &st);
            now = s.next_s();
        }
        assert_eq!(s.candidate(0, now, &[me]), Err(Unfit::Loop));
        assert!(s.candidate(0, now, &[]).is_ok());
    }

    #[test]
    fn bad_exponents_are_refused() {
        for (a, b) in [(3, 10), (6, 18), (10, 6)] {
            let cfg = SourceConfig {
                minpoll: a,
                maxpoll: b,
                iburst: true,
                ..SourceConfig::default()
            };
            assert!(Source::new(cfg, -20, 0.0).is_err());
        }
    }

    fn ask(s: &mut Source, now: f64) -> Option<Packet> {
        s.poll(now, Timestamp::from_bits(now.to_bits() | 1), ts(now))
    }

    #[test]
    fn a_reset_at_a_long_poll_bursts_soon() {
        let mut s = Source::new(SourceConfig::default(), -20, 0.0).unwrap();
        for _ in 0..40 {
            let t = s.next_s();
            exchange(&mut s, t, 0.0, 0.001, &state());
            s.poll_up();
        }
        assert_eq!(s.poll_exponent(), 10);
        let now = s.next_s() - 1000.0;
        s.reset(now);
        let first = s.next_s();
        assert!(first - now <= 64.0, "{} s", first - now);
        let mut t = first;
        for _ in 0..8 {
            assert!(s.due(t));
            ask(&mut s, t).unwrap();
            t = s.next_s();
        }
        // The next poll on the grid is at most one and a half away.
        assert!(t - first < 14.0 + 96.0 + 1.0, "a burst of eight");
    }

    #[test]
    fn an_unreachable_server_gets_one_burst_then_single_requests() {
        let mut s = Source::new(SourceConfig::default(), -20, 0.0).unwrap();
        let (mut t, mut sent) = (0.0, 0);
        while t < 20.0 * 64.0 {
            ask(&mut s, t).unwrap();
            sent += 1;
            t = s.next_s();
        }
        // Eight in the burst, then one a poll.
        assert!((8 + 18..=8 + 20).contains(&sent), "{sent}");
        // It answers again: one burst fills the filter.
        exchange(&mut s, t, 0.0, 0.001, &state());
        let back = t;
        for _ in 0..7 {
            let t = s.next_s();
            exchange(&mut s, t, 0.0, 0.001, &state());
        }
        assert!(
            s.next_s() - back < 14.0 + 96.0 + 1.0,
            "{}",
            s.next_s() - back
        );
        assert!(s.root_distance_s(s.next_s()).unwrap() < 1.0);
    }

    #[test]
    fn a_rate_kiss_is_kept_to() {
        let mut s = Source::new(SourceConfig::default(), -20, 0.0).unwrap();
        let mut t = 0.0;
        for _ in 0..10 {
            exchange(&mut s, t, 0.0, 0.001, &state());
            t = s.next_s();
        }
        let mut req = ask(&mut s, t).unwrap();
        req.header.poll = 8;
        let kiss = crate::server::kiss(&req, ReferenceId(*b"RATE")).unwrap();
        assert!(matches!(s.receive(&kiss, ts(t), t), Received::Slowed(8)));
        let next = s.next_s();
        assert!((256.0..512.0).contains(&(next - t)), "{}", next - t);
        for _ in 0..5 {
            s.poll_down();
        }
        s.reset(t + 1.0);
        assert_eq!((s.poll_exponent(), s.next_s()), (8, next));
        // No burst either, though the reset left it unreachable.
        exchange(&mut s, next, 0.0, 0.001, &state());
        assert!((256.0..512.0).contains(&(s.next_s() - next)));
    }

    #[test]
    fn a_limit_on_the_poll_gives_way_to_a_rate_kiss_and_to_silence() {
        let mut s = Source::new(SourceConfig::default(), -20, 0.0).unwrap();
        let mut t = 0.0;
        for _ in 0..20 {
            exchange(&mut s, t, 0.0, 0.001, &state());
            s.poll_up();
            t = s.next_s();
        }
        assert_eq!(s.poll_exponent(), 10);
        s.poll_at_most(8, t - 1000.0);
        assert_eq!(s.poll_exponent(), 8);
        assert!(s.next_s() - (t - 1000.0) <= 384.0, "asked soon");
        // The server wants less: as it says.
        let t = s.next_s();
        let mut req = ask(&mut s, t).unwrap();
        req.header.poll = 11;
        let kiss = crate::server::kiss(&req, ReferenceId(*b"RATE")).unwrap();
        assert!(matches!(s.receive(&kiss, ts(t), t), Received::Slowed(11)));
        s.poll_at_most(8, t + 1.0);
        assert_eq!(s.poll_exponent(), 11);
        assert!(s.next_s() - t >= 2048.0, "{}", s.next_s() - t);
        // One that does not answer backs off all the same.
        let mut s = Source::new(SourceConfig::default(), -20, 0.0).unwrap();
        for _ in 0..60 {
            let t = s.next_s();
            ask(&mut s, t).unwrap();
            s.poll_at_most(8, t);
        }
        assert_eq!(s.poll_exponent(), 10);
    }

    #[test]
    fn sources_on_one_grid_are_asked_together_whatever_came_between() {
        let mut a = Source::new(SourceConfig::default(), -20, 100.0).unwrap();
        // Added 23.7 s later, so that its burst ends at another moment.
        let mut b = Source::new(SourceConfig::default(), -20, 123.7).unwrap();
        for s in [&mut a, &mut b] {
            s.set_grid(100.0);
            for _ in 0..12 {
                let t = s.next_s();
                exchange(s, t, 0.0, 0.001, &state());
            }
        }
        let phase = |s: &Source| (s.next_s() - 100.0) % 64.0;
        assert!(
            phase(&a) < 1e-6 && phase(&b) < 1e-6,
            "{} {}",
            phase(&a),
            phase(&b)
        );
        // A longer interval: every second round, and at least most of an
        // interval after the last.
        b.poll_up();
        let t = b.next_s();
        exchange(&mut b, t, 0.0, 0.001, &state());
        assert!((b.next_s() - 100.0) % 128.0 < 1e-6);
        assert!((64.0..=192.0).contains(&(b.next_s() - t)));
    }
}
