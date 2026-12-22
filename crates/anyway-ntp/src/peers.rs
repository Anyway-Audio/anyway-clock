// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Every source of a client together, with no I/O: servers, pools and
//! reference clocks, the system process over them, and the poll
//! interval's adjustment.
//!
//! The caller drives it: resolves the pool names [`Peers::pools_to_resolve`]
//! asks for, sends the requests [`Peers::due`] lists, hands every answer
//! to [`Peers::receive`] and every reference clock sample to
//! [`Peers::refclock_sample`], and calls [`Peers::update`] after each
//! answer or sample; an [`Update`] goes to the discipline (Stream's
//! shared `anyway-clock-discipline`, as a reading of `Method::Ntp`) and to
//! the server's offer.
//!
//! Poll interval. After each update, an offset within [`PGATE`] times the
//! system jitter counts as steady; [`STEADY_COUNT`] steady updates in a
//! row lengthen every server's poll by one step (up to its maxpoll), and
//! an offset past it shortens them by one (down to minpoll). This takes
//! the place of RFC 5905 section 11.3's poll adjustment, which belongs to
//! the discipline this crate does not have.
//!
//! The offset to steer by. RFC 5905's combine works on each filter's
//! least-delay sample, which can be up to eight polls old. A servo that
//! takes each offset as of now corrects again what it has corrected
//! since: in `anyway-ntpd`'s closed-loop simulation the newest samples do
//! several times better on quiet paths, and no worse on noisy ones. So, a
//! departure ([`SteerOn`]), the update also carries
//! [`Update::steer_offset_s`]: the survivors' newest samples, each taken
//! only if it is of this round ([`ROUND_S`]) and its delay exceeds
//! the filter's least delay by no more than [`STEER_DELAY_GATE`] jitters
//! [`STEER_DELAY_SHARE`] of that delay or
//! [`STEER_DELAY_FLOOR_S`], whichever is most (a sample
//! delayed in a queue is left out), combined with the same weights. The
//! selection still runs on the filters.
//!
//! Pool members are dropped and replaced when a kiss stops them or when
//! they are falsetickers in [`FALSE_LIMIT`] updates in a row. One that
//! has gone silent ([`Source::silent`]) makes its pool's name be looked up
//! again, and gives way to a new address if there is one.

use std::net::{IpAddr, SocketAddr};

use crate::packet::{Packet, ReferenceId};
use crate::pool::Pool;
use crate::refclock::{PPS_LOCK_S, Refclock, RefclockConfig};
use crate::select::Candidate;
use crate::source::{ANSWER_WAIT_S, Received, Source, SourceConfig, SourceState, Unfit};
use crate::system::{NoUpdate, PeerVars, System, SystemConfig, Update, reference_id_of};
use crate::time::Timestamp;

/// An offset within this many system jitters is steady.
pub const PGATE: f64 = 4.0;
/// Steady updates in a row before the poll lengthens.
pub const STEADY_COUNT: u32 = 8;
/// Falseticker updates in a row before a pool member is replaced.
pub const FALSE_LIMIT: u32 = 8;
/// A newest sample is used to steer only if its delay is within this many
/// jitters of its filter's least delay.
pub const STEER_DELAY_GATE: f64 = 3.0;
/// Or a sample whose delay is within this share of the least delay: the
/// offset jitter can be far smaller than the delay's spread (loopback,
/// a quiet LAN), and a gate on it alone would pass nothing.
pub const STEER_DELAY_SHARE: f64 = 0.25;
/// Or a sample at most this much slower than the least, s: what a thread
/// that wakes a little late adds, and worth half of it in offset. Over
/// loopback or one switch the least delay is some tens of microseconds,
/// and a share of that passes too few samples.
pub const STEER_DELAY_FLOOR_S: f64 = 50e-6;

/// Samples this close to an update are of its round, s: a round's requests
/// go out together, and an answer is waited for [`ANSWER_WAIT_S`].
pub const ROUND_S: f64 = ANSWER_WAIT_S + 1.0;

/// A pulse per second is numbered only while the last update is this
/// recent, s.
pub const PPS_UPDATE_AGE_S: f64 = 3600.0;

/// Where a source came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// A configured server.
    Server(SocketAddr),
    /// A member of pool `pool` (its index).
    Pool(usize, SocketAddr),
    /// A reference clock.
    Refclock(ReferenceId),
}

#[derive(Clone, Debug)]
enum Kind {
    Net(Box<Source>),
    Ref(Box<Refclock>),
}

#[derive(Clone, Debug)]
struct Entry {
    origin: Origin,
    kind: Kind,
    false_in_a_row: u32,
}

/// Settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeersConfig {
    /// Each server's and pool member's settings.
    pub source: SourceConfig,
    /// The system process's.
    pub system: SystemConfig,
    /// The port pool members are asked on.
    pub pool_port: u16,
    /// What the clock is steered on.
    pub steer_on: SteerOn,
}

impl Default for PeersConfig {
    fn default() -> Self {
        PeersConfig {
            source: SourceConfig::default(),
            system: SystemConfig::default(),
            pool_port: crate::PORT,
            steer_on: SteerOn::default(),
        }
    }
}

/// What the clock is steered on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SteerOn {
    /// The survivors' newest samples, one update per new sample of the
    /// system peer (the default; a departure from RFC 5905 section 11.2.3).
    #[default]
    Newest,
    /// The combined offset of the clock filters, one update per sample of
    /// the system peer the filter passes for the first time: section
    /// 11.2.3 as written.
    ///
    /// `paced` false is the rule alone: an update as each answer comes
    /// in, in a burst too. True adds what [`SteerOn::Newest`] does for the
    /// servo's sake: once a round, not in a burst, and at most once in
    /// half a poll.
    Filter {
        /// Whether updates wait for the round and the burst.
        paced: bool,
    },
}

/// One source as a status line shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceReport {
    /// Its id.
    pub id: usize,
    /// Where it came from.
    pub origin: Origin,
    /// The reach register (0xff for a reference clock with fresh samples).
    pub reach: u8,
    /// The poll exponent (0 for a reference clock).
    pub poll: i8,
    /// The filter's offset, s.
    pub offset_s: Option<f64>,
    /// Its jitter, s.
    pub jitter_s: Option<f64>,
    /// Its root distance now, s.
    pub root_distance_s: Option<f64>,
    /// Why it is not a candidate, if it is not.
    pub unfit: Option<Unfit>,
    /// Whether it is the system peer, a survivor, or a falseticker in the
    /// last update.
    pub role: Role,
}

/// A source's part in the last update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Not in it.
    None,
    /// The system peer.
    SystemPeer,
    /// A survivor of the cluster algorithm.
    Survivor,
    /// A truechimer cut by the cluster algorithm.
    Outlier,
    /// Cast off by the selection algorithm.
    Falseticker,
}

/// All the sources. See the module documentation.
#[derive(Clone, Debug)]
pub struct Peers {
    cfg: PeersConfig,
    precision: i8,
    entries: Vec<Option<Entry>>,
    pools: Vec<Pool>,
    system: System,
    own: Vec<ReferenceId>,
    steady: u32,
    last: Option<(Update, f64)>,
    candidates: Vec<usize>,
    last_peer_sample: Option<f64>,
    /// A sample came since the last [`Peers::update`]; from a reference
    /// clock.
    fresh: bool,
    fresh_ref: bool,
    /// When the last update was given.
    last_update_s: Option<f64>,
    /// The grid every source's polls are on: when the first was added.
    grid_s: Option<f64>,
}

impl Peers {
    /// No sources yet; `precision` is this machine's precision exponent.
    pub fn new(cfg: PeersConfig, precision: i8) -> Result<Self, String> {
        cfg.source.check()?;
        Ok(Peers {
            cfg,
            precision,
            entries: Vec::new(),
            pools: Vec::new(),
            system: System::new(cfg.system),
            own: Vec::new(),
            steady: 0,
            last: None,
            candidates: Vec::new(),
            last_peer_sample: None,
            fresh: false,
            fresh_ref: false,
            last_update_s: None,
            grid_s: None,
        })
    }

    /// The reference IDs this machine serves under (its addresses), so
    /// that a server synchronised to it is refused.
    pub fn set_own_reference_ids(&mut self, own: Vec<ReferenceId>) {
        self.own = own;
    }

    fn push(&mut self, e: Entry) -> usize {
        self.entries.push(Some(e));
        self.entries.len() - 1
    }

    /// A new source, asked at `now_s` for the first time and then in the
    /// others' rounds.
    fn source(&mut self, now_s: f64) -> Source {
        let mut s = Source::new(self.cfg.source, self.precision, now_s).expect("checked");
        s.set_grid(*self.grid_s.get_or_insert(now_s));
        s
    }

    /// Adds a server, first polled at `now_s`.
    pub fn add_server(&mut self, addr: SocketAddr, now_s: f64) -> usize {
        let s = self.source(now_s);
        self.push(Entry {
            origin: Origin::Server(addr),
            kind: Kind::Net(Box::new(s)),
            false_in_a_row: 0,
        })
    }

    /// Adds a pool name keeping `want` members; returns its index.
    pub fn add_pool(&mut self, name: &str, want: usize) -> usize {
        self.pools.push(Pool::new(name, want));
        self.pools.len() - 1
    }

    /// Adds a reference clock.
    pub fn add_refclock(&mut self, cfg: RefclockConfig) -> usize {
        self.push(Entry {
            origin: Origin::Refclock(cfg.reference_id),
            kind: Kind::Ref(Box::new(Refclock::new(cfg))),
            false_in_a_row: 0,
        })
    }

    /// The pools to resolve now: (index, name).
    pub fn pools_to_resolve(&self, now_s: f64) -> Vec<(usize, String)> {
        self.pools
            .iter()
            .enumerate()
            .filter(|(i, p)| p.wants_resolving(now_s, self.silent_members(*i).len()))
            .map(|(i, p)| (i, p.name().to_owned()))
            .collect()
    }

    /// The ids of pool `pool`'s members that have gone silent.
    fn silent_members(&self, pool: usize) -> Vec<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                matches!(e, Some(Entry { origin: Origin::Pool(p, _), kind: Kind::Net(s), .. })
                    if *p == pool && s.silent())
            })
            .map(|(id, _)| id)
            .collect()
    }

    /// Pool `pool` resolved to `addresses`: returns the ids of the
    /// sources added.
    pub fn resolved(&mut self, pool: usize, addresses: &[IpAddr], now_s: f64) -> Vec<usize> {
        let silent = self.silent_members(pool);
        let Some(p) = self.pools.get_mut(pool) else {
            return Vec::new();
        };
        // A silent member makes room for a new address, and only for one:
        // when the network is down, all of them are silent, and they are
        // what there is to go back to.
        let mut room = p.new_addresses(addresses, now_s);
        room = room.saturating_sub(p.missing());
        for id in silent.into_iter().take(room) {
            if let Some(Entry {
                origin: Origin::Pool(_, a),
                ..
            }) = self.entries[id].take()
            {
                p.remove(a.ip());
            }
        }
        let added = p.resolved(addresses, now_s);
        added
            .into_iter()
            .map(|a| {
                let s = self.source(now_s);
                self.push(Entry {
                    origin: Origin::Pool(pool, SocketAddr::new(a, self.cfg.pool_port)),
                    kind: Kind::Net(Box::new(s)),
                    false_in_a_row: 0,
                })
            })
            .collect()
    }

    /// The servers due a request at `now_s`: (id, address).
    pub fn due(&self, now_s: f64) -> Vec<(usize, SocketAddr)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(id, e)| {
                let e = e.as_ref()?;
                match (&e.kind, &e.origin) {
                    (Kind::Net(s), Origin::Server(a) | Origin::Pool(_, a)) if s.due(now_s) => {
                        Some((id, *a))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    /// When the next request is due (`None` with no server).
    pub fn next_due_s(&self) -> Option<f64> {
        self.entries
            .iter()
            .flatten()
            .filter_map(|e| match &e.kind {
                Kind::Net(s) if s.state() == SourceState::Active => Some(s.next_s()),
                _ => None,
            })
            .reduce(f64::min)
    }

    fn net(&mut self, id: usize) -> Option<&mut Source> {
        match self.entries.get_mut(id)?.as_mut()?.kind {
            Kind::Net(ref mut s) => Some(s),
            Kind::Ref(_) => None,
        }
    }

    /// The request for server `id` at `now_s` (see [`Source::poll`]).
    pub fn poll(
        &mut self,
        id: usize,
        now_s: f64,
        nonce: Timestamp,
        sent: Timestamp,
    ) -> Option<Packet> {
        self.net(id)?.poll(now_s, nonce, sent)
    }

    /// Moves T1 of server `id`'s outstanding request.
    pub fn set_sent(&mut self, id: usize, sent: Timestamp) {
        if let Some(s) = self.net(id) {
            s.set_sent(sent);
        }
    }

    /// An answer from server `id`. A pool member stopped by a kiss is
    /// dropped from its pool, which then asks for another.
    pub fn receive(
        &mut self,
        id: usize,
        packet: &Packet,
        received: Timestamp,
        now_s: f64,
    ) -> Received {
        let Some(s) = self.net(id) else {
            return Received::Unexpected;
        };
        let r = s.receive(packet, received, now_s);
        self.fresh |= matches!(r, Received::Sample(_));
        if matches!(r, Received::Stopped(_)) {
            self.drop_pool_member(id, now_s);
        }
        r
    }

    fn drop_pool_member(&mut self, id: usize, now_s: f64) {
        if let Some(Some(Entry {
            origin: Origin::Pool(p, a),
            ..
        })) = self.entries.get(id)
        {
            let (p, a) = (*p, a.ip());
            self.pools[p].drop_member(a, now_s);
            self.entries[id] = None;
        }
    }

    /// A sample of reference clock `id` (see [`Refclock::add`]).
    pub fn refclock_sample(
        &mut self,
        id: usize,
        offset_s: f64,
        error_s: f64,
        leap: crate::packet::Leap,
        now_s: f64,
    ) {
        if let Some(Some(Entry {
            kind: Kind::Ref(r), ..
        })) = self.entries.get_mut(id)
        {
            r.add(offset_s, error_s, leap, now_s);
            self.fresh_ref = true;
        }
    }

    /// Grants reference clock `id` until `until_s` (or revokes, `None`).
    pub fn grant(&mut self, id: usize, until_s: Option<f64>) {
        if let Some(Some(Entry {
            kind: Kind::Ref(r), ..
        })) = self.entries.get_mut(id)
        {
            match until_s {
                Some(t) => r.grant(t),
                None => r.revoke(),
            }
        }
    }

    /// Revokes every grant (the machine was suspended, say).
    pub fn revoke_all(&mut self) {
        for e in self.entries.iter_mut().flatten() {
            if let Kind::Ref(r) = &mut e.kind {
                r.revoke();
            }
        }
    }

    /// The settings of reference clock `id`.
    pub fn refclock_config(&self, id: usize) -> Option<RefclockConfig> {
        match &self.entries.get(id)?.as_ref()?.kind {
            Kind::Ref(r) => Some(r.config()),
            Kind::Net(_) => None,
        }
    }

    /// The id of the reference clock serving as `reference_id`.
    pub fn refclock_id(&self, reference_id: ReferenceId) -> Option<usize> {
        self.entries.iter().position(|e| {
            e.as_ref()
                .is_some_and(|e| e.origin == Origin::Refclock(reference_id))
        })
    }

    fn numbered(&self, now_s: f64) -> bool {
        self.last
            .as_ref()
            .is_some_and(|(u, at)| now_s - at < PPS_UPDATE_AGE_S && u.offset_s.abs() < PPS_LOCK_S)
    }

    fn candidate(&self, id: usize, e: &Entry, now_s: f64) -> Result<Candidate, Unfit> {
        match &e.kind {
            Kind::Net(s) => s.candidate(id, now_s, &self.own),
            Kind::Ref(r) => r.candidate(id, now_s, self.numbered(now_s)),
        }
    }

    fn vars(&self, id: usize, now_s: f64) -> PeerVars {
        let e = self.entries[id].as_ref().expect("a candidate");
        match (&e.kind, &e.origin) {
            (Kind::Net(s), Origin::Server(a) | Origin::Pool(_, a)) => {
                let (est, v) = (
                    s.estimate().expect("a candidate"),
                    s.vars().expect("a candidate"),
                );
                PeerVars {
                    leap: v.leap,
                    stratum: v.stratum,
                    root_delay_s: v.root_delay_s,
                    root_dispersion_s: v.root_dispersion_s,
                    delay_s: est.delay_s,
                    dispersion_s: est.dispersion_at(now_s),
                    jitter_s: est.jitter_s,
                    at_s: est.at_s,
                    sample_at_s: est.sample_at_s,
                    reference_id: reference_id_of(a.ip()),
                    reference_time: v.reference_time,
                }
            }
            (Kind::Ref(r), _) => r.vars(now_s, Timestamp::from_bits(0)).expect("a candidate"),
            _ => unreachable!("a server has an address"),
        }
    }

    /// Runs the system process at `now_s` (see
    /// [`System::update`]). A reference clock's reference time is left
    /// zero here; the caller sets it from the update's time.
    pub fn update(&mut self, now_s: f64, allow_panic: bool) -> Result<Update, NoUpdate> {
        let cands: Vec<Candidate> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(id, e)| self.candidate(id, e.as_ref()?, now_s).ok())
            .collect();
        self.candidates = cands.iter().map(|c| c.id).collect();
        (self.fresh, self.fresh_ref) = (false, false);
        let newest_only = self.cfg.steer_on == SteerOn::Newest;
        let paced = self.paced();
        let before = self.system.clone();
        let mut system = std::mem::take(&mut self.system);
        let r = system.update_with(
            &cands,
            |id| self.vars(id, now_s),
            now_s,
            allow_panic,
            !newest_only,
        );
        self.system = system;
        // One update per new sample of the system peer (not per new
        // filter estimate, which may not come for several polls).
        let r = r.and_then(|mut u| {
            // A burst fills the filter; the clock waits for its last
            // answer (section 13.1) rather than steer on samples 2 s apart.
            if let Some(Entry {
                kind: Kind::Net(s), ..
            }) = self.entries.get(u.system_peer).and_then(Option::as_ref)
                && paced
                && s.in_burst()
            {
                // Not used, so still new when the burst ends.
                self.system = before;
                return Err(NoUpdate::Stale);
            }
            // At most one update in half a poll. The answers of a round are
            // milliseconds apart: when the system peer changes between two
            // of them, the servo would take their difference for a huge
            // frequency error.
            let interval_s = match self.entries.get(u.system_peer).and_then(Option::as_ref) {
                Some(Entry {
                    kind: Kind::Net(s), ..
                }) => s.interval_s(),
                Some(Entry {
                    kind: Kind::Ref(r), ..
                }) => r.config().interval_s,
                None => 0.0,
            };
            if paced
                && self
                    .last_update_s
                    .is_some_and(|t| now_s - t < interval_s / 2.0)
            {
                self.system = before;
                return Err(NoUpdate::Stale);
            }
            if !newest_only {
                self.last_update_s = Some(now_s);
                u.steer_offset_s = Some(u.offset_s);
                return Ok(u);
            }
            let newest = self.newest_at(u.system_peer);
            if newest.is_none_or(|t| self.last_peer_sample.is_some_and(|l| t <= l)) {
                return Err(NoUpdate::Stale);
            }
            self.last_peer_sample = newest;
            self.last_update_s = Some(now_s);
            u.steer_offset_s = self.steer_offset(&u, now_s);
            Ok(u)
        });
        self.housekeeping(now_s, r.as_ref().ok());
        if let Ok(u) = &r {
            // The fresh offset, not the combined one: a filter's least-
            // delay sample can be polls old and look steady when it is not.
            let theta = u.steer_offset_s.unwrap_or(u.offset_s);
            if theta.abs() < PGATE * u.jitter_s {
                self.steady += 1;
                if self.steady >= STEADY_COUNT {
                    self.steady = 0;
                    self.each_net(Source::poll_up);
                }
            } else {
                self.steady = 0;
                self.each_net(Source::poll_down);
            }
            self.last = Some((u.clone(), now_s));
        }
        r
    }

    /// Whether it is time for [`Peers::update`]: a sample came in, and no
    /// answer of its round is still to come from a reachable server (or a reference clock's did,
    /// which waits for nobody).
    /// Under the RFC's rule alone, as soon as a sample came in.
    pub fn ready(&self, now_s: f64) -> bool {
        self.fresh_ref
            || (self.fresh && !self.paced())
            || (self.fresh
                && !self
                    .entries
                    .iter()
                    .flatten()
                    .any(|e| matches!(&e.kind, Kind::Net(s) if s.reach() != 0 && s.waiting(now_s))))
    }

    fn paced(&self) -> bool {
        self.cfg.steer_on != (SteerOn::Filter { paced: false })
    }

    fn newest_at(&self, id: usize) -> Option<f64> {
        match &self.entries.get(id)?.as_ref()?.kind {
            Kind::Net(s) => s.newest().map(|n| n.at_s),
            Kind::Ref(r) => r.newest().map(|n| n.at_s),
        }
    }

    fn steer_offset(&self, u: &Update, now_s: f64) -> Option<f64> {
        let (mut sum, mut weights) = (0.0, 0.0);
        for &id in &u.survivors {
            let Some(e) = self.entries.get(id).and_then(Option::as_ref) else {
                continue;
            };
            let (newest, est, interval_s, lambda) = match &e.kind {
                Kind::Net(s) => (
                    s.newest(),
                    s.estimate(),
                    s.interval_s(),
                    s.root_distance_s(now_s),
                ),
                Kind::Ref(r) => (
                    r.newest(),
                    r.estimate(),
                    r.config().interval_s,
                    r.root_distance_s(now_s),
                ),
            };
            let (Some(n), Some(est), Some(lambda)) = (newest, est, lambda) else {
                continue;
            };
            // Of this round: the clock has been moved since any older one,
            // which would only say where it was. (A reference clock sends
            // its samples when it likes, one interval apart.)
            if now_s - n.at_s > interval_s.min(ROUND_S)
                || n.delay_s
                    > est.delay_s
                        + (STEER_DELAY_GATE * est.jitter_s)
                            .max(STEER_DELAY_SHARE * est.delay_s)
                            .max(STEER_DELAY_FLOOR_S)
            {
                continue;
            }
            let w = 1.0 / lambda.max(1e-9);
            sum += n.offset_s * w;
            weights += w;
        }
        (weights > 0.0).then(|| sum / weights)
    }

    fn each_net(&mut self, f: fn(&mut Source)) {
        for e in self.entries.iter_mut().flatten() {
            if let Kind::Net(s) = &mut e.kind {
                f(s);
            }
        }
    }

    fn housekeeping(&mut self, now_s: f64, u: Option<&Update>) {
        let mut drop = Vec::new();
        for (id, e) in self.entries.iter_mut().enumerate() {
            let Some(e) = e else { continue };
            if let Some(u) = u {
                if u.falsetickers.contains(&id) {
                    e.false_in_a_row += 1;
                } else if self.candidates.contains(&id) {
                    e.false_in_a_row = 0;
                }
            }
            if let (Origin::Pool(..), Kind::Net(_)) = (&e.origin, &e.kind)
                && e.false_in_a_row >= FALSE_LIMIT
            {
                drop.push(id);
            }
        }
        for id in drop {
            self.drop_pool_member(id, now_s);
        }
    }

    /// The clock was stepped: every source and the system start afresh
    /// (RFC 5905 section 11.2.3).
    pub fn after_step(&mut self, now_s: f64) {
        for e in self.entries.iter_mut().flatten() {
            match &mut e.kind {
                Kind::Net(s) => s.reset(now_s),
                Kind::Ref(r) => r.reset(),
            }
        }
        self.system.reset();
        self.steady = 0;
        self.last = None;
        self.last_peer_sample = None;
        self.last_update_s = None;
        (self.fresh, self.fresh_ref) = (false, false);
    }

    /// The last update and its time.
    pub fn last_update(&self) -> Option<&(Update, f64)> {
        self.last.as_ref()
    }

    /// Every source, for a status line.
    pub fn report(&self, now_s: f64) -> Vec<SourceReport> {
        let role = |id: usize| match &self.last {
            Some((u, _)) if u.system_peer == id => Role::SystemPeer,
            Some((u, _)) if u.survivors.contains(&id) => Role::Survivor,
            Some((u, _)) if u.falsetickers.contains(&id) => Role::Falseticker,
            Some(_) if self.candidates.contains(&id) => Role::Outlier,
            _ => Role::None,
        };
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(id, e)| {
                let e = e.as_ref()?;
                let unfit = self.candidate(id, e, now_s).err();
                Some(match &e.kind {
                    Kind::Net(s) => SourceReport {
                        id,
                        origin: e.origin.clone(),
                        reach: s.reach(),
                        poll: s.poll_exponent(),
                        offset_s: s.estimate().map(|x| x.offset_s),
                        jitter_s: s.estimate().map(|x| x.jitter_s),
                        root_distance_s: s.root_distance_s(now_s),
                        unfit,
                        role: role(id),
                    },
                    Kind::Ref(r) => SourceReport {
                        id,
                        origin: e.origin.clone(),
                        reach: if unfit == Some(Unfit::Unreachable) {
                            0
                        } else {
                            0xff
                        },
                        poll: 0,
                        offset_s: r.estimate().map(|x| x.offset_s),
                        jitter_s: r.estimate().map(|x| x.jitter_s),
                        root_distance_s: r.root_distance_s(now_s),
                        unfit,
                        role: role(id),
                    },
                })
            })
            .collect()
    }
}
