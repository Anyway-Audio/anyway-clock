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
use crate::rate::{Rate, Watch};
use crate::refclock::{PPS_LOCK_S, Refclock, RefclockConfig, RefclockKind, STALE_INTERVALS};
use crate::select::{Candidate, NMIN, cluster, combine, overlap, select};
use crate::source::{ANSWER_WAIT_S, MAXDIST, Received, Source, SourceConfig, SourceState, Unfit};
use crate::system::{
    NoUpdate, PANICT, PeerVars, STEPT, System, SystemConfig, Update, reference_id_of,
};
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

/// A reference clock further than this from the time the servers agree on
/// is doubted, s: Anyway Clock's own limit for GNSS against NTP
/// (`ntp_limit_ms`, 100).
pub const REFCLOCK_LIMIT_S: f64 = 0.1;
/// The fewest agreeing servers that can cast doubt on a reference clock
/// (Anyway Clock's `ntp_min_sources`).
pub const REFCLOCK_CHECKERS: usize = 2;

/// The most the clock steered moves against the right time between two
/// readings, s/s: 500 ppm set (the kernel's most), and its own error.
const MOST_SLEW: f64 = 6e-4;
/// More than a crystal drifts whose steering is accounted for
/// ([`Peers::slewed`]), s/s.
const MOST_DRIFT: f64 = 1e-4;
/// While a reference clock leads, the servers are asked at least every
/// 2^this s, 256: only they can show that it drifts, and what it may have
/// drifted since they last did is in the error stated.
const CHECK_POLL: i8 = 8;
/// See [`allow_for_differences`].
const FAR: f64 = 3.0;
/// Servers that have not answered for so long have nothing more to say of a
/// reference clock's drift, s: eight polls of [`CHECK_POLL`], as many as the
/// reach register holds.
const SILENT_S: f64 = 2048.0;

/// Servers of which no majority agrees say nothing by the RFC (section
/// 11.2.1), and the clock stays where it is. That is right while it is among
/// them, or they are far apart; but not when it is off by much more than
/// they differ by ([`FAR`] times), nor when they differ by less than
/// `near_s`, about the step threshold, so that going to their middle can do no more harm than
/// that: then each is allowed for by as much more as they differ, which is
/// in the error stated.
fn allow_for_differences(cands: &mut [Candidate], near_s: f64) {
    let offsets = || cands.iter().map(|c| c.offset_s);
    let least_s = offsets().fold(f64::INFINITY, f64::min);
    let most_s = offsets().fold(f64::NEG_INFINITY, f64::max);
    let apart_s = most_s - least_s;
    let off_s = if least_s > 0.0 { least_s } else { -most_s };
    if cands.len() > 1 && (apart_s < near_s || off_s > FAR * apart_s) {
        for c in cands {
            c.root_distance_s += apart_s;
        }
    }
}

/// How the clock was moved, for [`Peers::slewed`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Moved {
    /// Ahead by steering it, beyond what its crystal needs, s.
    pub by_s: f64,
    /// Give or take, beyond PHI, s.
    pub within_s: f64,
    /// Ahead by its frequency adjustment, all of it, s.
    pub adjusted_s: f64,
    /// In how many seconds.
    pub for_s: f64,
    /// The adjustment its crystal needs, by what the servers showed, s/s.
    pub needed: f64,
    /// How far that may be off, s/s.
    pub give: f64,
}

/// What the newest samples say to steer by ([`Peers::steer_offset`]).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Steer {
    /// This offset, s, by a majority that agrees.
    By(f64),
    /// None of theirs is new, or good enough.
    Nothing,
    /// The middle of what they say, no majority of which agrees, s; `None`
    /// when nothing is new.
    Middle(Option<f64>),
}

/// Answers this close together are of one burst, s.
const MINPOLL_S: f64 = 16.0;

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
    /// A reference clock the servers contradict, or a pulse that one with
    /// a full time does.
    doubted: bool,
    /// Of a server: how it stood to each reference clock at its last
    /// answer.
    against: Vec<Against>,
    /// Of a reference clock: how the servers that agree stand to it, by
    /// the last evidence there was. Kept when they fall silent.
    check: Option<Check>,
    /// Of a reference clock: when it (last) appeared or jumped, and its last
    /// sample.
    seen_s: Option<(f64, f64)>,
    /// Of a reference clock: how far it has jumped since the servers last
    /// said anything of it, s. It was wrong before that or is wrong now.
    jumped_s: f64,
    /// See [`Peers::disputed_s`].
    disputed_s: f64,
    watch: Watch,
    /// What its last two samples showed.
    rate: Option<Rate>,
    /// A reference clock's drift ([`Peers::drift`]) while the servers spoke
    /// of it, s/s, and how far that has taken it since they checked it, s.
    drift: (f64, f64),
    drifted_s: f64,
}

impl Entry {
    /// The offset of its newest sample, s.
    fn newest_offset_s(&self) -> Option<f64> {
        match &self.kind {
            Kind::Net(s) => s.newest(),
            Kind::Ref(r) => r.newest(),
        }
        .map(|n| n.offset_s)
    }
}

/// One server against one reference clock. The difference of the two does
/// not depend on the clock steered, which both were measured against: it
/// holds whatever that has done since.
#[derive(Clone, Copy, Debug)]
struct Against {
    id: usize,
    /// The server less the reference, s, and how far that may be off. (To a
    /// pulse, whole seconds too many: the same number for every server, as
    /// long as the clock steered is not stepped.)
    diff_s: f64,
    distance_s: f64,
    at_s: f64,
}

/// The servers' verdict on a reference clock, s: right time less the
/// reference's, the interval they agree on and their combined word.
#[derive(Clone, Copy, Debug)]
struct Check {
    low_s: f64,
    high_s: f64,
    middle_s: f64,
    /// When they last answered.
    at_s: f64,
    /// As of when `middle_s` is, their answers being of different times:
    /// their mean, weighted as the answers are.
    as_of_s: f64,
}

impl Check {
    /// Whether the reference, right to `error_s`, is outside what they
    /// agree on: then one side is wrong about itself.
    fn outside(&self, error_s: f64) -> bool {
        self.low_s > error_s || self.high_s < -error_s
    }
}

/// How the servers that agree stand to the reference clock that leads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Apart {
    /// How far their combined word is from it, s.
    pub apart_s: f64,
    /// Whether it is outside what they, and it, state of themselves.
    pub outside: bool,
}

fn whole_seconds_off(kind: RefclockKind, x_s: f64) -> f64 {
    match kind {
        RefclockKind::Time => x_s,
        RefclockKind::Pps => x_s - x_s.round(),
    }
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

/// How long servers that agree on a step past PANICT wait for the others, s,
/// unless they are most of those configured: false ones may be the first to
/// answer. After that, those that answer decide.
pub const DATE_WAIT_S: f64 = 300.0;

/// Whether an offset past PANICT (1000 s) may be acted on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LargeStep {
    /// Never ([`NoUpdate::Panic`]).
    Refuse,
    /// When this many servers agree on it, or, with `refclock`, when it
    /// comes from a trusted reference clock. Without, a reference clock's
    /// is held back ([`NoUpdate::Held`]).
    Agreed {
        /// How many servers.
        servers: usize,
        /// How many there are to be: until most of these agree, others are
        /// waited for, [`DATE_WAIT_S`] at the most.
        configured: usize,
        /// Whether a reference clock may do it alone.
        refclock: bool,
    },
    /// Always: whoever runs it vouches for the sources.
    Allow,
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
    /// When servers first agreed on a date past PANICT that is not set yet.
    date_since_s: Option<f64>,
    /// A sample came since the last [`Peers::update`]; from a reference
    /// clock.
    fresh: bool,
    fresh_ref: bool,
    /// When the last update was given.
    last_update_s: Option<f64>,
    /// When the clock steered was last known to be in the right second.
    second_known_s: Option<f64>,
    /// By how much the clock was adjusted ahead in all, s.
    adjusted_s: f64,
    /// The adjustment the crystal needs, and how far that may be off, s/s.
    needed: (f64, f64),
    /// The time of the last call that gave one, s.
    now_s: f64,
    /// What the servers' and the reference clocks' samples showed of the
    /// crystal and nobody has taken yet.
    rates: (Vec<Rate>, Vec<Rate>),
    /// How far off the servers' last update put the clock, s, kept up with
    /// the steering.
    servers_said_s: Option<f64>,
    /// The grid every source's polls are on: when the first was added,
    /// and [`Peers::shift_grid`].
    grid_s: Option<f64>,
    grid_shift_s: f64,
}

/// See [`Peers::first_bursts`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirstBursts {
    /// A server has answered.
    pub answered: bool,
    /// Those that have are done with their burst.
    pub in_full: bool,
    /// And so are the others.
    pub all: bool,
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
            date_since_s: None,
            fresh: false,
            fresh_ref: false,
            last_update_s: None,
            second_known_s: None,
            servers_said_s: None,
            adjusted_s: 0.0,
            needed: (0.0, MOST_DRIFT),
            now_s: 0.0,
            rates: (Vec::new(), Vec::new()),
            grid_s: None,
            grid_shift_s: 0.0,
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
        s.set_grid(*self.grid_s.get_or_insert(now_s + self.grid_shift_s));
        s
    }

    /// The id of the server or pool member at `addr`, if there is one.
    fn at(&self, addr: SocketAddr) -> Option<usize> {
        let same = |a: &SocketAddr| {
            a.ip().to_canonical() == addr.ip().to_canonical() && a.port() == addr.port()
        };
        self.entries.iter().position(|e| {
            matches!(e, Some(Entry { origin: Origin::Server(a) | Origin::Pool(_, a), .. }) if same(a))
        })
    }

    /// Adds a server, first polled at `now_s`; returns its id. The same
    /// address and port again is the same server: it has one voice.
    pub fn add_server(&mut self, addr: SocketAddr, now_s: f64) -> usize {
        if let Some(id) = self.at(addr) {
            return id;
        }
        let s = self.source(now_s);
        self.push(Entry {
            origin: Origin::Server(addr),
            kind: Kind::Net(Box::new(s)),
            false_in_a_row: 0,
            doubted: false,
            against: Vec::new(),
            check: None,
            seen_s: None,
            jumped_s: 0.0,
            disputed_s: 0.0,
            watch: Watch::default(),
            rate: None,
            drift: (0.0, 0.0),
            drifted_s: 0.0,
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
            doubted: false,
            against: Vec::new(),
            check: None,
            seen_s: None,
            jumped_s: 0.0,
            disputed_s: 0.0,
            watch: Watch::default(),
            rate: None,
            drift: (0.0, 0.0),
            drifted_s: 0.0,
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
        // A server that is a source already (configured, or in another
        // pool) is not one again.
        let port = self.cfg.pool_port;
        let addresses: Vec<IpAddr> = addresses
            .iter()
            .copied()
            .filter(|a| {
                !self
                    .at(SocketAddr::new(*a, port))
                    .is_some_and(|id| !matches!(&self.entries[id], Some(e) if matches!(e.origin, Origin::Pool(q, _) if q == pool)))
            })
            .collect();
        let addresses = &addresses[..];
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
                    doubted: false,
                    against: Vec::new(),
                    check: None,
                    seen_s: None,
                    jumped_s: 0.0,
                    disputed_s: 0.0,
                    watch: Watch::default(),
                    rate: None,
                    drift: (0.0, 0.0),
                    drifted_s: 0.0,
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

    /// Puts server `id`'s request due at `now_s` off by a poll: it could
    /// not be made.
    pub fn postpone(&mut self, id: usize, now_s: f64) {
        if let Some(s) = self.net(id) {
            s.postpone(now_s);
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
        let sets = s.stats().set;
        let r = s.receive(packet, received, now_s);
        let set = s.stats().set > sets;
        self.now_s = self.now_s.max(now_s);
        if matches!(r, Received::Sample(_)) {
            self.fresh = true;
            self.weigh(id, now_s);
            self.watch(id, now_s, set);
        }
        if matches!(r, Received::Stopped(_)) {
            self.drop_pool_member(id, now_s);
        }
        r
    }

    /// The newest sample of `id` says something of the crystal's rate. If it
    /// contradicts the ones before (`set`), either the server's clock was
    /// set or the crystal changed. The other servers tell which; a server
    /// alone shows a crystal's rate twice, and a step once.
    fn watch(&mut self, id: usize, now_s: f64, set: bool) {
        let adjusted_s = self.adjusted_s;
        let Some(Some(e)) = self.entries.get_mut(id) else {
            return;
        };
        // (Near half a second a pulse's offset may be from either second.)
        let pulse = matches!(&e.kind, Kind::Ref(r) if r.config().kind == RefclockKind::Pps);
        if e.doubted || (pulse && e.newest_offset_s().is_some_and(|o| o.abs() > 0.4)) {
            (e.watch, e.rate) = (Watch::default(), None);
            return;
        }
        let (stages, of_net) = match &e.kind {
            Kind::Net(s) => (s.stages(), true),
            Kind::Ref(r) => (r.stages(), false),
        };
        let n = stages[0];
        let delays: Vec<f64> = stages
            .iter()
            .filter(|s| s.valid)
            .map(|s| s.delay_s)
            .collect();
        // (With a few answers none can be called slow or fast yet.)
        if !n.valid || (of_net && delays.len() < 3) {
            return;
        }
        // Slower than its fastest by so much, it is off by up to half of
        // that, and as much as the others usually are. (By the delays: the
        // offsets scatter by the crystal's drift too, while it is not
        // known.)
        let least_s = delays.iter().copied().fold(f64::INFINITY, f64::min);
        let squares: f64 = delays.iter().map(|d| (d - least_s).powi(2)).sum();
        let usual_s = (squares / delays.len() as f64).sqrt();
        let noise_s = (n.delay_s - least_s).max(usual_s) / 2.0;
        let rate = e
            .watch
            .sample(n.offset_s, noise_s, n.delay_s, adjusted_s, now_s);
        if let Some(rate) = rate {
            let before = e.rate.replace(rate);
            let again = before.is_some_and(|b| {
                (b.needed - rate.needed).abs() <= 3.0 * b.std.hypot(rate.std) + 3e-6
            });
            let alone = self.servers_with_a_rate() < 2;
            if of_net && (!self.rate_agreed(id) || (set && alone && !again)) {
                return;
            }
            let to = if of_net {
                &mut self.rates.0
            } else {
                &mut self.rates.1
            };
            to.push(rate);
        }
    }

    /// Servers that answered one of their last eight polls.
    fn servers_heard(&self) -> usize {
        let heard = |e: &&Entry| matches!(&e.kind, Kind::Net(s) if s.reach() != 0);
        self.entries.iter().flatten().filter(heard).count()
    }

    /// How far off, s, the servers that agreed on the last update have said
    /// since that the clock may be: when no other update can be made of it,
    /// it belongs in the error stated all the same. While a round is still
    /// coming in (`in_round`) the word of one of several is not enough. And
    /// whether it is off for sure, by the word of more than one of several:
    /// it has run off, and goes on.
    pub fn said_since(&self, now_s: f64, in_round: bool) -> Option<(f64, bool)> {
        let (u, at_s) = self.last.as_ref()?;
        let of = |id: &usize| match &self.entries.get(*id)?.as_ref()?.kind {
            Kind::Net(s) => {
                let n = s.newest().filter(|n| n.at_s > *at_s)?;
                Some((n.offset_s.abs(), s.newest_distance_s(now_s)?))
            }
            Kind::Ref(_) => None,
        };
        let since: Vec<(f64, f64)> = u.truechimers.iter().filter_map(of).collect();
        let mut said: Vec<f64> = since.iter().map(|(o, d)| o + d).collect();
        said.sort_by(|a, b| b.total_cmp(a));
        let several = usize::from(u.truechimers.len() > 1);
        let sure = since.iter().filter(|(o, d)| o > d).count() > several;
        let nth = if in_round { several } else { 0 };
        said.get(nth).map(|s| (*s, sure))
    }

    fn servers_with_a_rate(&self) -> usize {
        let of = |e: &&Entry| matches!(e.kind, Kind::Net(_)) && e.rate.is_some();
        self.entries.iter().flatten().filter(of).count()
    }

    /// Whether server `id`'s rate is one of a majority of the servers' that
    /// agree, so far as any have shown one: a false server may drift.
    fn rate_agreed(&self, id: usize) -> bool {
        let rates: Vec<Candidate> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(id, e)| {
                let e = e.as_ref()?;
                let rate = e.rate.filter(|_| matches!(e.kind, Kind::Net(_)))?;
                Some(Candidate {
                    id,
                    offset_s: rate.needed,
                    // (The crystal wanders too: a few ppm between two.)
                    root_distance_s: 3.0 * rate.std + 3e-6,
                    jitter_s: 0.0,
                    stratum: 1,
                })
            })
            .collect();
        // (The first to show one, while others are there that have not yet,
        // may be the one that is wrong.)
        rates.len() < 2 && self.servers_heard() < 2
            || overlap(&rates).is_some_and(|(agreed, _)| {
                2 * agreed.len() > rates.len() && agreed.iter().any(|a| a.id == id)
            })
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

    /// Server `id` has answered: how it stands to each reference clock that
    /// is there, and so what the servers together say of them.
    fn weigh(&mut self, id: usize, now_s: f64) {
        let Some(Some(Entry {
            kind: Kind::Net(s), ..
        })) = self.entries.get(id)
        else {
            return;
        };
        // (With its last answers lost, what its filter holds.)
        let newest = s
            .newest()
            .map(|n| n.offset_s)
            .zip(s.newest_distance_s(now_s));
        let kept = s
            .estimate()
            .map(|e| e.offset_s)
            .zip(s.root_distance_s(now_s));
        let Some((its_offset_s, distance_s)) = newest.or(kept) else {
            return;
        };
        let refs: Vec<(usize, Against)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(id, e)| {
                let Kind::Ref(r) = &e.as_ref()?.kind else {
                    return None;
                };
                let (sample, cfg) = (r.newest()?, r.config());
                let age_s = now_s - sample.at_s;
                // Between the two the clock steered may have been slewed.
                (age_s <= 2.0 * cfg.interval_s).then(|| {
                    let a = Against {
                        id,
                        diff_s: its_offset_s - sample.offset_s,
                        distance_s: distance_s + MOST_SLEW * age_s.abs(),
                        at_s: now_s,
                    };
                    (id, a)
                })
            })
            .collect();
        for (r, new) in refs {
            if let Some(Some(e)) = self.entries.get_mut(id) {
                match e.against.iter_mut().find(|a| a.id == r) {
                    // Of a burst, the answer that says most.
                    Some(a) if now_s - a.at_s < MINPOLL_S && a.distance_s < new.distance_s => {}
                    Some(a) => *a = new,
                    None => e.against.push(new),
                }
            }
            self.check(r, now_s);
        }
    }

    /// Whether server `id` can be asked about a reference clock: it could be
    /// used, but for the distance of its filter.
    fn may_say(&self, id: usize, now_s: f64) -> bool {
        matches!(self.entries.get(id), Some(Some(Entry { kind: Kind::Net(s), .. }))
            if matches!(s.candidate(id, now_s, &self.own), Ok(_) | Err(Unfit::Distance(_))))
    }

    /// The leap second that most of the servers that can be used announce,
    /// if there are at least `servers` of them.
    pub fn servers_leap(&self, now_s: f64, servers: usize) -> Option<crate::packet::Leap> {
        let (insert, delete, all) = self.leaps_announced(now_s);
        let most = |n: usize| all >= servers && 2 * n > all;
        if most(insert) {
            Some(crate::packet::Leap::Insert)
        } else {
            most(delete).then_some(crate::packet::Leap::Delete)
        }
    }

    /// How many servers that can be used announce a second to be inserted,
    /// how many one to be deleted, and how many there are.
    pub fn leaps_announced(&self, now_s: f64) -> (usize, usize, usize) {
        use crate::packet::Leap;
        let said: Vec<Leap> = (0..self.entries.len())
            .filter(|id| self.may_say(*id, now_s))
            .filter_map(|id| match &self.entries[id].as_ref()?.kind {
                Kind::Net(s) => Some(s.vars()?.leap),
                Kind::Ref(_) => None,
            })
            .collect();
        let count = |l: Leap| said.iter().filter(|s| **s == l).count();
        (count(Leap::Insert), count(Leap::Delete), said.len())
    }

    /// Whether server `id` is one that has not been reached (lately): it may
    /// have come back.
    fn may_answer(&self, id: usize, now_s: f64) -> bool {
        matches!(self.entries.get(id), Some(Some(Entry { kind: Kind::Net(s), .. }))
            if matches!(s.candidate(id, now_s, &self.own), Err(Unfit::Unreachable)))
    }

    /// What the servers that can be used say of reference clock `r`: kept
    /// as it was when fewer than [`REFCLOCK_CHECKERS`] of them, a majority,
    /// agree.
    fn check(&mut self, r: usize, now_s: f64) {
        let Some(kind) = self.refclock_config(r).map(|c| c.kind) else {
            return;
        };
        let drift = self.drift(r);
        let said: Vec<Candidate> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(id, e)| {
                let e = e.as_ref()?;
                let Kind::Net(s) = &e.kind else { return None };
                // (The filter's distance is seconds during a burst; the
                // sample's own is what counts here.)
                if !self.may_say(id, now_s) {
                    return None;
                }
                let a = e.against.iter().find(|a| a.id == r)?;
                // (The reference may have drifted since, unseen.)
                let grown = (drift.0 + drift.1).max(crate::PHI);
                let distance_s = a.distance_s + grown * (now_s - a.at_s).max(0.0);
                (distance_s < MAXDIST).then(|| Candidate {
                    id,
                    offset_s: a.diff_s,
                    root_distance_s: distance_s,
                    jitter_s: s.estimate().map_or(distance_s, |e| e.jitter_s),
                    stratum: s.vars().map_or(1, |v| v.stratum),
                })
            })
            .collect();
        // (On the full time, against a pulse too: a server wrong by any
        // number of seconds and a bit would pass for right otherwise.)
        let Some((agreed, (low_s, high_s))) = overlap(&said) else {
            return;
        };
        if agreed.len() < REFCLOCK_CHECKERS {
            return;
        }
        let (survivors, psi_s) = cluster(&agreed, NMIN);
        let Some(all) = combine(&survivors, psi_s) else {
            return;
        };
        // If it drifts steadily, what they say together, and the drift since
        // the mean time of that, is where it is now.
        let (mut sum, mut weights) = (0.0, 0.0);
        for c in &survivors {
            let e = self.entries[c.id].as_ref();
            let a = e.and_then(|e| e.against.iter().find(|a| a.id == r));
            if let Some(a) = a {
                let w = 1.0 / c.root_distance_s.max(1e-9);
                sum += w * a.at_s;
                weights += w;
            }
        }
        let as_of_s = if weights > 0.0 { sum / weights } else { now_s };
        let middle_s = all.offset_s;
        // From here on, to the nearest second for a pulse.
        let whole_s = middle_s - whole_seconds_off(kind, middle_s);
        if whole_s.abs() > 0.5 {
            // The clock is not in the second they say.
            self.second_known_s = None;
        }
        if let Some(Some(e)) = self.entries.get_mut(r) {
            e.check = Some(Check {
                low_s: low_s - whole_s,
                high_s: high_s - whole_s,
                middle_s: middle_s - whole_s,
                at_s: now_s,
                as_of_s,
            });
            e.jumped_s = 0.0;
            e.drift = drift;
            e.drifted_s = drift.0 * (now_s - as_of_s);
        }
    }

    /// A sample of reference clock `id` (see [`Refclock::add`]).
    ///
    /// A jump between two samples, more than the clock steered can have
    /// moved, is the reference's own: what is known of it is moved with it,
    /// so that it counts at once and not at the servers' next poll. One
    /// that appears (again) has to be looked at afresh: the servers are
    /// asked now, and until they have answered it does not lead
    /// ([`Peers::update`]).
    pub fn refclock_sample(
        &mut self,
        id: usize,
        offset_s: f64,
        error_s: f64,
        leap: crate::packet::Leap,
        now_s: f64,
    ) {
        self.now_s = self.now_s.max(now_s);
        let Some(Some(e)) = self.entries.get_mut(id) else {
            return;
        };
        let Kind::Ref(r) = &mut e.kind else { return };
        let (kind, interval_s) = (r.config().kind, r.config().interval_s);
        let before = r.newest();
        r.add(offset_s, error_s, leap, now_s);
        let gone = e
            .seen_s
            .is_none_or(|(_, last)| now_s - last > STALE_INTERVALS * interval_s);
        self.fresh_ref = true;
        let jump_s = before.filter(|_| !gone).and_then(|b| {
            let by_s = whole_seconds_off(kind, offset_s - b.offset_s);
            (by_s.abs() > 3.0 * MOST_DRIFT * (now_s - b.at_s).max(0.0) + 2.0 * error_s)
                .then_some(by_s)
        });
        let since_s = match e.seen_s {
            Some((since, _)) if !gone && jump_s.is_none() => since,
            _ => now_s,
        };
        e.seen_s = Some((since_s, now_s));
        if gone {
            e.disputed_s = 0.0;
        }
        if let Some(by_s) = jump_s {
            e.jumped_s += by_s;
            if let Some(c) = &mut e.check {
                c.low_s -= by_s;
                c.high_s -= by_s;
                c.middle_s -= by_s;
            }
            if kind == RefclockKind::Time {
                // The clock was put in its second by one that was wrong, or
                // is now.
                self.second_known_s = None;
            }
            let all = self.entries.iter_mut().flatten();
            for a in all.flat_map(|e| &mut e.against).filter(|a| a.id == id) {
                a.diff_s -= by_s;
            }
        }
        if gone {
            // What the servers were to it before says nothing now.
            for e in self.entries.iter_mut().flatten() {
                e.against.retain(|a| a.id != id);
            }
        }
        if (gone || jump_s.is_some())
            && let Some(Some(e)) = self.entries.get_mut(id)
        {
            (e.watch, e.rate) = (Watch::default(), None);
        }
        self.watch(id, now_s, false);
        if gone {
            // They have said where the clock was, and that has been kept up
            // with it: enough for a first look.
            for id in 0..self.entries.len() {
                self.weigh(id, now_s);
            }
        }
        if gone || jump_s.is_some() {
            self.ask_now(now_s);
        }
    }

    /// What the samples since the last call showed of the crystal: the
    /// servers', and the reference clocks'.
    pub fn take_rates(&mut self) -> (Vec<Rate>, Vec<Rate>) {
        std::mem::take(&mut self.rates)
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
        self.second_known_s
            .is_some_and(|at| now_s - at < PPS_UPDATE_AGE_S)
    }

    /// What update `u` says of the second the clock steered is in. A pulse
    /// says nothing of it, but keeps the clock there if it was known.
    fn number(&mut self, u: &Update, now_s: f64) {
        let by_pulse = matches!(self.entries.get(u.system_peer), Some(Some(Entry { kind: Kind::Ref(r), .. }))
            if r.config().kind == RefclockKind::Pps);
        if by_pulse {
            self.second_known_s = self.second_known_s.map(|_| now_s);
        } else {
            // (By the whole error stated: which second it is in is not known
            // from an update that allows for half of one.)
            let off_s = u.root_distance_s();
            self.second_known_s = (off_s < PPS_LOCK_S).then_some(now_s);
        }
    }

    fn candidate(&self, id: usize, e: &Entry, now_s: f64) -> Result<Candidate, Unfit> {
        let c = self.undoubted(id, e, now_s)?;
        if e.doubted {
            return Err(Unfit::Doubted);
        }
        Ok(c)
    }

    /// Whether reference clock `id` may be used at `now_s`: granted, fresh
    /// and not doubted.
    pub fn refclock_usable(&self, id: usize, now_s: f64) -> bool {
        matches!(self.entries.get(id), Some(Some(e))
            if matches!(e.kind, Kind::Ref(_)) && self.candidate(id, e, now_s).is_ok())
    }

    /// The servers check the reference clocks: what they said at their last
    /// answers ([`Check`]), against each one's own stated error.
    ///
    /// One with a full time is doubted when they put it more than
    /// [`REFCLOCK_LIMIT_S`] off, further than both sides allow, and
    /// trusted again within half of that. Up to there it leads, and how
    /// far they put it is added to the error stated ([`Peers::update`]).
    ///
    /// A pulse per second says nothing of which second it marks, nor
    /// whether its edge is the right one, so less is excused: it is doubted
    /// as soon as it is outside what the servers agree on, or further from
    /// a usable full time than both their stated errors. Only one of those
    /// that finds it right clears the doubt; that either has gone does not.
    fn doubt(&mut self, refs: &[Candidate]) {
        let of = |e: &Option<Entry>| match e {
            Some(Entry {
                kind: Kind::Ref(r),
                check,
                doubted,
                ..
            }) => Some((r.config().kind, r.stated_error_s()?, *check, *doubted)),
            _ => None,
        };
        let mut full: Option<(f64, f64)> = None;
        for c in refs {
            let Some((RefclockKind::Time, error_s, check, mut doubted)) = of(&self.entries[c.id])
            else {
                continue;
            };
            if let Some(k) = check {
                if k.middle_s.abs() > REFCLOCK_LIMIT_S && k.outside(error_s) {
                    doubted = true;
                } else if k.middle_s.abs() < REFCLOCK_LIMIT_S / 2.0 {
                    doubted = false;
                }
            }
            if let Some(e) = &mut self.entries[c.id] {
                // The second it had put the clock in is doubted with it.
                if doubted && !e.doubted {
                    self.second_known_s = None;
                }
                e.doubted = doubted;
            }
            if !doubted && full.is_none_or(|(_, best)| error_s < best) {
                full = Some((c.offset_s, error_s));
            }
        }
        for c in refs {
            let Some((RefclockKind::Pps, error_s, check, doubted)) = of(&self.entries[c.id]) else {
                continue;
            };
            let by_time = full.map(|(at_s, time_error_s)| {
                whole_seconds_off(RefclockKind::Pps, c.offset_s - at_s).abs()
                    > time_error_s + error_s
            });
            let by_servers = check.map(|k| k.outside(error_s));
            let verdict = match (by_time, by_servers) {
                (Some(true), _) | (_, Some(true)) => true,
                (None, None) => doubted,
                _ => false,
            };
            if let Some(e) = &mut self.entries[c.id] {
                e.doubted = verdict;
            }
        }
    }

    /// Whether reference clock `id` appeared, or jumped, after the servers
    /// last said anything of it, though there are enough of them to:
    /// `servers` are those that may ([`Peers::may_say`]). Once every one of them has
    /// answered since, or been asked and not answered, they have been heard, if only to disagree among
    /// themselves.
    fn unheard(&self, id: usize, servers: &[usize], now_s: f64) -> bool {
        let Some(Some(Entry {
            seen_s: Some((since, _)),
            check,
            ..
        })) = self.entries.get(id)
        else {
            return false;
        };
        // (Not at the same moment: that answer may have come first.)
        let heard = |id: &usize| {
            self.newest_at(*id).is_some_and(|t| t > *since)
                || matches!(self.entries.get(*id), Some(Some(Entry { kind: Kind::Net(s), .. }))
                    if s.silent_since(*since, now_s))
        };
        servers.len() >= REFCLOCK_CHECKERS
            && check.is_none_or(|c| c.at_s <= *since)
            && !servers.iter().all(heard)
    }

    /// How the servers stand to reference clock `id`, by the last they said;
    /// or, if they never have, how far it has jumped.
    pub fn apart(&self, id: usize) -> Option<Apart> {
        match self.entries.get(id)?.as_ref()? {
            Entry {
                kind: Kind::Ref(r),
                check: Some(c),
                ..
            } => Some(Apart {
                apart_s: c.middle_s.abs(),
                outside: c.outside(r.stated_error_s()?),
            }),
            Entry { jumped_s, .. } if *jumped_s != 0.0 => Some(Apart {
                apart_s: jumped_s.abs(),
                outside: true,
            }),
            _ => None,
        }
    }

    /// How fast reference clock `id` drifts, s/s, by what its own samples
    /// show of the crystal against what the servers' do: what is beyond the
    /// noise of both, and what may be on top.
    fn drift(&self, id: usize) -> (f64, f64) {
        let (needed, give) = self.needed;
        match self.entries.get(id) {
            Some(Some(Entry { rate: Some(r), .. })) => {
                let (apart, noise) = ((r.needed - needed).abs(), r.std + give);
                // (Seen, it counts with all it may be.)
                if apart > noise {
                    (apart + noise, 0.0)
                } else {
                    (0.0, apart + noise)
                }
            }
            _ => (0.0, MOST_DRIFT + give),
        }
    }

    /// Whether at least [`REFCLOCK_CHECKERS`] servers have said something of
    /// reference clock `id` in the last [`SILENT_S`].
    fn spoken_of(&self, id: usize) -> bool {
        let now_s = self.now_s;
        let spoke = |e: &&Entry| {
            let mut said = e.against.iter();
            said.any(|a| a.id == id && now_s - a.at_s < SILENT_S)
        };
        self.entries.iter().flatten().filter(spoke).count() >= REFCLOCK_CHECKERS
    }

    /// How far reference clock `id` may have drifted, and the clock with it,
    /// since the servers last checked it, s. A drift that was seen goes on
    /// counting when they fall silent; one that may be counts for
    /// [`SILENT_S`] and no more: a reference that showed none is trusted
    /// alone then, as one with no servers is, and must not be stopped by
    /// their silence.
    fn drifted_s(&self, id: usize, now_s: f64) -> f64 {
        match self.entries.get(id) {
            Some(Some(Entry {
                check: Some(c),
                drift,
                drifted_s,
                ..
            })) => drifted_s + drift.1 * (now_s - c.as_of_s).clamp(0.0, SILENT_S),
            _ => 0.0,
        }
    }

    /// Whether the servers have said anything of reference clock `id` since
    /// it last appeared or jumped.
    fn checked_since(&self, id: usize) -> bool {
        matches!(self.entries.get(id), Some(Some(Entry {
            seen_s: Some((since, _)),
            check: Some(c),
            ..
        })) if c.at_s > *since)
    }

    /// How far reference clock `id` is from what the servers say, or from
    /// another reference clock, s, if by more than they may be off.
    pub fn contradiction_s(&self, id: usize) -> Option<f64> {
        let by_servers = self.apart(id).filter(|a| a.outside).map(|a| a.apart_s);
        let by_other = match self.entries.get(id) {
            Some(Some(e)) => e.disputed_s,
            _ => 0.0,
        };
        Some(by_servers.unwrap_or(0.0).max(by_other)).filter(|s| *s > 0.0)
    }

    /// How far off `c` may be by another reference clock's word, s: kept
    /// when that one falls silent, until the servers have settled it or the
    /// two agree.
    fn disputed_s(&mut self, c: &Candidate, refs: &[Candidate], settled: bool) -> f64 {
        let now_s = self.contradicted_s(c, refs);
        // By the servers' last word, before they have checked it.
        let by_servers_s = match (self.servers_said_s, self.refclock_config(c.id)) {
            (Some(o), Some(cfg)) if !self.checked_since(c.id) => {
                whole_seconds_off(cfg.kind, o - c.offset_s).abs()
            }
            _ => 0.0,
        };
        let Some(Some(e)) = self.entries.get_mut(c.id) else {
            return 0.0;
        };
        if settled {
            e.disputed_s = 0.0;
        } else if refs.len() > 1 {
            e.disputed_s = now_s;
        }
        if by_servers_s > 0.0 {
            return e.disputed_s.max(by_servers_s);
        }
        e.disputed_s
    }

    /// How far another reference clock is from `c`, s, if by more than both
    /// say they may be off: one of the two is wrong, and which of them is
    /// for the servers to say.
    fn contradicted_s(&self, c: &Candidate, refs: &[Candidate]) -> f64 {
        let of = |id: usize| match self.entries.get(id) {
            Some(Some(Entry {
                kind: Kind::Ref(r), ..
            })) => Some((r.config().kind, r.stated_error_s()?)),
            _ => None,
        };
        let Some((kind, error_s)) = of(c.id) else {
            return 0.0;
        };
        refs.iter()
            .filter(|o| o.id != c.id)
            .filter_map(|o| {
                let (its_kind, its_error_s) = of(o.id)?;
                let pulse = [kind, its_kind].contains(&RefclockKind::Pps);
                let to = if pulse {
                    RefclockKind::Pps
                } else {
                    RefclockKind::Time
                };
                let by_s = whole_seconds_off(to, o.offset_s - c.offset_s).abs();
                (by_s > error_s + its_error_s).then_some(by_s)
            })
            .fold(0.0, f64::max)
    }

    fn undoubted(&self, id: usize, e: &Entry, now_s: f64) -> Result<Candidate, Unfit> {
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
    ///
    /// A usable reference clock is trusted for the time by itself: the
    /// servers only check it ([`REFCLOCK_LIMIT_S`]). They are never
    /// averaged with it, and cannot outvote it by a delay they share. But
    /// how far from it they put the time is added to the root dispersion:
    /// one side is that wrong, and which is not known.
    pub fn update(&mut self, now_s: f64, large: LargeStep) -> Result<Update, NoUpdate> {
        let (refs, servers): (Vec<Candidate>, Vec<Candidate>) = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(id, e)| self.undoubted(id, e.as_ref()?, now_s).ok())
            .partition(|c| self.is_refclock(c.id));
        self.doubt(&refs);
        let said_by: Vec<usize> = (0..self.entries.len())
            .filter(|id| self.may_say(*id, now_s) || self.may_answer(*id, now_s))
            .collect();
        // The one that leads goes on, unless another is much better: the
        // servo starts afresh with each.
        let leads = self.last.as_ref().map(|(u, _)| u.system_peer);
        let rank = |c: &Candidate| {
            let share = if leads == Some(c.id) { 0.25 } else { 1.0 };
            c.root_distance_s * share
        };
        let all_refs = refs.clone();
        let trusted = refs
            .into_iter()
            .filter(|c| !self.doubted(c.id) && !self.unheard(c.id, &said_by, now_s))
            .min_by(|a, b| rank(a).total_cmp(&rank(b)));
        let min = match trusted {
            Some(_) => 1,
            None => self.cfg.system.min_candidates,
        };
        let mut cands = trusted.map_or(servers, |c| vec![c]);
        if select(&cands).is_none() {
            // (Once so, half as much more: at the very edge it would come and
            // go.)
            let middle = matches!(&self.last, Some((l, _)) if l.middle);
            let near_s = if middle { 1.5 * STEPT } else { STEPT };
            allow_for_differences(&mut cands, near_s);
        }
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
            true,
            !newest_only,
            min,
        );
        self.system = system;
        let r = r.and_then(|mut u| {
            if let Some(c) = trusted {
                let by_servers = self.apart(c.id);
                let settled = by_servers.is_some_and(|a| !a.outside) && self.checked_since(c.id);
                let disputed_s = self.disputed_s(&c, &all_refs, settled);
                u.root_dispersion_s += by_servers.map_or(0.0, |a| a.apart_s).max(disputed_s);
                u.root_dispersion_s += self.drifted_s(c.id, now_s);
            }
            let may = match large {
                LargeStep::Refuse => false,
                LargeStep::Agreed { refclock, .. } if trusted.is_some() => refclock,
                LargeStep::Agreed {
                    servers,
                    configured,
                    ..
                } => self.agree_on_date(&u, servers, configured, now_s),
                LargeStep::Allow => true,
            };
            if u.offset_s.abs() > PANICT && !may {
                self.system = before.clone();
                let held = trusted.is_some() && matches!(large, LargeStep::Agreed { .. });
                return Err(if held {
                    NoUpdate::Held(u.offset_s)
                } else {
                    NoUpdate::Panic(u.offset_s)
                });
            }
            Ok(u)
        });
        // One update per new sample of the system peer (not per new
        // filter estimate, which may not come for several polls).
        let r = r.and_then(|mut u| {
            // A burst fills the filter; the clock waits for its last
            // answer (section 13.1) rather than steer on samples 2 s apart.
            // Of any survivor: at two samples or three a false server's
            // distance is still wide enough to pass for a right one's.
            let in_burst = |id: &usize| {
                matches!(self.entries.get(*id), Some(Some(Entry { kind: Kind::Net(s), .. })) if s.in_burst())
            };
            if paced && u.truechimers.iter().any(in_burst) {
                // Not used, so still new when the burst ends.
                self.system = before;
                return Err(NoUpdate::Stale);
            }
            // At most one update in half a poll. The answers of a round are
            // milliseconds apart: when the system peer changes between two
            // of them, the servo would take their difference for a huge
            // frequency error.
            // (Not after a reference clock: its last one was a second ago.)
            let interval_s = self.interval_s(&u);
            let taken_over = !self.is_refclock(u.system_peer)
                && matches!(&self.last, Some((l, _)) if self.is_refclock(l.system_peer));
            if paced
                && !taken_over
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
            // A new sample of any survivor will do: the system peer may be
            // one that a RATE kiss has put on a poll of hours.
            let newest = u
                .truechimers
                .iter()
                .filter_map(|id| self.newest_at(*id))
                .reduce(f64::max);
            if newest.is_none_or(|t| self.last_peer_sample.is_some_and(|l| t <= l)) {
                return Err(NoUpdate::Stale);
            }
            self.last_peer_sample = newest;
            self.last_update_s = Some(now_s);
            let steer = self.steer_offset(&u, now_s);
            u.steer_offset_s = match steer {
                Steer::By(o) => Some(o),
                Steer::Nothing => None,
                Steer::Middle(o) => o,
            };
            u.middle = matches!(steer, Steer::Middle(_));
            // (They may differ by more than they state and still agree on
            // the date.)
            let date = match large {
                LargeStep::Refuse => false,
                LargeStep::Agreed {
                    servers,
                    configured,
                    ..
                } => self.agree_on_date(&u, servers, configured, now_s),
                LargeStep::Allow => true,
            };
            if u.middle && !date && u.steer_offset_s.is_some_and(|o| o.abs() > PANICT) {
                self.system = before;
                return Err(NoUpdate::Panic(u.steer_offset_s.unwrap_or(u.offset_s)));
            }
            // The dispersion has the combined offset in it (section 11.2.3),
            // which may be of samples from before the clock was last moved:
            // what is still to be steered out counts, if it is more.
            // The newest answers bound it all the same, when none is good
            // enough to steer by or too few agree.
            let (least_s, most_s) = self.newest_bounds_s(&u, now_s);
            let now_off_s = match steer {
                Steer::By(o) => o.abs().max(least_s),
                Steer::Middle(_) => {
                    self.widest_s(&u, now_s) - (u.root_distance_s() - u.offset_s.abs())
                }
                Steer::Nothing => most_s - u.root_distance_s(),
            };
            u.root_dispersion_s += (now_off_s - u.offset_s.abs()).max(0.0);
            // The true time is in the interval the majority agrees on. That
            // is not always within the system peer's own distance: a false
            // server passes, and may lead, while the right ones have few
            // answers in their filters and allow for a lot.
            if !self.is_refclock(u.system_peer) {
                let (low_s, high_s) = u.interval_s;
                let most_s = low_s.abs().max(high_s.abs());
                let others = self.outnumbered(&u, now_s);
                let most_s = most_s.max(others.map_or(0.0, |(s, _)| s));
                u.root_dispersion_s += (most_s - u.root_distance_s()).max(0.0);
                if others.is_some_and(|(_, contradicted)| contradicted) {
                    // Not to be steered by, before the others have been
                    // heard in full.
                    u.steer_offset_s = None;
                    u.outvoted = true;
                }
            }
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
            if self.is_refclock(u.system_peer) {
                self.each_net(|s| s.poll_at_most(CHECK_POLL, now_s));
            }
            if !u.outvoted {
                self.number(u, now_s);
                if !self.is_refclock(u.system_peer) {
                    self.servers_said_s = Some(u.steer_offset_s.unwrap_or(u.offset_s));
                }
            }
            self.last = Some((u.clone(), now_s));
        }
        r
    }

    /// Whether it is time for [`Peers::update`]: a sample came in, and no
    /// answer of its round is still to come from a reachable server (or a
    /// reference clock's did, which waits for nobody).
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

    /// How far apart the updates like `u` are, s: the shortest poll of its
    /// survivors.
    pub fn interval_s(&self, u: &Update) -> f64 {
        let of = |id: &usize| match &self.entries.get(*id)?.as_ref()?.kind {
            Kind::Net(s) => Some(s.interval_s()),
            Kind::Ref(r) => Some(r.config().interval_s),
        };
        let all = self.cfg.steer_on == SteerOn::Newest;
        let ids = if all {
            &u.survivors[..]
        } else {
            std::slice::from_ref(&u.system_peer)
        };
        ids.iter().filter_map(of).reduce(f64::min).unwrap_or(0.0)
    }

    /// Whether the servers contradict reference clock `id`.
    pub fn doubted(&self, id: usize) -> bool {
        matches!(self.entries.get(id), Some(Some(e)) if e.doubted)
    }

    /// Whether any server has answered at `now_s`; whether every one that
    /// has is done with its first burst; and whether the others have been
    /// asked in full and waited for too.
    pub fn first_bursts(&self, now_s: f64) -> FirstBursts {
        let mut b = FirstBursts {
            answered: false,
            in_full: true,
            all: true,
        };
        for e in self.entries.iter().flatten() {
            let Kind::Net(s) = &e.kind else { continue };
            if s.state() != SourceState::Active {
                continue;
            }
            let done = s.asked_in_full(now_s);
            b.all &= done;
            if s.reach() != 0 {
                b.answered = true;
                b.in_full &= done;
            }
        }
        b
    }

    /// Asks every server now rather than at its next poll: what the clock
    /// was led by has ended. See [`Source::ask_now`].
    pub fn ask_now(&mut self, now_s: f64) {
        for e in self.entries.iter_mut().flatten() {
            if let Kind::Net(s) = &mut e.kind {
                s.ask_now(now_s);
            }
        }
    }

    /// After a gap in the answers: every poll starts at its shortest again.
    pub fn poll_shortest(&mut self, now_s: f64) {
        self.each_net(|s| s.poll_shortest(now_s));
    }

    /// Moves the grid the polls are on by `by_s`, before any source is
    /// added: the caller's random number. Machines that start together
    /// (after a power cut) would otherwise ask in step for ever. The first
    /// request of each goes out at once all the same.
    pub fn shift_grid(&mut self, by_s: f64) {
        self.grid_shift_s = by_s;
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

    fn is_refclock(&self, id: usize) -> bool {
        matches!(self.entries.get(id), Some(Some(e)) if matches!(e.kind, Kind::Ref(_)))
    }

    /// How far off the clock is at least, and at most, by the survivors'
    /// newest answers alone, however slow, s: the least that any of them
    /// allows of each. The clock may have drifted since; at least so
    /// far off it is only by those of this round.
    fn newest_bounds_s(&self, u: &Update, now_s: f64) -> (f64, f64) {
        let of = |id: &usize| match &self.entries.get(*id)?.as_ref()?.kind {
            Kind::Net(s) => {
                let n = s.newest()?;
                let drift_s = MOST_DRIFT * (now_s - n.at_s).max(0.0);
                let give_s = s.newest_distance_s(now_s)? + drift_s;
                let off_s = n.offset_s.abs();
                let least = (now_s - n.at_s <= ROUND_S).then(|| (off_s - give_s).max(0.0));
                Some((least, off_s + give_s))
            }
            Kind::Ref(_) => None,
        };
        let all: Vec<(Option<f64>, f64)> = u.truechimers.iter().filter_map(of).collect();
        let least = all.iter().filter_map(|a| a.0).reduce(f64::min);
        let most = all.iter().map(|a| a.1).reduce(f64::min);
        (least.unwrap_or(0.0), most.unwrap_or(0.0))
    }

    /// When no more than half of the servers that have answered lately are
    /// behind the update, the others being unfit only for the answers that
    /// are missing in their filters (the best they gave is good enough by
    /// itself): how far off those put the clock at the most, s, and
    /// whether any of them contradicts it. A false server can be the only
    /// one left where answers are lost.
    fn outnumbered(&self, u: &Update, now_s: f64) -> Option<(f64, bool)> {
        let (mut all, mut most_s, mut contradicted) = (0, 0.0f64, false);
        let (low_s, high_s) = u.interval_s;
        for (id, e) in self.entries.iter().enumerate() {
            let Some(Entry {
                kind: Kind::Net(s), ..
            }) = e
            else {
                continue;
            };
            let Some((its_offset_s, give_s)) = s.said(now_s).filter(|_| s.reach() != 0) else {
                continue;
            };
            let behind = u.truechimers.contains(&id);
            if !behind && (u.falsetickers.contains(&id) || give_s >= MAXDIST) {
                continue;
            }
            all += 1;
            if !behind {
                most_s = most_s.max(its_offset_s.abs() + give_s);
                contradicted |= its_offset_s < low_s - give_s || its_offset_s > high_s + give_s;
            }
        }
        (2 * u.truechimers.len() <= all).then_some((most_s, contradicted))
    }

    /// Whose agreement counts: those that passed the selection, and those
    /// it passed over that are within [`STEPT`] of what the others agree on.
    /// Those are not plainly false: while little is known of the crystal, or
    /// the filters fill, one of a camp may be out and the rest in.
    fn voters(&self, u: &Update, now_s: f64) -> Vec<usize> {
        let (low_s, high_s) = u.interval_s;
        let near = |id: &&usize| match self.entries.get(**id) {
            Some(Some(Entry {
                kind: Kind::Net(s), ..
            })) => s
                .said(now_s)
                .is_some_and(|(o, _)| o > low_s - STEPT && o < high_s + STEPT),
            _ => false,
        };
        let passed_over = u.falsetickers.iter().filter(near);
        u.truechimers.iter().chain(passed_over).copied().collect()
    }

    /// The survivors' newest samples combined. They have not been through
    /// the selection, which works on the filters: so they go through it
    /// here, each with the distance of the sample alone, which the true
    /// offset is within for every server that is right about itself. A
    /// server that was good and now lies is cast off at its first sample.
    /// A survivor that has not answered this round has its vote by the best
    /// answer kept of it (they are kept up with the steering,
    /// [`Peers::slewed`]), but only new samples are steered by.
    fn steer_offset(&self, u: &Update, now_s: f64) -> Steer {
        let voters = self.voters(u, now_s);
        let mut votes: Vec<Candidate> = Vec::new();
        let mut new: Vec<(Candidate, f64)> = Vec::new();
        for &id in &voters {
            let Some(e) = self.entries.get(id).and_then(Option::as_ref) else {
                continue;
            };
            let (newest, est, interval_s, lambda, alone, kept) = match &e.kind {
                Kind::Net(s) => (
                    s.newest(),
                    s.estimate(),
                    s.interval_s(),
                    s.root_distance_s(now_s),
                    s.newest_distance_s(now_s),
                    s.said(now_s),
                ),
                Kind::Ref(r) => (
                    r.newest(),
                    r.estimate(),
                    r.config().interval_s,
                    r.root_distance_s(now_s),
                    r.root_distance_s(now_s),
                    None,
                ),
            };
            let Some(est) = est else { continue };
            let of = |offset_s, root_distance_s| Candidate {
                id,
                offset_s,
                root_distance_s,
                jitter_s: est.jitter_s,
                stratum: 0,
            };
            // Of this round, and not much slower than its best. (A reference
            // clock sends its samples when it likes, one interval apart.)
            let good = newest.filter(|n| {
                let slower_s = (STEER_DELAY_GATE * est.jitter_s)
                    .max(STEER_DELAY_SHARE * est.delay_s)
                    .max(STEER_DELAY_FLOOR_S);
                now_s - n.at_s <= interval_s.min(ROUND_S) && n.delay_s <= est.delay_s + slower_s
            });
            if let (Some(n), Some(lambda), Some(alone)) = (good, lambda, alone) {
                let c = of(n.offset_s, alone);
                votes.push(c);
                new.push((c, 1.0 / lambda.max(1e-9)));
            } else if let Some((offset_s, distance_s)) = kept {
                votes.push(of(offset_s, distance_s));
            }
        }
        // Agreement is judged over all that passed the selection. The
        // clustering prunes them to a few, and what is a majority of those
        // may not be one of them all: of two camps of three, two and one.
        let Some((agreed, _)) =
            select(&votes).filter(|(agreed, _)| 2 * agreed.len() > voters.len())
        else {
            // They differ by more than they allow for. That is no reason to
            // stay further off than any of them says: the middle, in the
            // interval their filters agree on.
            let (low, high) = u.interval_s;
            let mut said: Vec<f64> = votes.iter().map(|c| c.offset_s.clamp(low, high)).collect();
            said.sort_by(f64::total_cmp);
            let n = said.len();
            let middle = (n > 0).then(|| (said[(n - 1) / 2] + said[n / 2]) / 2.0);
            return Steer::Middle(middle.filter(|_| !new.is_empty()));
        };
        new.retain(|(c, _)| agreed.iter().any(|a| a.id == c.id));
        // The offsets of the survivors, if any of them has a new one.
        let survivor = |c: &Candidate| u.survivors.contains(&c.id);
        if new.iter().any(|(c, _)| survivor(c)) {
            new.retain(|(c, _)| survivor(c));
        }
        if new.is_empty() {
            return Steer::Nothing;
        }
        let weights: f64 = new.iter().map(|(_, w)| w).sum();
        let sum: f64 = new.iter().map(|(c, w)| c.offset_s * w).sum();
        Steer::By(sum / weights)
    }

    /// Whether at least `least` servers, and most of all that were heard in
    /// their last eight polls, passed the selection and are within [`STEPT`]
    /// of one another: for a step so large that it is the date they have to
    /// agree on, not the millisecond. The middle of two dates is nobody's.
    /// (Most of those that passed is not enough: some may pass, far off, by
    /// stating a lot of themselves. Nor most of those fit to use: right ones
    /// that lose answers often are not, for a while.) Until they are most of
    /// the `configured` too, the others have [`DATE_WAIT_S`] to be heard.
    fn agree_on_date(&mut self, u: &Update, least: usize, configured: usize, now_s: f64) -> bool {
        if u.offset_s.abs().max(u.steer_offset_s.map_or(0.0, f64::abs)) <= PANICT {
            self.date_since_s = None;
            return true;
        }
        let of = |id: &usize| match &self.entries.get(*id)?.as_ref()?.kind {
            Kind::Net(s) => s.said(now_s).map(|(o, _)| o),
            Kind::Ref(_) => None,
        };
        let said: Vec<f64> = u.truechimers.iter().filter_map(of).collect();
        let near = |a: &f64| {
            said.iter()
                .filter(|b| (0.0..STEPT).contains(&(**b - a)))
                .count()
        };
        let most = said.iter().map(near).max().unwrap_or(0);
        if most < least || 2 * most <= self.servers_heard() {
            return false;
        }
        let since_s = *self.date_since_s.get_or_insert(now_s);
        2 * most > configured || now_s - since_s >= DATE_WAIT_S
    }

    /// The most that any that passed the selection allows the clock to be off, by its best
    /// answer kept, s.
    fn widest_s(&self, u: &Update, now_s: f64) -> f64 {
        let of = |id: &usize| match &self.entries.get(*id)?.as_ref()?.kind {
            Kind::Net(s) => s.said(now_s).map(|(o, d)| o.abs() + d),
            Kind::Ref(_) => None,
        };
        self.voters(u, now_s)
            .iter()
            .filter_map(of)
            .fold(0.0, f64::max)
    }

    fn each_net(&mut self, f: impl Fn(&mut Source)) {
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

    /// The clock was moved ahead by `by_s` by steering it, beyond what its
    /// crystal does. The samples kept say how far off it was when they came
    /// in: at 500 ppm that is wrong by 32 ms a minute later, which section
    /// 10's PHI (15 ppm) does not allow for, and a new sample that is right
    /// would be held to the interval of old ones that no longer are.
    /// How far the crystal may have taken it beyond PHI, while its frequency
    /// is not known to that, is `within_s`.
    pub fn slewed(&mut self, moved: Moved) {
        let Moved {
            by_s,
            within_s,
            adjusted_s,
            for_s,
            needed,
            give,
        } = moved;
        self.adjusted_s += adjusted_s;
        self.needed = (needed, give);
        for id in 0..self.entries.len() {
            // What they say of it now; when they fall silent, what they last
            // could.
            if self.spoken_of(id) {
                let drift = self.drift(id);
                let since_s = match self.entries.get(id) {
                    Some(Some(Entry { check: Some(c), .. })) => (self.now_s - c.as_of_s).max(0.0),
                    _ => 0.0,
                };
                if let Some(Some(e)) = self.entries.get_mut(id) {
                    e.drift = drift;
                    // Seen only now, it may have been there since they last
                    // checked.
                    e.drifted_s = e.drifted_s.max(drift.0 * since_s);
                }
            }
            if let Some(Some(e)) = self.entries.get_mut(id) {
                e.drifted_s += e.drift.0 * for_s;
            }
        }
        if let Some(o) = &mut self.servers_said_s {
            *o -= by_s;
        }
        for e in self.entries.iter_mut().flatten() {
            match &mut e.kind {
                Kind::Net(s) => s.slewed(by_s, within_s),
                Kind::Ref(r) => r.slewed(by_s, within_s),
            }
        }
    }

    /// The clock was stepped: every source and the system start afresh
    /// (RFC 5905 section 11.2.3).
    pub fn after_step(&mut self, now_s: f64) {
        let pulses: Vec<usize> = (0..self.entries.len())
            .filter(|id| {
                self.refclock_config(*id)
                    .is_some_and(|c| c.kind == RefclockKind::Pps)
            })
            .collect();
        for e in self.entries.iter_mut().flatten() {
            e.against.retain(|a| !pulses.contains(&a.id));
        }
        self.rates = (Vec::new(), Vec::new());
        for e in self.entries.iter_mut().flatten() {
            e.watch.clear();
            match &mut e.kind {
                Kind::Net(s) => s.reset(now_s),
                Kind::Ref(r) => r.reset(),
            }
        }
        self.system.reset();
        self.steady = 0;
        self.last = None;
        self.last_peer_sample = None;
        self.date_since_s = None;
        self.last_update_s = None;
        self.second_known_s = None;
        self.servers_said_s = None;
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
