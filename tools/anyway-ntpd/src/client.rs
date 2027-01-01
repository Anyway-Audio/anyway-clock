// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The client thread: polls the servers and pools of `[client]`, each
//! request from a fresh socket and port (RFC 9109 section 4) with the
//! answer stamped by the kernel, runs `anyway-ntp`'s [`Peers`] over them
//! and the reference clocks, and steers a clock through the shared
//! discipline ([`crate::discipline`]).
//!
//! When the clock it steers is the system clock, each update becomes the
//! server's offer: the system variables of RFC 5905 Figure 25, the leap
//! indicator only on the last day of the month (RFC 8633 section 3.7),
//! the root dispersion growing at PHI from the update. The offer is made
//! again every [`RENEW_S`] for up to three polls, so a client that stops
//! getting answers stops serving (LI 3, stratum 0, INIT) rather than
//! serve a guess, and one that crashed is found out within a lease.
//!
//! Times are `CLOCK_BOOTTIME`, which runs on in suspend. When the system
//! clock was stepped by someone else, or the machine slept, everything
//! measured is void: the state served is withdrawn, every source starts
//! again, grants end, and the discipline may step again.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use anyway_clock_discipline::utc_offset::{self, LeapTable};
use anyway_ntp::leap::{civil_date, effective_leap, near_month_end};
use anyway_ntp::packet::{Leap, Packet, ReferenceId};
use anyway_ntp::peers::{LargeStep, Origin, Peers, PeersConfig, REFCLOCK_CHECKERS};
use anyway_ntp::server::ServerState;
use anyway_ntp::service::{ClockReading, MAX_OFFER_S, Offer};
use anyway_ntp::source::{MAXDIST, Received};
use anyway_ntp::system::{NoUpdate, PANICT, SystemConfig, Update, reference_id_of};
use anyway_ntp::time::{Timestamp, log2_seconds};
use anyway_ntp::{PHI, PORT};

use crate::config::{ClientConfig, Steer};
use crate::devices::{Device, Taken};
use crate::discipline::{Applied, ClockErrors, Discipline, SteeredClock};
use crate::socket::StampedSocket;

/// How long an answer is waited for, s.
pub const ANSWER_TIMEOUT_S: f64 = anyway_ntp::source::ANSWER_WAIT_S;
/// How often a name that did not resolve is tried again, s.
pub const RETRY_RESOLVE_S: f64 = 60.0;
/// When this program was built, Unix seconds (`build.rs`). A reference
/// that says it is earlier than that is wrong, whoever it is.
pub const BUILT_UNIX_S: i64 = built_unix_s(env!("ANYWAY_NTPD_BUILT_UNIX_S"));
/// Allowed for a build machine whose clock was a little ahead, s.
const BUILT_SLACK_S: i64 = 86_400;

const fn built_unix_s(digits: &str) -> i64 {
    let (b, mut i, mut n) = (digits.as_bytes(), 0, 0i64);
    while i < b.len() {
        assert!(b[i].is_ascii_digit());
        n = n * 10 + (b[i] - b'0') as i64;
        i += 1;
    }
    n
}

/// A Unix time as a date and time of day, UTC.
fn date(unix_s: i64) -> String {
    let (y, m, d) = civil_date(unix_s.div_euclid(86_400));
    let t = unix_s.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        t / 3600,
        t / 60 % 60,
        t % 60
    )
}

/// What the log says of a step of `by_ns` that left the clock at
/// `after_unix_s`, by `who`. One past PANICT cannot be overlooked.
fn step_line(by_ns: i64, after_unix_s: i64, who: &str) -> String {
    let by_s = by_ns as f64 * 1e-9;
    if by_s.abs() > PANICT {
        format!(
            "*** THE CLOCK WAS SET, NOT ADJUSTED: {by_s:+.3} s ({:.1} days), from {} to {}, by {who} ***",
            by_s / 86_400.0,
            date(after_unix_s - by_s.round() as i64),
            date(after_unix_s),
        )
    } else {
        format!(
            "the clock was stepped by {by_s:+.6} s, to {}, by {who}",
            date(after_unix_s)
        )
    }
}

/// Servers that must agree on a first step past PANICT (1000 s).
pub const LARGE_STEP_SERVERS: usize = 3;
/// How long a reference clock's step past PANICT waits for the servers
/// configured to answer, s, from the start. Their first burst takes 14 s; a
/// network that comes up after this program, and a name looked up again
/// after [`RETRY_RESOLVE_S`], fit in the rest.
pub const SERVERS_FIRST_S: f64 = 120.0;
/// Servers that must agree on a leap second when there is no table.
pub const LEAP_SERVERS: usize = 3;
/// How often this machine's addresses and the leap table are read again, s.
const REFRESH_S: f64 = 300.0;
/// Datagrams read from one request's socket in one pass, and in all: past
/// that somebody is flooding it, and the request is given up.
const MAX_READ_A_PASS: u32 = 16;
const MAX_READ: u32 = 64;

/// How often the state served is offered again, s: well inside its lease.
pub const RENEW_S: f64 = 30.0;
/// No reading is used this close to the end of a month, s: the clocks may
/// straddle a leap second.
const LEAP_MARGIN_S: i64 = 4;

/// What to do with the state served.
#[derive(Debug)]
pub enum Serve {
    /// Offer this.
    Offer(Offer),
    /// Not synchronised from now.
    Withdraw,
    /// The clock could not be steered: not synchronised.
    SteerFailed(io::Error),
}

/// The state being served: as of `made`, for as long as the updates
/// behind it are fresh.
struct Serving {
    state: ServerState,
    made: ClockReading,
    until_s: f64,
    offered_s: f64,
    /// How fast its dispersion grows, s/s.
    rate: f64,
    /// The reference clock it rests on, if on one: it ends with its grant.
    reference: Option<usize>,
}

/// Names being looked up: each on a thread of its own, since a lookup may
/// block for many seconds.
struct Lookups {
    tx: mpsc::Sender<(Lookup, Vec<SocketAddr>)>,
    rx: mpsc::Receiver<(Lookup, Vec<SocketAddr>)>,
    /// Pools being looked up.
    pools: Vec<usize>,
    /// How many servers are.
    servers: usize,
}

enum Lookup {
    Server(String),
    Pool(usize),
}

impl Lookups {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Lookups {
            tx,
            rx,
            pools: Vec::new(),
            servers: 0,
        }
    }

    fn start(&self, what: Lookup, host: String, port: u16) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let addrs = (host.as_str(), port)
                .to_socket_addrs()
                .map(Iterator::collect)
                .unwrap_or_default();
            let _ = tx.send((what, addrs));
        });
    }
}

struct Outstanding {
    id: usize,
    socket: StampedSocket,
    to: SocketAddr,
    deadline_s: f64,
    read: u32,
}

/// Counters.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClientStats {
    /// Requests sent.
    pub sent: u64,
    /// Requests that could not be sent.
    pub send_errors: u64,
    /// Answers that timed out.
    pub timeouts: u64,
    /// Updates of the system variables.
    pub updates: u64,
    /// Steps of the clock.
    pub steps: u64,
    /// Steps of the system clock by someone else, and suspends, noticed.
    pub breaks: u64,
    /// Steps refused (past the panic threshold, or to before the build).
    pub refused_steps: u64,
}

/// The client's state, shared with the control socket.
pub struct ClientCore {
    cfg: ClientConfig,
    /// The sources.
    pub peers: Peers,
    discipline: Discipline,
    clock: Box<dyn SteeredClock>,
    pending_names: Vec<(String, f64)>,
    outstanding: Vec<Outstanding>,
    nonce_errors: u64,
    /// The last update, its time, and what it did.
    pub last: Option<(Update, f64, Applied)>,
    /// How fast the error stated grows since the last update, s/s.
    rate: f64,
    /// When the servo last took a reading.
    last_reading_s: Option<f64>,
    /// The last reason there was no update.
    pub last_miss: Option<NoUpdate>,
    /// Counters.
    pub stats: ClientStats,
    lookups: Lookups,
    /// The clocks at the last pass, less this client's own steps.
    seen: ClockReading,
    /// When the next poll with no reading for the discipline is counted.
    next_miss_s: Option<f64>,
    poll_s: f64,
    serving: Option<Serving>,
    /// When this client started.
    started_s: f64,
    /// Whether the clock has been set, or found right, since the start (or
    /// since someone else set it).
    set_once: bool,
    /// Whether the servers have had their say ([`ClientCore::servers_heard`]).
    heard: bool,
    /// Up to when the samples kept follow the steering.
    accounted_s: f64,
    /// The reference clock it is led by.
    led_by: Option<usize>,
    /// The reference clock that stepped the clock, and by how much, s.
    set_by: Option<(usize, f64)>,
    /// That step is being undone: how many servers must agree on it.
    undo: Option<usize>,
    /// When this client last stepped its clock.
    stepped_s: f64,
    /// When each reference clock's last sample was read, by its id.
    last_sample_s: HashMap<usize, f64>,
    /// When the last grant taken was made, by the reference clock's id.
    last_grant_s: HashMap<usize, f64>,
    /// The addresses served on, as configured.
    listen: Vec<IpAddr>,
    leaps: Option<LeapTable>,
    /// What was last said of it in the log.
    leap_said: Option<String>,
    /// The leap second announced and not acted on, as last logged.
    unheeded_said: Option<String>,
    refresh_s: f64,
    /// The clock's frequency before this client steered it, ppb.
    freq_before: f64,
}

/// The reference IDs a server synchronised to this machine would show: of
/// its addresses, all of them where it listens on a wildcard.
fn own_reference_ids(listen: &[IpAddr]) -> Vec<ReferenceId> {
    let mut own: Vec<IpAddr> = listen
        .iter()
        .copied()
        .filter(|a| !a.is_unspecified())
        .collect();
    let wild = |v4: bool| {
        listen
            .iter()
            .any(|a| a.is_unspecified() && a.is_ipv4() == v4)
    };
    // (Not the loopback addresses, below: every machine has those, so a
    // server that shows one follows a daemon of its own.)
    if (wild(true) || wild(false))
        && let Ok(all) = nix::ifaddrs::getifaddrs()
    {
        for a in all.filter_map(|i| i.address) {
            if let Some(a) = a.as_sockaddr_in().filter(|_| wild(true)) {
                own.push(IpAddr::V4(a.ip()));
            }
            if let Some(a) = a.as_sockaddr_in6().filter(|_| wild(false)) {
                own.push(IpAddr::V6(a.ip()));
            }
        }
    }
    let mut ids: Vec<ReferenceId> = own
        .into_iter()
        .filter(|a| !a.to_canonical().is_loopback())
        .map(reference_id_of)
        .collect();
    ids.dedup();
    ids
}

/// How long before the leap-second table expires it is said, days.
pub const LEAP_WARN_DAYS: i64 = 60;

/// What is to be said of the leap-second table at `unix_s`, if anything:
/// it is missing, has expired, or will within [`LEAP_WARN_DAYS`]. `on_tai`:
/// a card's clock on TAI is read here, which gives no time without it.
fn leap_note(table: Option<&LeapTable>, path: &Path, on_tai: bool, unix_s: i64) -> Option<String> {
    let path = path.display();
    let cost = if on_tai {
        "a card's clock on TAI gives no time without it"
    } else {
        "a leap second is then known only from the sources"
    };
    let Some(expires) = table.map(|t| t.expires_unix) else {
        return Some(format!("no leap-second table at {path}: {cost}"));
    };
    let left = expires - unix_s;
    if left <= 0 {
        return Some(format!(
            "the leap-second table {path} expired on {}: {cost}. Update it (package tzdata)",
            date(expires)
        ));
    }
    (left <= LEAP_WARN_DAYS * 86_400).then(|| {
        format!(
            "the leap-second table {path} expires on {}, in {} days: {cost}. Update it (package tzdata)",
            date(expires),
            left / 86_400
        )
    })
}

fn read_leaps(path: &Path) -> Option<LeapTable> {
    LeapTable::parse(&std::fs::read_to_string(path).ok()?)
}

/// The leap second to act on and to serve: the table's while it has not
/// expired, whatever the sources say; without one, what a reference clock
/// or [`LEAP_SERVERS`] servers announce (`by_servers`, also while a reference
/// clock leads: a card's clock or a pulse knows of none, which is not the
/// same as saying there is none). On the last day of a month only.
fn leap_of(
    table: Option<&LeapTable>,
    u: &Update,
    reference: bool,
    by_servers: Option<Leap>,
    unix_s: i64,
) -> Leap {
    let said = match table.filter(|t| unix_s < t.expires_unix) {
        Some(t) => match t.due(unix_s) {
            utc_offset::Leap::Insert => Leap::Insert,
            utc_offset::Leap::Delete => Leap::Delete,
            utc_offset::Leap::None => Leap::None,
        },
        None if reference && u.leap == Leap::None => by_servers.unwrap_or(Leap::None),
        None if reference || u.survivors.len() >= LEAP_SERVERS => u.leap,
        None => Leap::None,
    };
    effective_leap(said, unix_s)
}

/// What to log when servers announce a leap second that is not acted on:
/// with no leap-second table in force, and fewer than [`LEAP_SERVERS`] of
/// them or no majority. `announced` is [`Peers::leaps_announced`], `leap` what
/// is done.
fn unheeded_leap(announced: (usize, usize, usize), leap: Leap, unix_s: i64) -> Option<String> {
    let (insert, delete, all) = announced;
    let (n, what) = if insert >= delete {
        (insert, Leap::Insert)
    } else {
        (delete, Leap::Delete)
    };
    if n == 0 || leap != Leap::None || effective_leap(what, unix_s) != what {
        return None;
    }
    Some(format!(
        "WARNING: {n} of {all} servers announce a leap second at the end of this day (UTC). That \
         is not enough to act on without a leap-second table in force: if there is one, the clock \
         is a second wrong after it, until the servers show that"
    ))
}

impl Serving {
    fn offer(&self, now: &ClockReading) -> Offer {
        let mut state = self.state;
        state.root_dispersion_s += self.rate * (now.boot_s - self.made.boot_s).max(0.0);
        Offer {
            state,
            made: *now,
            dispersion_rate: self.rate,
            valid_for_s: (self.until_s - now.boot_s).clamp(1.0, MAX_OFFER_S),
        }
    }
}

fn split_host_port(s: &str) -> (String, u16) {
    if let Ok(a) = s.parse::<SocketAddr>() {
        return (a.ip().to_string(), a.port());
    }
    if let Ok(ip) = s.parse::<IpAddr>() {
        return (ip.to_string(), PORT);
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => match p.parse() {
            Ok(port) => (h.to_owned(), port),
            Err(_) => (s.to_owned(), PORT),
        },
        _ => (s.to_owned(), PORT),
    }
}

impl ClientCore {
    /// The client for `cfg`, steering `clock`, at `now`; `own` are the
    /// addresses this machine serves on.
    pub fn new(
        cfg: ClientConfig,
        clock: Box<dyn SteeredClock>,
        own: &[IpAddr],
        precision: i8,
        now: ClockReading,
    ) -> Result<Self, String> {
        let now_s = now.boot_s;
        let mut peers = Peers::new(
            PeersConfig {
                source: cfg.source,
                system: SystemConfig {
                    min_candidates: cfg.min_sources,
                    ..SystemConfig::default()
                },
                pool_port: PORT,
                steer_on: cfg.steer_on,
            },
            precision,
        )?;
        peers.set_own_reference_ids(own_reference_ids(own));
        // Anywhere in the longest poll.
        let part = getrandom::u32().unwrap_or(0) as f64 / (1u64 << 32) as f64;
        peers.shift_grid(part * log2_seconds(cfg.source.maxpoll));
        for p in &cfg.pools {
            peers.add_pool(p, cfg.pool_sources);
        }
        for r in &cfg.refclocks {
            peers.add_refclock(*r);
        }
        let freq = clock.frequency_ppb().unwrap_or(0.0);
        let mut discipline = Discipline::new(cfg.servo, log2_seconds(cfg.source.minpoll), freq);
        if cfg.servers.is_empty() && cfg.pools.is_empty() {
            discipline.no_servers();
        }
        let poll_s = log2_seconds(cfg.source.minpoll);
        Ok(ClientCore {
            listen: own.to_vec(),
            leaps: read_leaps(&cfg.leap_file),
            leap_said: None,
            unheeded_said: None,
            // At the first pass, for what there is to say of the table.
            refresh_s: now_s,
            freq_before: freq,
            lookups: Lookups::new(),
            seen: now,
            next_miss_s: None,
            poll_s,
            serving: None,
            started_s: now_s,
            set_once: false,
            heard: false,
            accounted_s: now_s,
            led_by: None,
            set_by: None,
            undo: None,
            stepped_s: f64::NEG_INFINITY,
            last_sample_s: HashMap::new(),
            last_grant_s: HashMap::new(),
            pending_names: cfg.servers.iter().map(|s| (s.clone(), now_s)).collect(),
            cfg,
            peers,
            discipline,
            clock,
            outstanding: Vec::new(),
            nonce_errors: 0,
            last: None,
            last_reading_s: None,
            rate: PHI,
            last_miss: None,
            stats: ClientStats::default(),
        })
    }

    /// Which clock it steers.
    pub fn steer(&self) -> Steer {
        self.cfg.steer
    }

    /// How far the reference clock it is led by is from what the servers, or
    /// another reference clock, say, s, if by more than they may be off.
    pub fn contradiction_s(&self) -> Option<f64> {
        self.peers.contradiction_s(self.led_by?)
    }

    /// The discipline's status at `now_s`. What the servo makes of its
    /// readings cannot show that they are all wrong: what contradicts them
    /// is in the estimated error, and may end "locked".
    pub fn discipline(&self, now_s: f64) -> anyway_clock_discipline::sys::SysStatus {
        let since = self.last_reading_s.map_or(0.0, |at| now_s - at);
        let mut status = self.discipline.status(since.max(0.0));
        if let Some(off_s) = self.contradiction_s() {
            let most_ns = anyway_clock_discipline::sys::SysConfig::ntp(64.0).locked_within_max_ns;
            let e = status.estimated_error_ns.unwrap_or(0.0) + off_s * 1e9;
            status.estimated_error_ns = Some(e);
            use anyway_clock_discipline::sys::SysState;
            if status.state == SysState::Locked && e > most_ns {
                status.state = SysState::Locking;
            }
        }
        status
    }

    /// The window the last readings have to be within for "locked", s.
    pub fn lock_window_s(&self) -> f64 {
        self.discipline.lock_window_s()
    }

    /// What is to be said of the leap-second table now, if anything.
    pub fn leap_note(&self) -> Option<String> {
        let on_tai = self
            .cfg
            .devices
            .iter()
            .any(|d| matches!(d.device, Device::Phc { tai: true, .. }));
        let unix_s = (self.clock.unix_ns() / 1_000_000_000) as i64;
        leap_note(self.leaps.as_ref(), &self.cfg.leap_file, on_tai, unix_s)
    }

    /// Says it in the log when it is new: once a day while the days run
    /// down, and once when the table is good again.
    fn log_leap_note(&mut self) {
        let note = self.leap_note();
        if note != self.leap_said {
            match &note {
                Some(n) => eprintln!("anyway-ntpd: {n}"),
                None => eprintln!("anyway-ntpd: the leap-second table is up to date"),
            }
            self.leap_said = note;
        }
    }

    /// The root distance now, s: what the steered clock is off by at most.
    pub fn root_distance_s(&self, now_s: f64) -> Option<f64> {
        let (u, at, _) = self.last.as_ref()?;
        Some(u.root_distance_s() + self.rate * (now_s - at).max(0.0))
    }

    /// Tells the kernel, if it is the system clock that is steered, how
    /// good it is, or that it has no time (not `synchronised`).
    pub fn state_errors(&mut self, synchronised: bool, now_s: f64) -> io::Result<()> {
        let ns = |s: f64| s * 1e9;
        let errors = self
            .root_distance_s(now_s)
            .filter(|_| synchronised)
            .map(|max_s| ClockErrors {
                estimated_ns: self
                    .discipline(now_s)
                    .estimated_error_ns
                    .unwrap_or(ns(max_s)),
                max_ns: ns(max_s),
            });
        self.clock.set_errors(errors)
    }

    /// The steered clock's time now.
    pub fn clock_now(&self) -> Timestamp {
        self.clock.now()
    }

    fn resolve_names(&mut self, now_s: f64) {
        let mut still = Vec::new();
        for (name, at) in std::mem::take(&mut self.pending_names) {
            if at > now_s {
                still.push((name, at));
                continue;
            }
            let (host, port) = split_host_port(&name);
            self.lookups.servers += 1;
            self.lookups.start(Lookup::Server(name), host, port);
        }
        self.pending_names = still;
        for (pool, name) in self.peers.pools_to_resolve(now_s) {
            if !self.lookups.pools.contains(&pool) {
                self.lookups.pools.push(pool);
                self.lookups.start(Lookup::Pool(pool), name, PORT);
            }
        }
        while let Ok((what, addrs)) = self.lookups.rx.try_recv() {
            match what {
                // One source per configured server: its first address.
                Lookup::Server(name) => {
                    self.lookups.servers -= 1;
                    match addrs.first() {
                        Some(a) => {
                            self.peers.add_server(*a, now_s);
                        }
                        None => self.pending_names.push((name, now_s + RETRY_RESOLVE_S)),
                    }
                }
                Lookup::Pool(pool) => {
                    self.lookups.pools.retain(|p| *p != pool);
                    let ips: Vec<IpAddr> = addrs.iter().map(SocketAddr::ip).collect();
                    self.peers.resolved(pool, &ips, now_s);
                }
            }
        }
    }

    fn send_due(&mut self, now_s: f64) {
        for (id, to) in self.peers.due(now_s) {
            let any = match to {
                SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
            };
            // Whatever goes wrong with a request, the next is a poll away.
            let Ok(nonce) = getrandom::u64() else {
                self.nonce_errors += 1;
                self.peers.postpone(id, now_s);
                continue;
            };
            let nonce = Timestamp::from_bits(nonce.max(1));
            let socket = match StampedSocket::bind(any, Duration::from_millis(1)) {
                Ok(s) => s,
                Err(_) => {
                    self.stats.send_errors += 1;
                    self.peers.postpone(id, now_s);
                    continue;
                }
            };
            let t1 = self.clock.now();
            let Some(packet) = self.peers.poll(id, now_s, nonce, t1) else {
                continue;
            };
            let Ok(bytes) = packet.encode() else { continue };
            // T1 as late as it can be read.
            self.peers.set_sent(id, self.clock.now());
            match socket.send_to(&bytes, to) {
                Ok(_) => {
                    self.stats.sent += 1;
                    self.outstanding.push(Outstanding {
                        id,
                        socket,
                        to,
                        deadline_s: now_s + ANSWER_TIMEOUT_S,
                        read: 0,
                    });
                }
                Err(_) => self.stats.send_errors += 1,
            }
        }
    }

    fn receive(&mut self, now_s: f64) {
        let mut buf = [0u8; 1024];
        let mut keep = Vec::new();
        for mut o in std::mem::take(&mut self.outstanding) {
            let mut done = false;
            let until = o.read + MAX_READ_A_PASS;
            while o.read < until
                && let Ok(Some(r)) = o.socket.recv(&mut buf)
            {
                o.read += 1;
                if r.from != o.to {
                    continue;
                }
                let Ok(packet) = Packet::decode(&buf[..r.len]) else {
                    continue;
                };
                let pivot = self.clock.unix_ns();
                let t4 = Timestamp::from_unix_ns(self.clock.at_system(r.at.to_unix_ns_near(pivot)));
                match self.peers.receive(o.id, &packet, t4, now_s) {
                    Received::Ignored(_) => {}
                    _ => {
                        done = true;
                        break;
                    }
                }
            }
            if done {
                continue;
            }
            if now_s > o.deadline_s || o.read >= MAX_READ {
                self.stats.timeouts += 1;
                continue;
            }
            keep.push(o);
        }
        self.outstanding = keep;
    }

    /// One pass at `now`: names, requests, answers, an update. Returns
    /// what to do with the state served, when the system clock is steered.
    pub fn pass(&mut self, now: ClockReading) -> Option<Serve> {
        let now_s = now.boot_s;
        if self.seen.broken_by(&now).is_some() {
            let set = self.clock_broke(now_s);
            self.seen = now;
            if let Err(e) = set {
                return Some(Serve::SteerFailed(e));
            }
            return (self.cfg.steer == Steer::System).then_some(Serve::Withdraw);
        }
        self.seen = now;
        if now_s >= self.refresh_s {
            self.refresh_s = now_s + REFRESH_S;
            self.peers
                .set_own_reference_ids(own_reference_ids(&self.listen));
            self.leaps = read_leaps(&self.cfg.leap_file);
            self.log_leap_note();
        }
        if self.unfounded(now_s) {
            self.serving = None;
            return Some(Serve::Withdraw);
        }
        self.account_for_steering(now_s);
        self.resolve_names(now_s);
        self.send_due(now_s);
        self.receive(now_s);
        // What led the clock has ended: the servers are asked at the next
        // pass, not at a poll that may be a quarter of an hour away.
        if self
            .led_by
            .is_some_and(|id| !self.peers.refclock_usable(id, now_s))
        {
            let misled = self.led_by.take().is_some_and(|id| self.peers.doubted(id));
            self.peers.ask_now(now_s);
            if let Err(e) = self.led_ended(misled) {
                return Some(Serve::SteerFailed(e));
            }
        }
        if self.peers.ready(now_s)
            && let Some(said) = self.update(now)
        {
            return Some(said);
        }
        // A poll went by with nothing to steer by.
        while let Some(at) = self.next_miss_s.filter(|t| *t <= now_s) {
            if let Err(e) = self.discipline.failed(at, self.clock.as_mut()) {
                return Some(Serve::SteerFailed(e));
            }
            self.next_miss_s = Some(at + self.poll_s);
        }
        self.renew(&now)
    }

    /// The reference clock that led does so no more, or one does now. If it `misled`, the
    /// servo has learnt from a clock that was wrong and would hold the
    /// servers' word for outliers: it starts again, and may step the clock
    /// back.
    fn led_ended(&mut self, misled: bool) -> io::Result<()> {
        if misled {
            self.discipline.begin_again(self.clock.as_mut())
        } else {
            self.discipline.hand_over(self.clock.as_mut())
        }
    }

    /// Whether the state served rests on a reference clock that may no
    /// longer be used: its grant ended, the servers contradict it, or it
    /// went silent.
    fn unfounded(&self, now_s: f64) -> bool {
        self.serving
            .as_ref()
            .and_then(|s| s.reference)
            .is_some_and(|id| !self.peers.refclock_usable(id, now_s))
    }

    /// The client stops: the clock is left on a frequency it can run on.
    pub fn leave(&mut self) -> io::Result<f64> {
        // Nobody keeps it from now on.
        let _ = self.clock.set_errors(None);
        self.discipline.leave(self.freq_before, self.clock.as_mut())
    }

    /// Someone else stepped the system clock, or the machine slept.
    fn clock_broke(&mut self, now_s: f64) -> io::Result<()> {
        self.stats.breaks += 1;
        self.outstanding.clear();
        self.peers.after_step(now_s);
        self.accounted_s = now_s;
        self.peers.revoke_all();
        self.next_miss_s = None;
        self.serving = None;
        self.last = None;
        self.last_reading_s = None;
        (self.led_by, self.set_by, self.undo) = (None, None, None);
        self.set_once = false;
        self.heard = false;
        self.discipline.restart(self.clock.as_mut())
    }

    /// The state served, offered again while the updates behind it are
    /// fresh.
    fn renew(&mut self, now: &ClockReading) -> Option<Serve> {
        let s = self.serving.as_mut()?;
        if s.made.broken_by(now).is_some() || now.boot_s >= s.until_s {
            self.serving = None;
            return Some(Serve::Withdraw);
        }
        if now.boot_s - s.offered_s < RENEW_S {
            return None;
        }
        s.offered_s = now.boot_s;
        Some(Serve::Offer(s.offer(now)))
    }

    /// Whether what was made at `made` can still be used at `now`.
    fn fresh(made: &ClockReading, now: &ClockReading, max_age_s: f64) -> Result<(), String> {
        if let Some(why) = made.broken_by(now) {
            return Err(format!("old: {why}"));
        }
        if now.boot_s - made.boot_s > max_age_s {
            return Err(format!("old: more than {max_age_s} s"));
        }
        Ok(())
    }

    /// A reference clock sample read at `made` came in (control socket):
    /// update now.
    pub fn refclock_sample(
        &mut self,
        reference_id: ReferenceId,
        offset_s: f64,
        error_s: f64,
        leap: Leap,
        made: ClockReading,
        now: ClockReading,
    ) -> Result<Option<Serve>, String> {
        let id = self
            .peers
            .refclock_id(reference_id)
            .ok_or_else(|| format!("no refclock {reference_id}"))?;
        if !(offset_s.is_finite() && error_s.is_finite() && error_s >= 0.0) {
            return Err("offset_s and error_s: finite, error_s not negative".into());
        }
        let interval_s = self.peers.refclock_config(id).map_or(1.0, |c| c.interval_s);
        Self::fresh(&made, &now, interval_s.max(1.0))?;
        // A virtual clock's step does not show in the machine's clocks.
        if made.boot_s < self.stepped_s {
            return Err("old: from before a step".into());
        }
        if self
            .last_sample_s
            .get(&id)
            .is_some_and(|t| made.boot_s <= *t)
        {
            return Err("old: not after the last sample".into());
        }
        self.last_sample_s.insert(id, made.boot_s);
        self.account_for_steering(now.boot_s);
        self.peers
            .refclock_sample(id, offset_s, error_s, leap, made.boot_s);
        Ok(self.update(now))
    }

    /// What was read from reference clock `reference_id`'s own device, with
    /// the reference's stated error: a sample against the clock steered,
    /// whichever that is. See [`ClientCore::refclock_sample`] for the rest.
    pub fn device_sample(
        &mut self,
        reference_id: ReferenceId,
        taken: Taken,
        error_s: f64,
        made: ClockReading,
        now: ClockReading,
    ) -> Result<Option<Serve>, String> {
        const SECOND: i128 = 1_000_000_000;
        let (offset_ns, window_ns) = match taken {
            Taken::Time {
                sys_ns,
                ref_ns,
                tai,
                window_ns,
            } => {
                let utc_ns = i128::from(ref_ns)
                    - if tai {
                        self.tai_minus_utc_ns(ref_ns)?
                    } else {
                        0
                    };
                (utc_ns - self.clock.at_system(sys_ns.into()), window_ns)
            }
            Taken::Pulse { sys_ns } => {
                let at = self.clock.at_system(sys_ns.into());
                (SECOND / 2 - (at + SECOND / 2).rem_euclid(SECOND), 0)
            }
        };
        let error_s = error_s + window_ns.max(0) as f64 * 0.5e-9;
        let offset_s = offset_ns as f64 * 1e-9;
        self.refclock_sample(reference_id, offset_s, error_s, Leap::None, made, now)
    }

    /// TAI - UTC at `tai_ns`, from the leap-second table alone. An expired
    /// one does not know of a leap second announced since, and a whole
    /// second is too much to be wrong by.
    fn tai_minus_utc_ns(&self, tai_ns: i64) -> Result<i128, String> {
        let file = self.cfg.leap_file.display();
        let tai = tai_ns.div_euclid(1_000_000_000);
        let table = self
            .leaps
            .as_ref()
            .ok_or_else(|| format!("on TAI, and there is no leap-second table at {file}"))?;
        if table.near_leap(tai, LEAP_MARGIN_S) {
            return Err("at a leap second".into());
        }
        let offset = table
            .at_tai(tai)
            .filter(|o| tai - i64::from(*o) < table.expires_unix)
            .ok_or_else(|| {
                format!("on TAI, and the leap-second table at {file} is not for the time it gives")
            })?;
        Ok(i128::from(offset) * 1_000_000_000)
    }

    /// Grants a gated reference clock for `for_s` from `made` (0 revokes).
    pub fn grant(
        &mut self,
        reference_id: ReferenceId,
        for_s: f64,
        made: ClockReading,
        now: ClockReading,
    ) -> Result<Option<Serve>, String> {
        let id = self
            .peers
            .refclock_id(reference_id)
            .ok_or_else(|| format!("no refclock {reference_id}"))?;
        if !(0.0..=MAX_OFFER_S).contains(&for_s) {
            return Err(format!("for_s {for_s}: 0 to {MAX_OFFER_S}"));
        }
        // A revocation counts however late; a grant only while it is good,
        // and not when a later word on this clock is already in.
        if for_s > 0.0 {
            Self::fresh(&made, &now, for_s)?;
            if self.last_grant_s.get(&id).is_some_and(|t| made.boot_s < *t) {
                return Err("old: made before the last grant or revocation".into());
            }
        }
        let latest = if for_s > 0.0 { made.boot_s } else { now.boot_s };
        self.last_grant_s.insert(id, latest);
        self.peers
            .grant(id, (for_s > 0.0).then_some(made.boot_s + for_s));
        // A state that rested on it goes with it, not at the next pass.
        if self.unfounded(now.boot_s) {
            self.serving = None;
            return Ok(Some(Serve::Withdraw));
        }
        Ok(None)
    }

    /// Source `id`, for the log.
    fn name_of(&self, id: usize) -> String {
        self.peers
            .report(self.seen.boot_s)
            .iter()
            .find(|r| r.id == id)
            .map_or_else(
                || "an unknown source".into(),
                |r| match &r.origin {
                    Origin::Server(a) | Origin::Pool(_, a) => a.to_string(),
                    Origin::Refclock(id) => format!("reference clock {id}"),
                },
            )
    }

    /// No update could be made, but servers that agreed on the last one say
    /// since that the clock is further off than is stated: that is stated
    /// from now on, or, past [`MAXDIST`], nothing is served.
    /// (`in_round`: other answers are still to come.)
    fn state_what_is_said(&mut self, now: &ClockReading, in_round: bool) -> Option<Serve> {
        let (said_s, sure) = self.peers.said_since(now.boot_s, in_round)?;
        let stated_s = self.root_distance_s(now.boot_s)?;
        let more = said_s > stated_s;
        if more || sure || !in_round {
            // They are to settle it soon, not in a poll of 1024 s.
            self.peers.poll_shortest(now.boot_s);
        }
        if !more && !sure {
            return None;
        }
        // It ran off faster than was allowed for, and goes on.
        let state_s = stated_s.max(said_s);
        self.rate = self.rate.max(Discipline::most_drift_rate());
        if let Some((u, at_s, _)) = &mut self.last {
            u.root_dispersion_s += state_s - u.root_distance_s();
            *at_s = now.boot_s;
        }
        if state_s >= MAXDIST {
            return self.serving.take().map(|_| Serve::Withdraw);
        }
        let s = self.serving.as_mut()?;
        s.state.root_dispersion_s = state_s - s.state.root_delay_s / 2.0;
        (s.made, s.rate) = (*now, self.rate);
        Some(Serve::Offer(s.offer(now)))
    }

    /// How many servers there are to be, if every name gives as many as it
    /// is asked for.
    fn servers_configured(&self) -> usize {
        self.cfg.servers.len() + self.cfg.pools.len() * self.cfg.pool_sources
    }

    /// Whether a reference clock may set the clock by more than PANICT
    /// alone: when no server is configured, or once those that are have
    /// had their say. That is when their first bursts are in, or, for those
    /// that do not answer, [`SERVERS_FIRST_S`] after the start.
    fn servers_heard(&mut self, now_s: f64) -> bool {
        // (Once: a later request that is not answered yet changes nothing.)
        self.heard = self.heard || self.servers_heard_now(now_s);
        self.heard
    }

    fn servers_heard_now(&self, now_s: f64) -> bool {
        if self.cfg.servers.is_empty() && self.cfg.pools.is_empty() {
            return true;
        }
        let b = self.peers.first_bursts(now_s);
        if now_s - self.started_s >= SERVERS_FIRST_S {
            return b.in_full;
        }
        let looking = !self.pending_names.is_empty()
            || self.lookups.servers > 0
            || !self.lookups.pools.is_empty();
        b.answered && b.all && !looking
    }

    /// If a reference clock stepped the clock and the servers now
    /// contradict it, their word may take the step back: the servo starts
    /// again. `r` is the update they gave. Two servers can undo it, that
    /// is, set the clock to within PANICT of where it was; another date
    /// takes [`LARGE_STEP_SERVERS`], as any does.
    fn undo_step(&mut self, r: Result<Update, NoUpdate>, now_s: f64) -> Result<Update, NoUpdate> {
        let Some((id, by_s)) = self.set_by else {
            return r;
        };
        if !self.peers.doubted(id) {
            // Once they have found it right, it was a good step.
            if self.peers.apart(id).is_some_and(|a| !a.outside) {
                self.set_by = None;
            }
            return r;
        }
        // Another reference clock's word is not theirs.
        if matches!(&r, Ok(u) if self.peers.refclock_config(u.system_peer).is_some()) {
            return r;
        }
        let off_s = match &r {
            Ok(u) => u.steer_offset_s.unwrap_or(u.offset_s),
            Err(NoUpdate::Panic(o)) => *o,
            Err(_) => return r,
        };
        let back = (off_s + by_s).abs() <= PANICT;
        if off_s.abs() <= PANICT && (off_s + by_s).abs() >= off_s.abs() {
            // They want something else than the step undone, and small.
            return r;
        }
        let servers = if back {
            REFCLOCK_CHECKERS
        } else {
            LARGE_STEP_SERVERS
        };
        // (Those that put it back are not kept waiting for others.)
        let configured = if back { 0 } else { self.servers_configured() };
        let r = match r {
            Ok(u) => u,
            Err(_) => self.peers.update(
                now_s,
                LargeStep::Agreed {
                    servers,
                    configured,
                    refclock: false,
                },
            )?,
        };
        eprintln!(
            "anyway-ntpd: the servers contradict {}, which stepped the clock by {by_s:+.3} s: taking it back",
            self.name_of(id)
        );
        self.set_by = None;
        self.undo = Some(servers);
        // (If the clock cannot be set, the update that follows says so.)
        let _ = self.discipline.restart(self.clock.as_mut());
        Ok(r)
    }

    /// The clock has been steered since the last time this was called: what
    /// was measured before goes with it.
    fn account_for_steering(&mut self, now_s: f64) {
        let for_s = now_s - self.accounted_s;
        if for_s <= 0.0 {
            return;
        }
        // (A clock whose adjustment cannot be read cannot be set either: the
        // next update says so.)
        let shown = self.peers.take_rates();
        self.discipline.crystal_shown(shown);
        if let Ok(moved) = self.discipline.moved(for_s, self.clock.as_ref()) {
            self.peers.slewed(moved);
            let _ = self
                .discipline
                .slewed(moved.by_s, for_s, self.clock.as_mut());
        }
        self.accounted_s = now_s;
    }

    fn update(&mut self, now: ClockReading) -> Option<Serve> {
        let now_s = now.boot_s;
        self.account_for_steering(now_s);
        let unix_s = (self.clock.unix_ns() / 1_000_000_000) as i64;
        if near_month_end(unix_s, LEAP_MARGIN_S) {
            return None;
        }
        // Until the first decision, not the first reading: the servo steps
        // on its second.
        let decided = self.discipline.decided();
        let large = match (decided, self.cfg.first_step_any) {
            (true, _) => LargeStep::Refuse,
            (false, true) => LargeStep::Allow,
            (false, false) => LargeStep::Agreed {
                servers: self.undo.unwrap_or(LARGE_STEP_SERVERS),
                configured: if self.undo.is_some() {
                    0
                } else {
                    self.servers_configured()
                },
                // (Only at the start: not again after it was misled.)
                refclock: !self.set_once && self.servers_heard(now_s),
            },
        };
        if decided {
            self.undo = None;
            self.set_once = true;
        }
        let r = self.peers.update(now_s, large);
        let u = match self.undo_step(r, now_s) {
            Ok(u) => u,
            Err(e) => {
                self.last_miss = Some(e);
                return self.state_what_is_said(&now, e == NoUpdate::Stale);
            }
        };
        self.stats.updates += 1;
        // Nobody's word counts for a time before this program was built.
        if let Some(o) = u.steer_offset_s
            && (unix_s as f64 + o) < (BUILT_UNIX_S - BUILT_SLACK_S) as f64
        {
            if self.stats.refused_steps == 0 {
                eprintln!(
                    "anyway-ntpd: refused: {} says it is {}, and this program was built on {}",
                    self.name_of(u.system_peer),
                    date((unix_s as f64 + o) as i64),
                    date(BUILT_UNIX_S)
                );
            }
            self.stats.refused_steps += 1;
            return None;
        }
        let reference = self
            .peers
            .refclock_config(u.system_peer)
            .map(|_| u.system_peer);
        if self.led_by != reference && self.stats.updates > 1 {
            let misled = self.led_by.is_some_and(|id| self.peers.doubted(id));
            if let Err(e) = self.led_ended(misled) {
                self.serving = None;
                return Some(Serve::SteerFailed(e));
            }
        }
        self.led_by = reference;
        let leap = leap_of(
            self.leaps.as_ref(),
            &u,
            reference.is_some(),
            self.peers.servers_leap(now_s, LEAP_SERVERS),
            unix_s,
        );
        let table = self.leaps.as_ref();
        if table.is_none_or(|t| unix_s >= t.expires_unix) {
            let note = unheeded_leap(self.peers.leaps_announced(now_s), leap, unix_s);
            if note.is_some() && note != self.unheeded_said {
                eprintln!("anyway-ntpd: {}", note.as_deref().unwrap_or_default());
                self.unheeded_said = note;
            }
        }
        self.poll_s = self.peers.interval_s(&u).max(1.0);
        let applied = match self
            .discipline
            .apply(&u, self.poll_s, leap, self.clock.as_mut())
        {
            Ok(a) => a,
            Err(e) => {
                self.serving = None;
                return Some(Serve::SteerFailed(e));
            }
        };
        if applied.after_gap {
            self.peers.poll_shortest(now_s);
        }
        if u.steer_offset_s.is_some() {
            self.last_reading_s = Some(now_s);
            self.next_miss_s = Some(now_s + self.poll_s + ANSWER_TIMEOUT_S);
        }
        let mut made = now;
        if let Some(by) = applied.step_ns {
            let after = (self.clock.unix_ns() / 1_000_000_000) as i64;
            let who = self.name_of(u.system_peer);
            let which = match self.cfg.steer {
                Steer::System => "the system clock",
                Steer::Virtual => "a virtual clock",
            };
            eprintln!("anyway-ntpd: {which}: {}", step_line(by, after, &who));
            self.stats.steps += 1;
            self.stepped_s = now_s;
            self.set_by = reference.map(|id| (id, by as f64 * 1e-9));
            self.undo = None;
            self.outstanding.clear();
            self.peers.after_step(now_s);
            // This client's own step is not one to notice.
            if self.cfg.steer == Steer::System {
                match crate::clocks::read() {
                    Ok(r) => (self.seen, made) = (r, r),
                    Err(e) => return Some(Serve::SteerFailed(e)),
                }
            }
        }
        let state = ServerState {
            leap,
            stratum: u.stratum,
            precision: -20,
            root_delay_s: u.root_delay_s,
            root_dispersion_s: u.root_dispersion_s,
            reference_id: u.reference_id,
            reference_time: self.clock.now(),
        };
        // A clock known to be wrong is no time to serve, nor to vouch for to
        // the kernel, however large an error is stated with it: not before
        // the step that puts it right, and not from MAXDIST on, where a
        // client would refuse it.
        let wrong = u.root_distance_s() >= MAXDIST
            || self
                .discipline
                .step_to_come(u.steer_offset_s.unwrap_or(u.offset_s));
        self.last = Some((u, now_s, applied));
        self.rate = self.discipline.drift_rate();
        if self.cfg.steer != Steer::System {
            return None;
        }
        // Led by a reference clock, what the servers have to say of it is
        // waited for at the start, as before a large step: until then its
        // word on itself is all there is.
        if wrong || (reference.is_some() && !self.servers_heard(now_s)) {
            return self.serving.take().map(|_| Serve::Withdraw);
        }
        let serving = Serving {
            state,
            made,
            until_s: made.boot_s + (3.0 * self.poll_s).max(16.0),
            offered_s: made.boot_s,
            rate: self.rate,
            reference,
        };
        let offer = serving.offer(&made);
        self.serving = Some(serving);
        Some(Serve::Offer(offer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::discipline::VirtualClock;
    use anyway_ntp::packet::ReferenceId;
    use anyway_ntp::system::NoUpdate;

    const GNSS: ReferenceId = ReferenceId(*b"GNSS");

    /// Readings of made-up clocks, `s` after a fixed start.
    fn at(s: f64) -> ClockReading {
        ClockReading {
            boot_s: 1000.0 + s,
            wall_minus_boot_ns: TRUE_NS as i64,
            suspended_ns: 0,
            spread_ns: 100,
        }
    }

    /// A client that thinks it steers the system clock; it steers a
    /// virtual one.
    fn core() -> ClientCore {
        let cfg = Config::parse(
            "[client]\nsteer = \"system\"\nbench_steer_system = true\n[[refclock]]\nreference_id = \"GNSS\"\ninterval_s = 1\n",
        )
        .unwrap();
        let clock = Box::new(VirtualClock::new(0.0));
        ClientCore::new(cfg.client.unwrap(), clock, &[], -20, at(0.0)).unwrap()
    }

    fn sample(c: &mut ClientCore, made: f64, now: f64) -> Result<Option<Serve>, String> {
        c.refclock_sample(GNSS, 1e-6, 1e-7, Leap::None, at(made), at(now))
    }

    fn served(c: &mut ClientCore) -> bool {
        c.grant(GNSS, 90.0, at(0.0), at(0.0)).unwrap();
        let mut offered = false;
        for k in 1..=8 {
            let t = f64::from(k);
            assert!(!matches!(c.pass(at(t)), Some(Serve::Withdraw)));
            offered = matches!(sample(c, t, t), Ok(Some(Serve::Offer(_))));
        }
        offered
    }

    #[test]
    fn a_step_by_someone_else_or_a_suspend_voids_everything() {
        for edit in [
            (|r: &mut ClockReading| r.wall_minus_boot_ns += 50_000_000) as fn(&mut ClockReading),
            |r| r.suspended_ns += 5_000_000_000,
        ] {
            let mut c = core();
            assert!(served(&mut c));
            let mut now = at(9.0);
            edit(&mut now);
            assert!(matches!(c.pass(now), Some(Serve::Withdraw)));
            assert_eq!(c.stats.breaks, 1);
            assert!(c.last.is_none() && c.serving.is_none());
            // A sample read before it is refused; one after it counts only
            // once granted again.
            let old = c.refclock_sample(GNSS, 1e-6, 1e-7, Leap::None, at(8.5), now);
            assert!(old.is_err());
            assert!(c.grant(GNSS, 90.0, at(8.5), now).is_err());
            let r = c.refclock_sample(GNSS, 1e-6, 1e-7, Leap::None, now, now);
            assert!(matches!(r, Ok(None)), "{r:?}");
            assert_eq!(c.last_miss, Some(NoUpdate::NoCandidates));
        }
    }

    /// A Pi without an RTC: the clock is hours off at the start.
    #[test]
    fn a_cold_start_more_than_1000_s_off_sets_the_clock_once() {
        for servo in ["kalman", "pi"] {
            let cfg = Config::parse(&format!(
                "[client]\nservo = \"{servo}\"\n[[refclock]]\nreference_id = \"GNSS\"\ninterval_s = 1\ngated = false\n"
            ))
            .unwrap();
            let clock = VirtualClock::new(-50_000.0);
            let handle = clock.clone();
            let mut c =
                ClientCore::new(cfg.client.unwrap(), Box::new(clock), &[], -20, at(0.0)).unwrap();
            for k in 1..=20 {
                let t = f64::from(k);
                c.pass(at(t));
                let off = -handle.offset_ns() * 1e-9;
                let _ = c.refclock_sample(GNSS, off, 1e-7, Leap::None, at(t), at(t));
            }
            assert_eq!(c.stats.steps, 1, "{servo}: {:?}", c.last_miss);
            assert!(handle.offset_ns().abs() < 1e6, "{} ns", handle.offset_ns());
            // Once it is set, such an offset is refused.
            for k in 21..=25 {
                let t = f64::from(k);
                let _ = c.refclock_sample(GNSS, 5000.0, 1e-7, Leap::None, at(t), at(t));
            }
            assert_eq!(c.stats.steps, 1, "{servo}");
        }
    }

    #[test]
    fn silence_is_holdover_and_then_not_served() {
        let mut c = core();
        assert!(served(&mut c));
        let mut withdrawn_at = None;
        for k in 9..60 {
            if matches!(c.pass(at(f64::from(k))), Some(Serve::Withdraw)) {
                withdrawn_at.get_or_insert(k);
            }
        }
        assert_eq!(c.discipline(60.0).state.name(), "holdover");
        assert_eq!(withdrawn_at, Some(17), "silent for eight intervals");
    }

    #[test]
    fn a_state_is_offered_again_inside_its_lease_with_its_dispersion_grown() {
        let mut c = core();
        assert!(served(&mut c));
        let s = c.serving.as_mut().unwrap();
        s.until_s = s.made.boot_s + 3072.0;
        // As if it came from servers, at 1024 s polls.
        s.reference = None;
        let first = s.state.root_dispersion_s;
        // (Eight readings do not teach the frequency to PHI yet.)
        let rate = s.rate;
        assert!(rate >= PHI);
        c.next_miss_s = None;
        let (mut last, mut n) = (8.0, 0);
        for k in 9..3000 {
            if let Some(Serve::Offer(o)) = c.pass(at(f64::from(k))) {
                assert!(o.check().is_ok());
                assert!(f64::from(k) - last <= 31.0);
                let grown = rate * (f64::from(k) - 8.0);
                assert!((o.state.root_dispersion_s - first - grown).abs() < 1e-9);
                (last, n) = (f64::from(k), n + 1);
            }
        }
        assert!(n >= 99, "{n}");
    }

    #[test]
    fn grants_and_samples_count_from_when_they_were_made() {
        let mut c = core();
        c.pass(at(100.0));
        // Held up: an old grant is no grant, a late one is what is left.
        assert!(c.grant(GNSS, 60.0, at(30.0), at(100.0)).is_err());
        assert!(c.grant(GNSS, 91.0, at(100.0), at(100.0)).is_err());
        c.grant(GNSS, 60.0, at(41.0), at(100.0)).unwrap();
        sample(&mut c, 100.0, 100.0).unwrap();
        assert_ne!(c.last_miss, Some(NoUpdate::NoCandidates));
        assert!(sample(&mut c, 101.5, 101.5).unwrap().is_none());
        assert_eq!(c.last_miss, Some(NoUpdate::NoCandidates), "ran out");
        // Old and out-of-order samples.
        assert!(sample(&mut c, 102.0, 104.0).is_err());
        assert!(sample(&mut c, 101.0, 101.6).is_err());
        // A grant made before a revocation and read after it.
        c.grant(GNSS, 0.0, at(110.0), at(110.0)).unwrap();
        assert!(c.grant(GNSS, 60.0, at(109.0), at(110.5)).is_err());
        c.grant(GNSS, 60.0, at(111.0), at(111.0)).unwrap();
    }

    #[test]
    fn a_grant_that_ends_withdraws_the_state_that_rested_on_it() {
        // Revoked: at once.
        let mut c = core();
        assert!(served(&mut c));
        let r = c.grant(GNSS, 0.0, at(8.1), at(8.1)).unwrap();
        assert!(matches!(r, Some(Serve::Withdraw)), "{r:?}");
        assert!(c.serving.is_none());
        // Run out: at the next pass, while the samples go on.
        let mut c = core();
        assert!(served(&mut c));
        c.grant(GNSS, 5.0, at(8.2), at(8.2)).unwrap();
        let mut ended = None;
        for k in 9..20 {
            let t = f64::from(k);
            if matches!(c.pass(at(t)), Some(Serve::Withdraw)) {
                ended.get_or_insert(k);
            }
            let _ = sample(&mut c, t, t);
        }
        assert_eq!(ended, Some(14));
    }

    #[test]
    fn a_leap_second_comes_from_the_table_before_anyone() {
        // Inserted at the end of 2026 (made up), expires in mid 2027.
        let table = LeapTable::parse("#@ 4023129600\n3692217600 37\n4007750400 38\n").unwrap();
        let last_day = 1_798_761_600 - 3_600;
        let mut c = core();
        assert!(served(&mut c));
        let (mut u, _, _) = c.last.clone().unwrap();
        let on = |u: &Update, t: Option<&LeapTable>, r, at| leap_of(t, u, r, None, at);
        assert_eq!(on(&u, Some(&table), false, last_day), Leap::Insert);
        assert_eq!(on(&u, Some(&table), false, last_day - 86_400), Leap::None);
        // The sources' word does not count beside it.
        u.leap = Leap::Delete;
        assert_eq!(on(&u, Some(&table), true, last_day), Leap::Insert);
        assert_eq!(
            on(&u, Some(&table), true, last_day - 31 * 86_400),
            Leap::None
        );
        // With no table, or an old one: a reference clock, or three servers.
        let old = LeapTable::parse("#@ 3900000000\n3692217600 37\n").unwrap();
        for t in [None, Some(&old)] {
            assert_eq!(on(&u, t, true, last_day), Leap::Delete);
            u.survivors = vec![1, 2];
            assert_eq!(on(&u, t, false, last_day), Leap::None);
            u.survivors = vec![1, 2, 3];
            assert_eq!(on(&u, t, false, last_day), Leap::Delete);
            // A reference clock that knows of none does not outvote them.
            u.leap = Leap::None;
            let by = Some(Leap::Insert);
            assert_eq!(leap_of(t, &u, true, by, last_day), Leap::Insert);
            assert_eq!(leap_of(t, &u, true, None, last_day), Leap::None);
            u.leap = Leap::Delete;
        }
        u.leap = Leap::None;
        let by = Some(Leap::Insert);
        assert_eq!(
            leap_of(Some(&table), &u, true, by, last_day - 86_400),
            Leap::None
        );
    }

    #[test]
    fn a_leap_second_too_few_announce_is_said() {
        let last_day = 1_798_761_600 - 3_600;
        let said = unheeded_leap((2, 0, 2), Leap::None, last_day).unwrap();
        assert!(said.contains("2 of 2 servers"), "{said}");
        // Acted on, not today, or nobody's word.
        assert_eq!(unheeded_leap((3, 0, 3), Leap::Insert, last_day), None);
        assert_eq!(
            unheeded_leap((2, 0, 2), Leap::None, last_day - 86_400),
            None
        );
        assert_eq!(unheeded_leap((0, 0, 3), Leap::None, last_day), None);
    }

    #[test]
    fn three_servers_announce_a_leap_second_beside_a_card() {
        for (n, announcing, said) in [(3, 3, true), (3, 2, true), (3, 1, false), (2, 2, false)] {
            let mut servers = good(n, 0.005);
            for s in &mut servers[..announcing] {
                s.leap = Leap::Insert;
            }
            let mut w = World::of(0.0, servers, Some(0.0));
            w.run_to(120, "a card and servers");
            assert!(w.c.led_by.is_some());
            let now_s = at(120.0).boot_s;
            let by = w.c.peers.servers_leap(now_s, LEAP_SERVERS);
            assert_eq!(by, said.then_some(Leap::Insert), "{announcing} of {n}");
        }
    }

    #[test]
    fn a_wildcard_listener_knows_its_own_addresses() {
        let any: IpAddr = "0.0.0.0".parse().unwrap();
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        // Every machine has a 127.0.0.1: a server that shows it follows a
        // daemon of its own, not this one.
        assert!(!own_reference_ids(&[any, lo]).contains(&reference_id_of(lo)));
        let own: IpAddr = "192.0.2.7".parse().unwrap();
        assert_eq!(own_reference_ids(&[lo, own]), [reference_id_of(own)]);
        assert!(own_reference_ids(&[]).is_empty());
    }

    /// A clock on made-up time: (ns since 1970, ppb set).
    #[derive(Clone)]
    struct Made(std::sync::Arc<std::sync::Mutex<(i128, f64)>>);

    impl SteeredClock for Made {
        fn unix_ns(&self) -> i128 {
            self.0.lock().unwrap().0
        }
        fn at_system(&self, ns: i128) -> i128 {
            ns
        }
        fn step_ns(&mut self, by_ns: i64) -> io::Result<()> {
            self.0.lock().unwrap().0 += i128::from(by_ns);
            Ok(())
        }
        fn set_frequency_ppb(&mut self, ppb: f64) -> io::Result<()> {
            self.0.lock().unwrap().1 = ppb;
            Ok(())
        }
        fn frequency_ppb(&self) -> io::Result<f64> {
            Ok(self.0.lock().unwrap().1)
        }
        fn set_leap(&mut self, _leap: Leap) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn it_leaves_the_clock_on_what_it_learnt_or_what_it_found() {
        let left_after = |readings: u32| {
            // The crystal is 20 ppm slow; found at -1234 ppb.
            let start = TRUE_NS;
            let clock = Made(std::sync::Arc::new(std::sync::Mutex::new((start, -1234.0))));
            let cfg = core().cfg.clone();
            let mut c = ClientCore::new(cfg, Box::new(clock.clone()), &[], -20, at(0.0)).unwrap();
            c.grant(GNSS, 90.0, at(0.0), at(0.0)).unwrap();
            // 1 ms behind at the start.
            let (mut err_ns, mut set) = (-1e6, 0.0);
            for k in 1..=readings {
                let t = f64::from(k);
                err_ns += clock.frequency_ppb().unwrap() - 20_000.0;
                clock.0.lock().unwrap().0 = start + i128::from(k) * 1_000_000_000 + err_ns as i128;
                c.pass(at(t));
                let _ = c.refclock_sample(GNSS, -err_ns * 1e-9, 1e-7, Leap::None, at(t), at(t));
                set = clock.frequency_ppb().unwrap();
            }
            let left = c.leave().unwrap();
            assert_eq!(clock.frequency_ppb().unwrap(), left);
            (set, left)
        };
        let (set, left) = left_after(3);
        assert_ne!(set, -1234.0, "steering");
        assert_eq!(left, -1234.0, "three readings teach little");
        // Twelve teach the crystal's own 20 ppm, and the part that was
        // steering the millisecond out is not left on.
        let (set, left) = left_after(12);
        assert!((left - 20_000.0).abs() < 1_000.0, "{left} ppb left");
        assert!((set - left).abs() > 100.0, "{set} ppb set, {left} left");
    }

    #[test]
    fn a_flooded_request_is_given_up() {
        let mut c = {
            let cfg = Config::parse("[client]\nservers = [\"127.0.0.1:9\"]\n").unwrap();
            let clock = Box::new(VirtualClock::new(0.0));
            ClientCore::new(cfg.client.unwrap(), clock, &[], -20, at(0.0)).unwrap()
        };
        let socket =
            StampedSocket::bind("127.0.0.1:0".parse().unwrap(), Duration::from_millis(1)).unwrap();
        let to = socket.local_addr().unwrap();
        let flood = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        for _ in 0..80 {
            flood.send_to(&[0; 48], to).unwrap();
        }
        c.outstanding.push(Outstanding {
            id: 0,
            socket,
            to: "127.0.0.1:9".parse().unwrap(),
            deadline_s: 1e9,
            read: 0,
        });
        c.receive(1000.0);
        assert_eq!(
            c.outstanding[0].read, MAX_READ_A_PASS,
            "one pass is bounded"
        );
        for _ in 0..4 {
            c.receive(1000.0);
        }
        assert!(c.outstanding.is_empty());
    }

    #[test]
    fn a_request_that_cannot_be_sent_waits_for_the_next_poll() {
        // Port 0 cannot be sent to.
        let mut c = {
            let cfg = Config::parse("[client]\nservers = [\"127.0.0.1:0\"]\n").unwrap();
            let clock = Box::new(VirtualClock::new(0.0));
            ClientCore::new(cfg.client.unwrap(), clock, &[], -20, at(0.0)).unwrap()
        };
        c.peers.add_server("127.0.0.1:0".parse().unwrap(), 1000.0);
        for k in 0..1000 {
            c.send_due(1000.0 + f64::from(k) * 0.01);
        }
        // Ten seconds: a burst's requests, 2 s apart, not a thousand.
        assert!((1..=6).contains(&c.stats.send_errors), "{:?}", c.stats);
        // Nor when no nonce or socket is to be had, and no request is made.
        let next = c.peers.next_due_s().unwrap();
        c.peers.postpone(0, next);
        // (On the grid of 64 s, which starts at random, the nearest slot
        // that is 0.45 of it away at least.)
        assert!(c.peers.next_due_s().unwrap() - next >= 0.45 * 64.0 - 1e-6);
    }

    #[test]
    fn a_time_before_the_build_is_refused_even_from_a_granted_reference_clock() {
        let clock = VirtualClock::new(0.0);
        let handle = clock.clone();
        let cfg = core().cfg.clone();
        let mut c = ClientCore::new(cfg, Box::new(clock), &[], -20, at(0.0)).unwrap();
        c.grant(GNSS, 90.0, at(0.0), at(0.0)).unwrap();
        // A receiver 1024 weeks behind, as after a week-number rollover.
        let rollover = -1024.0 * 7.0 * 86_400.0;
        for k in 1..=5 {
            let t = f64::from(k);
            c.pass(at(t));
            let r = c.refclock_sample(GNSS, rollover, 1e-7, Leap::None, at(t), at(t));
            assert!(matches!(r, Ok(None)), "{r:?}");
        }
        assert_eq!((c.stats.steps, c.stats.refused_steps), (0, 5));
        assert_eq!(handle.offset_ns(), 0.0);
    }

    /// A server of the [`World`].
    #[derive(Clone, Copy, Debug)]
    struct Peer {
        /// Its error, s; `None`: it does not answer.
        wrong_s: Option<f64>,
        /// The way out and the way back, s, and what is added at random.
        path_s: (f64, f64, f64),
        /// The root dispersion it states, s.
        stated_s: f64,
        leap: Leap,
    }

    fn peer(wrong_s: Option<f64>) -> Peer {
        Peer {
            wrong_s,
            path_s: (0.001, 0.001, 0.0),
            stated_s: 1e-4,
            leap: Leap::None,
        }
    }

    /// A client of GNSS, a pulse and servers, in a closed loop on made-up
    /// time: its clock runs `natural_ppb` off, and what it sets acts.
    struct World {
        c: ClientCore,
        clock: Made,
        t: u32,
        natural_ppb: f64,
        rng: u64,
        servers: Vec<Peer>,
        /// The receiver's error and the pulse's, s, while they are there.
        gnss: Option<f64>,
        pulse: Option<f64>,
        /// Not synchronised, seconds, once it was.
        lost: u32,
        /// The share of answers lost.
        loss: f64,
        /// The network is down until this second.
        silent_until: u32,
        /// How fast the receiver drifts away, s/s.
        gnss_drift: f64,
        /// When each server was last heard.
        heard: Vec<u32>,
        /// Requests sent.
        asked: u32,
        /// The noise of the receiver's samples, s (one standard deviation).
        gnss_noise_s: f64,
    }

    /// The true time at second 0, ns since 1970: noon on a day in the
    /// first half of a month, some days after this was built. It follows
    /// from the build, since the program refuses a time from before that
    /// ([`BUILT_UNIX_S`]): tests on a fixed date ran out one evening. (At
    /// the end of a month nothing is updated.)
    const TRUE_NS: i128 = {
        let mut day = BUILT_UNIX_S / 86_400 + 2;
        while !matches!(day_of_month(day), 3..=15) {
            day += 1;
        }
        (day * 86_400 + 43_200) as i128 * 1_000_000_000
    };

    /// The day of the month, `day` days after 1970-01-01.
    const fn day_of_month(day: i64) -> i64 {
        // Counted in eras of 400 years from 0000-03-01.
        let of_era = (day + 719_468).rem_euclid(146_097);
        let year = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
        let of_year = of_era - (365 * year + year / 4 - year / 100);
        let month = (5 * of_year + 2) / 153;
        of_year - (153 * month + 2) / 5 + 1
    }

    #[test]
    fn the_made_up_time_is_after_the_build_and_not_at_a_month_s_end() {
        for (unix_s, day) in [(951_782_400, 29), (951_868_800, 1), (1_798_675_200, 31)] {
            assert_eq!(day_of_month(unix_s / 86_400), day);
        }
        let start_s = (TRUE_NS / 1_000_000_000) as i64;
        assert!(start_s > BUILT_UNIX_S && start_s < BUILT_UNIX_S + 30 * 86_400);
        assert!(!near_month_end(start_s, 86_400));
    }

    impl World {
        fn new(off_s: f64, servers: &[Option<f64>], gnss: Option<f64>) -> World {
            Self::of(off_s, servers.iter().map(|w| peer(*w)).collect(), gnss)
        }

        fn of(off_s: f64, servers: Vec<Peer>, gnss: Option<f64>) -> World {
            Self::shifted(off_s, servers, gnss, 300.0)
        }

        fn shifted(off_s: f64, servers: Vec<Peer>, gnss: Option<f64>, shift_s: f64) -> World {
            Self::with_servo(off_s, servers, gnss, shift_s, "kalman")
        }

        fn with_servo(
            off_s: f64,
            servers: Vec<Peer>,
            gnss: Option<f64>,
            shift_s: f64,
            servo: &str,
        ) -> World {
            let names: Vec<String> = (1..=servers.len())
                .map(|i| format!("\"192.0.2.{i}\""))
                .collect();
            let cfg = Config::parse(&format!(
                "[client]\nservers = [{}]\nservo = \"{servo}\"\nsteer = \"system\"\nbench_steer_system = true\n[[refclock]]\nreference_id = \"GNSS\"\n[[refclock]]\nreference_id = \"PPS\"\nkind = \"pps\"\ngated = false\n",
                names.join(", ")
            ))
            .unwrap();
            let start = TRUE_NS + (off_s * 1e9) as i128;
            let clock = Made(std::sync::Arc::new(std::sync::Mutex::new((start, 0.0))));
            let mut c = ClientCore::new(
                cfg.client.unwrap(),
                Box::new(clock.clone()),
                &[],
                -20,
                at(0.0),
            )
            .unwrap();
            // No name lookups: those run in real time. And no random grid:
            // a run is the same every time.
            c.pending_names.clear();
            c.peers.shift_grid(shift_s);
            for i in 1..=servers.len() {
                c.peers
                    .add_server(format!("192.0.2.{i}:123").parse().unwrap(), 1000.0);
            }
            World {
                c,
                clock,
                t: 0,
                natural_ppb: 0.0,
                rng: 1,
                servers,
                gnss,
                pulse: None,
                lost: 0,
                loss: 0.0,
                silent_until: 0,
                gnss_drift: 0.0,
                heard: Vec::new(),
                asked: 0,
                gnss_noise_s: 0.0,
            }
        }

        fn random(&mut self) -> f64 {
            self.rng ^= self.rng >> 12;
            self.rng ^= self.rng << 25;
            self.rng ^= self.rng >> 27;
            (self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
        }

        fn off_s(&self) -> f64 {
            let ns = self.clock.unix_ns() - TRUE_NS - i128::from(self.t) * 1_000_000_000;
            ns as f64 * 1e-9
        }

        /// What is served: the largest error stated now, s.
        fn stated_s(&self) -> Option<f64> {
            self.c.serving.as_ref()?;
            self.c.root_distance_s(at(f64::from(self.t)).boot_s)
        }

        /// (A step reads the machine's own clocks, which know nothing of
        /// the made-up time.)
        fn mend(&mut self, now: ClockReading) {
            self.c.seen = now;
            if let Some(s) = &mut self.c.serving
                && s.made.broken_by(&now).is_some()
            {
                s.until_s += now.boot_s - s.made.boot_s;
                (s.made, s.offered_s) = (now, now.boot_s);
            }
        }

        /// One second, ending at `t`.
        fn second(&mut self, t: u32) {
            let now = at(f64::from(t));
            self.t = t;
            if let Some(e) = &mut self.gnss {
                *e += self.gnss_drift;
            }
            let ppb = self.natural_ppb + self.clock.frequency_ppb().unwrap();
            self.clock.0.lock().unwrap().0 += 1_000_000_000 + ppb as i128;
            // (As a pass does before it takes answers in.)
            self.c.account_for_steering(now.boot_s);
            for (id, to) in self.c.peers.due(now.boot_s) {
                let nonce = Timestamp::from_bits((self.random() * 1e18) as u64 + 1);
                let t1 = self.c.clock.now();
                let req = self.c.peers.poll(id, now.boot_s, nonce, t1).unwrap();
                self.asked += 1;
                let IpAddr::V4(ip) = to.ip() else { continue };
                let p = self.servers[usize::from(ip.octets()[3]) - 1];
                let Some(wrong_s) = p.wrong_s else { continue };
                if t < self.silent_until || self.random() < self.loss {
                    continue;
                }
                let (out, back, more) = p.path_s;
                let (out, back) = (out + more * self.random(), back + more * self.random());
                self.heard.resize(self.servers.len(), 0);
                self.heard[usize::from(ip.octets()[3]) - 1] = t;
                let s = anyway_ntp::time::Interval::from_seconds;
                let there = t1.add(s(wrong_s - self.off_s() + out));
                let state = ServerState {
                    leap: p.leap,
                    stratum: 1,
                    precision: -20,
                    root_delay_s: 0.0,
                    root_dispersion_s: p.stated_s,
                    reference_id: ReferenceId(*b"PPS\0"),
                    reference_time: there.add(s(-1.0)),
                };
                let answer = anyway_ntp::server::reply(&req, there, &state, there).unwrap();
                self.c
                    .peers
                    .receive(id, &answer, t1.add(s(out + back)), now.boot_s);
            }
            self.c.pass(now);
            self.mend(now);
            for (name, wrong_s) in [(GNSS, self.gnss), (ReferenceId(*b"PPS\0"), self.pulse)] {
                let Some(wrong_s) = wrong_s else { continue };
                if name == GNSS {
                    let _ = self.c.grant(GNSS, 90.0, now, now);
                }
                let mut off = wrong_s - self.off_s();
                if name == GNSS && self.gnss_noise_s > 0.0 {
                    let (a, b) = (1.0 - self.random(), self.random());
                    let normal = (-2.0 * a.ln()).sqrt() * (std::f64::consts::TAU * b).cos();
                    off += self.gnss_noise_s * normal;
                }
                let _ = self
                    .c
                    .refclock_sample(name, off, 1e-5, Leap::None, now, now);
                self.mend(now);
            }
            if self.c.stats.updates > 0 && self.c.serving.is_none() {
                self.lost += 1;
            }
        }

        /// Seconds up to `t`; the true error never past the error stated.
        fn run_to(&mut self, t: u32, what: &str) {
            for t in self.t + 1..=t {
                self.second(t);
                if let Some(most) = self.stated_s() {
                    let off = self.off_s();
                    assert!(
                        off.abs() <= most,
                        "{what}, at {t} s: {:.1} ms off, {:.1} ms stated",
                        off * 1e3,
                        most * 1e3
                    );
                }
            }
        }
    }

    /// Good servers on paths of `base_s` each way.
    fn good(n: usize, base_s: f64) -> Vec<Peer> {
        let p = Peer {
            path_s: (base_s, base_s, base_s / 10.0),
            ..peer(Some(0.0))
        };
        vec![p; n]
    }

    /// The review's cases: a pulse, or a card, some way off, and four good
    /// servers near and far.
    #[test]
    fn a_reference_the_servers_contradict_states_it_or_does_not_lead() {
        for base_s in [0.0002, 0.005, 0.03] {
            for wrong_s in [0.04, -0.06, 0.09, 0.099] {
                let what = format!("a pulse {wrong_s} s off, paths of {base_s} s");
                let mut w = World::of(0.0, good(4, base_s), None);
                w.pulse = Some(wrong_s);
                w.run_to(6000, &what);
                assert!(w.stated_s().is_some(), "{what}: not served");
                if base_s < 0.03 {
                    assert!(w.off_s().abs() < 0.006, "{what}: {} s", w.off_s());
                }
                let what = format!("a card {wrong_s} s off, paths of {base_s} s");
                let mut w = World::of(0.0, good(4, base_s), Some(wrong_s));
                w.run_to(6000, &what);
                assert!(w.stated_s().is_some(), "{what}: not served");
            }
        }
    }

    /// Right for an hour, and then not.
    #[test]
    fn a_reference_that_goes_wrong_states_it_at_once() {
        for wrong_s in [0.02, 0.06, 0.09, -0.3] {
            for by_pulse in [false, true] {
                let what = format!("{wrong_s} s off after an hour, by pulse {by_pulse}");
                let mut w = World::of(0.0, good(4, 0.005), None);
                let put = |w: &mut World, e| {
                    *(if by_pulse { &mut w.pulse } else { &mut w.gnss }) = Some(e);
                };
                put(&mut w, 0.0);
                w.run_to(3600, &what);
                put(&mut w, wrong_s);
                w.run_to(9000, &what);
                // Gone for a while, and back wrong.
                (w.pulse, w.gnss) = (None, None);
                w.run_to(12_000, &what);
                put(&mut w, -wrong_s);
                w.run_to(15_000, &what);
            }
        }
    }

    /// A right receiver goes on being served, with the error it states no
    /// larger, when the servers beside it are silent for days; and beside
    /// servers that answer it is never far up either.
    #[test]
    fn silent_servers_do_not_stop_a_receiver() {
        for silent in [true, false] {
            let mut w = World::of(0.0, good(4, 0.005), Some(0.0));
            w.natural_ppb = 20_000.0;
            w.run_to(7200, "with servers");
            if silent {
                w.silent_until = u32::MAX;
            }
            let mut most = 0.0f64;
            for t in 7201..=3 * 86_400 {
                w.second(t);
                most = most.max(w.stated_s().expect("served"));
                assert!(w.off_s().abs() < 0.001, "at {t} s: {} s", w.off_s());
            }
            assert!(most < 0.05, "silent {silent}: {most} s stated");
            let stated = w.stated_s().unwrap();
            assert!(stated < 0.05, "silent {silent}: {stated} s at the end");
        }
    }

    /// A clock set wrong, and one wrong at the start, is stepped right with a
    /// card too: alone, with servers, and when it comes after them.
    #[test]
    fn a_clock_wrong_beside_a_card_is_stepped_right() {
        for n in [0, 4] {
            for wrong_s in [3.0, -40.0, 5000.0] {
                let what = format!("{n} servers, set {wrong_s} s wrong");
                let mut w = World::of(0.05, good(n, 0.001), Some(0.0));
                (1..=2000).for_each(|t| w.second(t));
                w.clock.0.lock().unwrap().0 += (wrong_s * 1e9) as i128;
                w.c.clock_broke(at(2000.0).boot_s).unwrap();
                (2001..=2200).for_each(|t| w.second(t));
                assert!(w.off_s().abs() < 0.01, "{what}: {} s", w.off_s());
                assert!(w.stated_s().is_some(), "{what}");
            }
        }
        for from in [5, 17, 40, 100] {
            let what = format!("a card from {from} s on");
            let mut w = World::of(40.0, good(4, 0.001), None);
            (1..=from).for_each(|t| w.second(t));
            w.gnss = Some(0.0);
            (from + 1..=300).for_each(|t| w.second(t));
            assert!(w.off_s().abs() < 0.01, "{what}: {} s", w.off_s());
        }
    }

    /// Servers that differ by more than they allow for do not leave the
    /// clock where it is: it goes to the middle, and states how far off that
    /// may be.
    #[test]
    fn servers_that_differ_still_set_the_clock() {
        let apart: [&[f64]; 5] = [
            &[0.0, 0.002],
            &[0.0, 0.005],
            &[0.0, 0.010],
            &[0.0, 0.020],
            &[0.0, 0.008, 0.016],
        ];
        for wrong in apart {
            for off_s in [3.0, -40.0, 0.05] {
                let what = format!("{wrong:?}, {off_s} s off");
                let mut servers = good(wrong.len(), 0.001);
                for (p, e) in servers.iter_mut().zip(wrong) {
                    p.wrong_s = Some(*e);
                }
                let mut w = World::of(off_s, servers, None);
                (1..=3600).for_each(|t| w.second(t));
                let (least, most) = (-0.002, wrong[wrong.len() - 1] + 0.002);
                let off = w.off_s();
                assert!((least..=most).contains(&off), "{what}: {off} s");
                let stated = w.stated_s().expect(&what);
                assert!(stated >= off.abs(), "{what}: {off} s, {stated} s stated");
            }
        }
    }

    /// A card that was seen to drift while the servers answered goes on
    /// being suspected of it when they fall silent.
    #[test]
    fn a_drift_that_was_seen_is_not_forgotten_when_the_servers_fall_silent() {
        for ppm in [10.0, 50.0, -30.0] {
            let mut w = World::of(0.0, good(4, 0.001), Some(0.0));
            (1..=7200).for_each(|t| w.second(t));
            w.gnss_drift = ppm * 1e-6;
            // Seen by two rounds or so.
            (7201..=9300).for_each(|t| w.second(t));
            w.silent_until = u32::MAX;
            for t in 9301..=9300 + 20_000 {
                w.second(t);
                if let Some(stated) = w.stated_s() {
                    let off = w.off_s().abs();
                    assert!(
                        off <= stated,
                        "{ppm} ppm, at {t} s: {off} s, {stated} s stated"
                    );
                }
            }
        }
    }

    /// The review's 90 ms pulse read "locked ... at most 5.0 ms".
    #[test]
    fn a_contradicted_reference_is_not_locked_on() {
        for wrong_s in [0.09, 0.03, 0.0] {
            let mut w = World::of(0.0, good(4, 0.005), Some(wrong_s));
            w.run_to(3000, "a card off");
            let now_s = at(3000.0).boot_s;
            let d = w.c.discipline(now_s);
            let e = d.estimated_error_ns.unwrap() * 1e-9;
            let locked = d.state == anyway_clock_discipline::sys::SysState::Locked;
            assert_eq!(locked, wrong_s == 0.0, "{wrong_s}: {:?}", d.state);
            if locked {
                assert_eq!(w.c.contradiction_s(), None);
            } else {
                assert!((e - wrong_s).abs() < 0.005, "{wrong_s}: {e}");
                let said = w.c.contradiction_s().unwrap();
                assert!((said - wrong_s).abs() < 0.002, "{wrong_s}: {said}");
            }
        }
    }

    /// The card contradicts the pulse, and stops.
    #[test]
    fn a_pulse_the_card_contradicted_does_not_lead_once_the_card_is_gone() {
        let mut w = World::of(0.0, good(4, 0.005), Some(0.0));
        w.pulse = Some(0.04);
        w.run_to(3000, "with the card");
        w.gnss = None;
        w.run_to(9000, "without it");
        assert!(w.off_s().abs() < 0.006, "{} s", w.off_s());
        assert!(w.stated_s().is_some());
    }

    /// One server, whose last answer of the burst is slow: there is no
    /// newest sample to steer by, but the clock is known to be off.
    #[test]
    fn a_step_to_come_is_known_from_the_filter_too() {
        let mut w = World::of(0.5, vec![peer(Some(0.0))], None);
        for t in 1..=400 {
            w.servers[0].path_s = if (13..=20).contains(&t) {
                (0.4, 0.4, 0.0)
            } else {
                (0.001, 0.001, 0.0)
            };
            w.second(t);
            if w.stated_s().is_some() {
                assert!(
                    w.off_s().abs() < 0.125,
                    "served {} s off at {t} s",
                    w.off_s()
                );
            }
        }
        assert!(w.stated_s().is_some() && w.off_s().abs() < 0.01);
    }

    /// The rule this program stands on: the true error is never past the
    /// error stated. Random servers, references, crystals, faults and
    /// absences; returns where it does not hold.
    ///
    /// What it leaves out, since nobody could know: a reference that is
    /// wrong with fewer than two right servers to show it, or a majority of
    /// the servers wrong; and by as much as the right servers are off
    /// themselves, their word on a wrong reference is off too.
    fn random_run(seed: u64) -> Result<u32, String> {
        let mut w = World::of(0.0, Vec::new(), None);
        w.rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let log = |w: &mut World, low: f64, high: f64| {
            let sign = if w.random() < 0.5 { -1.0 } else { 1.0 };
            sign * low * (high / low).powf(w.random())
        };
        let n = 2 + (w.random() * 4.0) as usize;
        let false_ones = (w.random() * ((n - 1) / 2 + 1) as f64) as usize;
        let near = w.random() < 0.4;
        let (mut servers, mut theirs) = (Vec::new(), 0.0f64);
        for i in 0..n {
            let base = if near {
                0.0002
            } else {
                0.002 + 0.03 * w.random()
            };
            let (out, back) = (base * (1.0 + w.random()), base * (1.0 + w.random()));
            let stated_s = 1e-4 + 0.003 * w.random();
            let mut wrong_s = stated_s * (2.0 * w.random() - 1.0);
            if i < false_ones {
                wrong_s = log(&mut w, 0.02, 100.0);
            }
            // (A false one that is not far enough out to be noticed has its
            // part in what they say together.)
            if wrong_s.abs() < 0.1 {
                theirs = theirs.max(wrong_s.abs() + (out - back).abs() / 2.0 + base * 0.1);
            }
            servers.push(Peer {
                wrong_s: Some(wrong_s),
                path_s: (out, back, 0.2 * base * w.random()),
                stated_s,
                leap: Leap::None,
            });
        }
        let natural_ppb = 1e5 * (2.0 * w.random() - 1.0);
        let off_s = log(&mut w, 1e-4, 2.0);
        let shift_s = 1024.0 * w.random();
        // Some paths are noisy, and some lose a lot.
        if w.random() < 0.3 {
            let more = log(&mut w, 0.0005, 0.02).abs();
            servers
                .iter_mut()
                .for_each(|p: &mut Peer| p.path_s.2 += more);
            // (Uneven by so much at the most, and nobody can see it.)
            theirs += more / 2.0;
        }
        let loss = if w.random() < 0.3 {
            0.6 * w.random()
        } else {
            0.0
        };
        let servo = if w.random() < 0.3 { "pi" } else { "kalman" };
        let mut w = World {
            rng: w.rng,
            natural_ppb,
            loss,
            ..World::with_servo(off_s, servers.clone(), None, shift_s, servo)
        };
        let what = format!(
            "seed {seed}: {n} servers, {false_ones} false, near {near}, {natural_ppb:.0} ppb, {servo}, lost {loss:.2}"
        );
        let mut served = 0;
        let mut changes = String::new();
        for t in 1..=12_000 {
            // Something changes every quarter of an hour or so.
            if t == 1 || w.random() < 1.0 / 900.0 {
                // Servers fall silent and come back.
                let mut there = [0, 0];
                for i in 0..n {
                    let answers = w.random() < 0.8;
                    w.servers[i].wrong_s = servers[i].wrong_s.filter(|_| answers);
                    there[usize::from(i < false_ones)] += usize::from(answers);
                }
                // The false ones never have the word to themselves.
                if there[1] >= there[0] {
                    w.servers[..false_ones]
                        .iter_mut()
                        .for_each(|p| p.wrong_s = None);
                    there[1] = 0;
                }
                let shown = there[0] >= 2;
                for by_pulse in [false, true] {
                    let now = match (w.random() * 4.0) as u32 {
                        0 => None,
                        1 | 2 => Some(1e-5 * (2.0 * w.random() - 1.0)),
                        // Shown by two right servers, or not to be known.
                        _ if shown && t >= w.silent_until => Some(log(&mut w, 1e-3, 5000.0)),
                        _ => Some(0.0),
                    };
                    changes +=
                        &format!(" {t}:{}{now:.4?}", if by_pulse { "pulse" } else { "card" });
                    *(if by_pulse { &mut w.pulse } else { &mut w.gnss }) = now;
                }
                // A receiver, or a card nobody disciplines, that drifts away:
                // only the servers can show it.
                w.gnss_drift = 0.0;
                if shown && t >= w.silent_until && w.random() < 0.2 {
                    w.gnss_drift = log(&mut w, 1e-6, 50e-6);
                    changes += &format!(" drift {:.1} ppm", w.gnss_drift * 1e6);
                }
                changes += &format!(" ({there:?} answer)");
            }
            // The network goes down, also in the first minutes, while an
            // offset is being steered out.
            // (While both references are right: nobody could know otherwise.)
            let right =
                w.gnss_drift == 0.0 && [w.gnss, w.pulse].iter().flatten().all(|e| e.abs() < 1e-4);
            if w.random() < if t < 600 { 1.0 / 300.0 } else { 1.0 / 2000.0 } && right {
                w.silent_until = t + log(&mut w, 20.0, 4000.0).abs() as u32;
                changes += &format!(" {t}:down-{}", w.silent_until);
            }
            w.second(t);
            if let Some(most) = w.stated_s() {
                served += 1;
                let off = w.off_s().abs();
                // (Two right servers have to have been heard, and lately,
                // before a wrong reference is anybody's to know. After that
                // it is trusted alone.)
                let lately = |last: &&u32| **last > 0 && t - **last < 4096;
                let heard = w.heard.iter().skip(false_ones).filter(lately).count();
                let right = [w.gnss, w.pulse].iter().flatten().all(|e| e.abs() < 1e-4);
                if off > most + theirs && (right || heard >= 2) {
                    return Err(format!(
                        "{what}: at {t} s {:.2} ms off, {:.2} ms stated, servers within {:.2};{changes}",
                        off * 1e3,
                        most * 1e3,
                        theirs * 1e3
                    ));
                }
            }
        }
        Ok(served)
    }

    #[test]
    fn the_true_error_is_never_past_the_error_stated() {
        // RUNS and FROM: more, and other, seeds than the usual.
        let of = |name: &str, or: u64| {
            let given = std::env::var(name).ok();
            given.and_then(|n| n.parse().ok()).unwrap_or(or)
        };
        let (n, from) = (of("RUNS", 60), of("FROM", 1));
        let (mut served, mut bad) = (0u64, Vec::new());
        for seed in from..from + n {
            match random_run(seed) {
                Ok(s) => served += u64::from(s),
                Err(e) => bad.push(e),
            }
        }
        assert!(
            bad.is_empty(),
            "{} of {n}:\n{}",
            bad.len(),
            bad[..bad.len().min(12)].join("\n")
        );
        assert!(
            served > n * 12_000 / 2,
            "served {served} s of {}",
            n * 12_000
        );
    }

    /// A harder world than [`random_run`]'s: right servers that start to
    /// answer late, or lose up to half of their answers; some that jitter by
    /// more than they state; false ones, fewer than the right, that agree on
    /// a date or each have their own, or lie by milliseconds; a clock that
    /// starts right or years off; a crystal that jumps or ramps. In every
    /// mix. Returns where the clock is served wrong, is set to a time that
    /// nobody gave or to that of a minority, or does not find back.
    ///
    /// What it leaves out, since nobody could know: how far a crystal's jump
    /// takes the clock before most of the right servers are heard again.
    fn hostile_run(seed: u64) -> Result<(), String> {
        const YEAR: f64 = 365.25 * 86_400.0;
        const END: u32 = 26_000;
        let mut w = World::of(0.0, Vec::new(), None);
        w.rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut r = || w.random();
        let right = 3 + (r() * 4.0) as usize;
        let false_ones = if r() < 0.6 {
            1 + (r() * (right - 1) as f64) as usize
        } else {
            0
        };
        let n = right + false_ones;
        let sign = if r() < 0.5 { -1.0 } else { 1.0 };
        let lie = sign * [YEAR, 86_400.0, 3600.0, 0.02 + 0.3 * r()][(r() * 4.0) as usize];
        let one_lie = r() < 0.6;
        let base = [0.0001, 0.002, 0.01][(r() * 3.0) as usize];
        // Each when it likes, or all together, as behind a network that
        // comes up.
        let late = r() < 0.5;
        let together = (r() < 0.5).then(|| (10.0 + 110.0 * r()) as u32);
        let jitters = r() < 0.3;
        let mut servers = Vec::new();
        let mut from = Vec::new();
        for i in 0..n {
            let k = if one_lie { 1.0 } else { 1.0 + i as f64 };
            servers.push(Peer {
                wrong_s: Some(if i < false_ones { lie * k } else { 0.0 }),
                path_s: (base, base, base / 10.0),
                stated_s: 1e-4,
                leap: Leap::None,
            });
            // The false ones are there from the start.
            let at = if late && i >= false_ones {
                together.unwrap_or((r() * 240.0) as u32)
            } else {
                0
            };
            from.push(at);
        }
        let loss = if r() < 0.5 { 0.5 * r() } else { 0.0 };
        let off_s = [0.0, 0.05, -3.0, 5000.0, -10.0 * YEAR][(r() * 5.0) as usize];
        let ppb = 5e4 * (2.0 * r() - 1.0);
        let jump_at = 2000 + (r() * 10_000.0) as u32;
        let jump_ppb = if r() < 0.5 {
            1e3 * (30.0 + 70.0 * r()) * if r() < 0.5 { -1.0 } else { 1.0 }
        } else {
            0.0
        };
        let ramp_ppb_h = if r() < 0.3 { 30_000.0 * r() } else { 0.0 };
        let shift_s = 1024.0 * r();
        let servo = if r() < 0.2 { "pi" } else { "kalman" };
        let what = format!(
            "seed {seed}: {right} right, {false_ones} false by {lie:.3} s (one {one_lie}), paths {base}, late {from:?}, jitters {jitters}, lost {loss:.2}, start {off_s:.0} s, jump {:.0} ppm at {jump_at}, ramp {:.0} ppm/h, {servo}",
            jump_ppb / 1e3,
            ramp_ppb_h / 1e3
        );
        let mut w = World {
            rng: w.rng,
            natural_ppb: ppb,
            loss,
            ..World::with_servo(off_s, servers.clone(), None, shift_s, servo)
        };
        w.heard = vec![0; n];
        let mut steps = 0;
        // Since when more right ones than false ones are heard, and when the
        // clock was served last.
        let (mut known, mut served) = (0, 0);
        // How long the clock ran unseen, by the last half minute.
        let (mut ran_s, mut ran_at) = (0.0f64, 0);
        for t in 1..=END {
            for i in 0..n {
                let there = servers[i].wrong_s.filter(|_| t >= from[i]);
                // (The last one, a right one.)
                let more = if jitters && i == n - 1 {
                    0.01 * (w.random() - 0.5)
                } else {
                    0.0
                };
                w.servers[i].wrong_s = there.map(|e| e + more);
            }
            if t == jump_at {
                w.natural_ppb += jump_ppb;
            }
            // (Up to 8 h of it are 240 ppm: it turns.)
            let up = if t / 7200 % 2 == 0 { 1.0 } else { -1.0 };
            w.natural_ppb += up * ramp_ppb_h / 3600.0;
            w.second(t);
            let off = w.off_s().abs();
            // Those heard by now, in the last polls.
            let heard = |r: std::ops::Range<usize>| {
                r.filter(|i| w.heard[*i] > 0 && t - w.heard[*i] < 8192)
                    .count()
            };
            let (rights, falses) = (heard(false_ones..n), heard(0..false_ones));
            if rights <= falses {
                known = t;
            }
            // (Till then a small lie is not to be known for one; and for
            // some polls more it is being steered out.)
            let small = lie.abs() < 1000.0 && t < known + 900;
            if w.c.stats.steps > steps {
                steps = w.c.stats.steps;
                let near = |e: f64| (w.off_s() - e).abs() < 0.2;
                let to_false = servers[..false_ones]
                    .iter()
                    .any(|p| p.wrong_s.is_some_and(near));
                if !near(0.0) && !to_false {
                    return Err(format!(
                        "STEP-NOBODY {what}: at {t} s to {:.3} s",
                        w.off_s()
                    ));
                }
                if !near(0.0) && rights >= falses && !small {
                    return Err(format!(
                        "STEP-FALSE {what}: at {t} s, {rights} right heard, {falses} false"
                    ));
                }
                // (A majority of all that answer: nobody could know.)
                if !near(0.0) && !small {
                    return Ok(());
                }
            }
            if let Some(most) = w.stated_s().filter(|_| !small) {
                served = t;
                let mut ago: Vec<u32> = w.heard[false_ones..].iter().map(|h| t - h).collect();
                ago.sort_unstable();
                // (An answer is not used in the second it comes in.)
                let unseen_s = f64::from(ago[right / 2].min(t.saturating_sub(jump_at)));
                if unseen_s >= ran_s || t > ran_at + 30 {
                    (ran_s, ran_at) = (unseen_s, t);
                }
                let unseen_s = ran_s;
                let unseen = (jump_ppb.abs() * 1e-9 - 15e-6).max(0.0) * unseen_s;
                let theirs = if jitters { 0.005 } else { 0.0 } + base * 0.1;
                if off > most + unseen + theirs {
                    return Err(format!(
                        "UNDERSTATED {what}: at {t} s {:.2} ms off, {:.2} ms stated",
                        off * 1e3,
                        most * 1e3
                    ));
                }
            }
        }
        // Found back, 14,000 s after the last that happened. (How far off it is
        // may take some, on long paths; that is in the error stated.)
        if END - served > 4096 || w.off_s().abs() > 0.1 {
            return Err(format!(
                "LOST {what}: {:.3} s off at the end, last served at {served}",
                w.off_s()
            ));
        }
        Ok(())
    }

    /// RUNS and FROM as above.
    #[test]
    fn a_hostile_world_never_misleads_it_and_it_finds_back() {
        let of = |name: &str, or: u64| {
            let given = std::env::var(name).ok();
            given.and_then(|n| n.parse().ok()).unwrap_or(or)
        };
        let (n, from) = (of("RUNS", 60), of("FROM", 1));
        let bad: Vec<String> = (from..from + n)
            .filter_map(|seed| hostile_run(seed).err())
            .collect();
        let of_kind = |k: &str| bad.iter().filter(|b| b.starts_with(k)).count();
        assert!(
            bad.is_empty(),
            "{} of {n}: {} to nobody's time, {} to a minority's, {} understated, {} lost:\n{}",
            bad.len(),
            of_kind("STEP-NOBODY"),
            of_kind("STEP-FALSE"),
            of_kind("UNDERSTATED"),
            of_kind("LOST"),
            bad[..bad.len().min(of("SHOW", 20) as usize)].join("\n")
        );
    }

    /// The answers stop while a large offset is being steered out, and come
    /// back: the servo must not hold the right readings for outliers and
    /// steer the wrong way.
    #[test]
    fn answers_that_come_back_after_a_gap_are_steered_by() {
        for off_s in [0.1, -0.06] {
            for (from, to) in [(30, 300), (60, 200), (90, 400), (200, 700)] {
                for shift_s in [0.0, 13.0, 30.0, 47.0] {
                    let what = format!("{off_s} s off, silent from {from} to {to} s, {shift_s}");
                    let mut w = World::shifted(off_s, good(3, 0.001), None, shift_s);
                    let mut then = 0.0;
                    for t in 1..=3000 {
                        let silent = (from..to).contains(&t);
                        w.servers
                            .iter_mut()
                            .for_each(|p| p.wrong_s = (!silent).then_some(0.0));
                        w.second(t);
                        let off = w.off_s().abs();
                        // A poll after they came back.
                        if t <= to + 70 {
                            then = off;
                        }
                        assert!(
                            off < then + 0.001 || t < from,
                            "{what}: at {t} s {off} s off, {then} s with the first of them"
                        );
                    }
                    assert!(w.off_s().abs() < 0.002, "{what}: {} s", w.off_s());
                }
            }
        }
    }

    /// The second review's points: in a gap the steering stops at the right
    /// time and the clock then keeps the crystal's frequency, with either
    /// servo and a crystal 80 ppm off; and when the answers are back the
    /// polls are short again.
    #[test]
    fn in_a_gap_it_neither_runs_past_nor_drifts_away() {
        for servo in ["kalman", "pi"] {
            for natural_ppb in [80_000.0, -30_000.0] {
                // After so many updates; an offset of 0.1 s takes some 200 s
                // to steer out.
                for (after, off_s) in [(2, 0.1), (3, -0.1), (5, 0.06), (20, 0.0), (40, 0.0)] {
                    let what = format!("{servo}, {natural_ppb} ppb, {off_s} s, {after} updates");
                    let mut w = World::with_servo(off_s, good(3, 0.001), None, 0.0, servo);
                    w.natural_ppb = natural_ppb;
                    while w.c.stats.updates < after {
                        w.run_to(w.t + 1, &what);
                    }
                    let from = w.t;
                    w.silent_until = from + 4900;
                    w.run_to(from + 600, &what);
                    let set_ppm = w.clock.frequency_ppb().unwrap() / 1e3;
                    let past = -w.off_s() * f64::signum(off_s);
                    // (Of that up to 80 ppm for 600 s, 48 ms, of a crystal that
                    // three updates do not show yet.)
                    assert!(set_ppm.abs() < 100.0, "{what}: still {set_ppm} ppm");
                    assert!(past < 0.055, "{what}: {past} s past");
                    let then = w.off_s();
                    w.run_to(from + 4900, &what);
                    let ppm = (w.off_s() - then) / 4300.0 * 1e6;
                    let most = if after < 20 { 90.0 } else { 5.0 };
                    assert!(ppm.abs() < most, "{what}: {ppm} ppm in the gap");
                    // The first answer, and the polls after it.
                    let updates = w.c.stats.updates;
                    while w.c.stats.updates < updates + 2 {
                        w.run_to(w.t + 1, &what);
                    }
                    let poll_s = w.c.poll_s;
                    assert!(poll_s <= 64.0, "{what}: polls of {poll_s} s after the gap");
                    w.run_to(w.t + 1600, &what);
                    assert!(w.off_s().abs() < 0.005, "{what}: {} s", w.off_s());
                }
            }
        }
    }

    /// While a large offset is being steered out, the servers do not all
    /// answer every time: the answers kept of the silent ones are from when
    /// the clock was further off.
    #[test]
    fn a_new_answer_is_not_held_to_old_ones_from_before_the_steering() {
        for off_s in [0.12, -0.12] {
            for (alone, shift_s) in [(0, 0.0), (1, 21.0), (2, 45.0)] {
                let what = format!("{off_s} s off, server {alone} alone, {shift_s}");
                let mut w = World::shifted(off_s, good(3, 0.001), None, shift_s);
                for t in 1..=2000 {
                    if t == 40 {
                        for (i, p) in w.servers.iter_mut().enumerate() {
                            p.wrong_s = (i == alone).then_some(0.0);
                        }
                    }
                    w.second(t);
                    let off = w.off_s() / off_s;
                    assert!(
                        (-0.1..1.01).contains(&off),
                        "{what}: at {t} s {} s",
                        w.off_s()
                    );
                }
                assert!(w.off_s().abs() < 0.002, "{what}: {} s", w.off_s());
            }
        }
    }

    /// Someone else sets the clock wrong, or the machine wakes with a wrong
    /// one: that is a start again, and is stepped out, also when the servo
    /// had been started afresh in the meantime and was not to step.
    #[test]
    fn a_clock_set_wrong_after_a_gap_is_stepped_right() {
        for wrong_s in [3.0, -40.0, 5000.0] {
            for gap_s in [0, 2000] {
                let what = format!("{wrong_s} s, after a gap of {gap_s} s");
                let mut w = World::new(0.05, &[Some(0.0); 3], None);
                for t in 1..=600 {
                    w.second(t);
                }
                w.silent_until = 601 + gap_s;
                for t in 601..=600 + gap_s {
                    w.second(t);
                }
                for t in 601 + gap_s..=2000 + gap_s {
                    w.second(t);
                }
                w.clock.0.lock().unwrap().0 += (wrong_s * 1e9) as i128;
                w.c.clock_broke(at(f64::from(2000 + gap_s)).boot_s).unwrap();
                for t in 2001 + gap_s..=2200 + gap_s {
                    w.second(t);
                }
                assert!(w.off_s().abs() < 0.01, "{what}: {} s", w.off_s());
                assert!(w.c.serving.is_some(), "{what}");
            }
        }
    }

    /// A step of more than 1000 s needs servers that agree on the date, to
    /// 125 ms, not on the millisecond. What it rests on is no more than
    /// that: nothing is served by the update that stepped the clock, only by
    /// new answers that pass the ordinary rules; and the error stated then,
    /// and from then on, reaches every server that agreed.
    #[test]
    fn a_step_to_a_date_is_served_by_new_answers_and_states_the_spread() {
        // How far each is off, and what it states of itself, s.
        let near: [&[f64]; 6] = [
            &[0.0, 0.004, 0.008],
            &[0.0, 0.008, 0.016],
            &[0.0, 0.060, 0.120],
            &[0.0, 0.030, 0.060, 0.090],
            &[-0.050, -0.045, 0.045, 0.050],
            &[0.0, 0.050, 0.055, 0.110, 0.115],
        ];
        let mut sets: Vec<Vec<(f64, f64)>> =
            near.map(|s| s.iter().map(|e| (*e, 0.0)).collect()).to_vec();
        // The ones that know least are furthest off, and say so: what they
        // all allow for is small, how far they are apart is not.
        sets.push(vec![(0.0, 0.13), (0.06, 0.07), (0.12, 0.005)]);
        sets.push(vec![(0.0, 0.2), (0.0, 0.2), (0.12, 0.005)]);
        sets.push(vec![(0.12, 0.2), (0.12, 0.2), (0.0, 0.005), (0.0, 0.005)]);
        for wrong in &sets {
            for start_s in [-TEN_YEARS, -5000.0, 40_000.0] {
                for servo in ["kalman", "pi"] {
                    let what = format!("{wrong:?}, start {start_s} s, {servo}");
                    let mut servers = good(wrong.len(), 0.001);
                    for (p, e) in servers.iter_mut().zip(wrong) {
                        (p.wrong_s, p.stated_s) = (Some(e.0), e.1);
                    }
                    let mut w = World::with_servo(start_s, servers, None, 300.0, servo);
                    let (mut stepped_at, mut first) = (None, None);
                    for t in 1..=1800 {
                        w.second(t);
                        if w.c.stats.steps > 0 && stepped_at.is_none() {
                            stepped_at = Some(t);
                        }
                        let Some(stated) = w.stated_s() else { continue };
                        let at_s = stepped_at.expect(&what);
                        if first.is_none() {
                            // By an update made after the step, of answers
                            // asked for after it.
                            let by_s = w.c.last.as_ref().unwrap().1 - 1000.0;
                            assert!(by_s > f64::from(at_s), "{what}: served by the step");
                            first = Some(t);
                        }
                        for (e, _) in wrong {
                            let apart = (w.off_s() - e).abs();
                            assert!(
                                stated >= apart,
                                "{what}: at {t} s {stated} s stated, {apart} s from one of them"
                            );
                        }
                    }
                    assert!(first.is_some(), "{what}: never served");
                }
            }
        }
        // Three that agree on nothing, or two that do: no step. Nor by three
        // of seven or nine, though one or two more state so much that they
        // pass the selection with them.
        let of_7 = [0.0, 0.0, 0.0, 0.2, 9.0, 18.0, 27.0];
        let of_9 = [0.0, 0.0, 0.0, 0.15, 0.15, 9.0, 18.0, 27.0, 36.0];
        for wrong in [
            &[0.0, 0.2, 0.4][..],
            &[0.0, 3600.0, 7200.0],
            &[0.0, 0.0],
            &of_7,
            &of_9,
        ] {
            let mut servers = good(wrong.len(), 0.001);
            for (i, (p, e)) in servers.iter_mut().zip(wrong).enumerate() {
                p.wrong_s = Some(*e);
                p.stated_s = if wrong.len() > 3 && i <= wrong.len() / 2 {
                    0.4
                } else {
                    0.0
                };
            }
            let mut w = World::of(-TEN_YEARS, servers, None);
            (1..=3600).for_each(|t| w.second(t));
            assert_eq!(w.c.stats.steps, 0, "{wrong:?}");
            assert!(w.stated_s().is_none(), "{wrong:?}");
        }
    }

    /// The crystal's rate changes by tens of ppm at a poll of 1024 s: every
    /// server's next answer contradicts what it said before. That is the
    /// clock, not all of the servers: none may be lost by it, the servo may
    /// not hold them for outliers, and the new rate has to be learnt.
    #[test]
    fn a_crystal_that_jumps_is_followed() {
        let runs = std::env::var("RUNS").map_or(3, |s| s.parse().unwrap());
        for (n, base_s) in [(4, 0.0001), (4, 0.002), (4, 0.01), (3, 0.002), (1, 0.002)] {
            for ppm in [30.0, -60.0, 100.0] {
                for seed in 1..=runs {
                    let what = format!("{n} servers at {base_s} s, {ppm} ppm, seed {seed}");
                    let mut w = World::of(0.0, good(n, base_s), None);
                    w.rng = seed * 7919;
                    w.run_to(10_000, &what);
                    w.natural_ppb = ppm * 1e3;
                    for t in 10_001..=30_000 {
                        w.second(t);
                        let (off, stated) = (w.off_s().abs(), w.stated_s());
                        let stated = stated.unwrap_or_else(|| panic!("{what}: not served at {t}"));
                        // (Promised to nobody. In 5000 seeds it was 0.20 s at
                        // the most, with 100 ppm and paths of 10 ms, as the
                        // design note says; this is to see it get worse.)
                        assert!(off < 0.25, "{what}: {off} s off at {t}");
                        // (Until the servers are asked again nothing shows
                        // more than PHI; at 30 ppm what was stated is enough.)
                        if ppm == 30.0 || t > 15_000 {
                            assert!(off <= stated, "{what}: {off} s off at {t}, {stated} stated");
                        }
                        if t > 15_000 {
                            assert!(off < 0.005, "{what}: {off} s off at {t}");
                        }
                    }
                    let crystal = w.c.discipline.crystal_ppb() + ppm * 1e3;
                    assert!(crystal.abs() < 3000.0, "{what}: {crystal} ppb from it");
                }
            }
        }
    }

    /// One server's clock jitters by far more than it states, and so
    /// contradicts itself again and again; three are right.
    #[test]
    fn a_server_that_contradicts_itself_does_no_harm() {
        let runs = std::env::var("RUNS").map_or(20, |s| s.parse().unwrap());
        for base_s in [0.0001, 0.001] {
            for seed in 1..=runs {
                let what = format!("paths of {base_s} s, seed {seed}");
                let mut w = World::of(0.0, good(4, base_s), None);
                (w.rng, w.natural_ppb) = (seed * 7919, 20_000.0);
                for t in 1..=20_000 {
                    w.servers[3].wrong_s = Some((w.random() - 0.5) * 0.01);
                    w.run_to(t, &what);
                    if t > 3000 {
                        assert!(w.stated_s().is_some(), "{what}: not served at {t}");
                        assert!(w.off_s().abs() < 0.005, "{what}: {} s at {t}", w.off_s());
                    }
                }
            }
        }
    }

    /// Servers that jitter by far more than they state are not asked all the
    /// time for it, and the clock is no worse than they are.
    #[test]
    fn servers_that_jitter_are_not_asked_all_the_time() {
        for (jitter_s, most_an_hour, most_rms_s) in
            [(0.0, 10, 0.0001), (0.001, 20, 0.0005), (0.005, 40, 0.003)]
        {
            let mut w = World::of(0.0, good(4, 0.001), None);
            w.natural_ppb = 20_000.0;
            let mut squares = 0.0;
            for t in 1..=36_000 {
                for i in 0..4 {
                    w.servers[i].wrong_s = Some(2.0 * jitter_s * (w.random() - 0.5));
                }
                w.second(t);
                if t > 7200 {
                    squares += w.off_s().powi(2);
                }
            }
            let (an_hour, rms_s) = (w.asked / 4 / 10, (squares / 28_800.0f64).sqrt());
            assert!(an_hour <= most_an_hour, "{jitter_s} s: {an_hour} an hour");
            assert!(rms_s < most_rms_s, "{jitter_s} s: {rms_s} s RMS");
        }
    }

    /// The crystal's rate goes up and down by tens of ppm an hour.
    #[test]
    fn a_crystal_that_ramps_is_stated() {
        let runs = std::env::var("RUNS").map_or(5, |s| s.parse().unwrap());
        for ppm_h in [10.0, 20.0, 30.0, 60.0] {
            for seed in 1..=runs {
                let what = format!("{ppm_h} ppm/h, seed {seed}");
                let mut w = World::of(0.0, good(4, 0.0001), None);
                w.rng = seed * 7919;
                for t in 1..=43_200 {
                    let up = if t / 5400 % 2 == 0 { 1.0 } else { -1.0 };
                    w.natural_ppb += up * ppm_h / 3.6;
                    w.run_to(t, &what);
                    assert!(t < 600 || w.stated_s().is_some(), "{what}: not served");
                }
            }
        }
    }

    /// At long polls the best answer kept is hours old. Its age counts once:
    /// what is stated is what the servers' own distances come to.
    #[test]
    fn the_age_of_an_answer_counts_once() {
        let mut w = World::of(0.0, good(4, 0.007), None);
        for t in 1..=40_000 {
            w.second(t);
            let now_s = at(f64::from(t)).boot_s;
            let Some(stated) = w.stated_s().filter(|_| t > 20_000) else {
                continue;
            };
            let most =
                w.c.peers
                    .report(now_s)
                    .iter()
                    .filter(|r| r.poll > 0)
                    .fold(0.0f64, |m, r| m.max(r.root_distance_s.unwrap_or(0.0)));
            assert!(stated < most + 0.01, "at {t} s: {stated} s, they {most}");
        }
    }

    /// A card alone, a reading a second with noise in it: the servo holds the
    /// noise back, and does not take three of a sign for a new crystal. The
    /// figures are those before it could start afresh, and a little.
    #[test]
    fn a_noisy_card_is_smoothed() {
        for (noise_s, servo, most_s) in [
            (100e-9, "kalman", 0.045e-6),
            (100e-9, "pi", 0.035e-6),
            (5e-6, "kalman", 1.3e-6),
            (5e-6, "pi", 1.7e-6),
            (1e-3, "kalman", 70e-6),
        ] {
            let (mut squares, mut n) = (0.0, 0.0);
            for seed in 1..=5 {
                let mut w = World::with_servo(0.0, Vec::new(), Some(0.0), 300.0, servo);
                (w.rng, w.natural_ppb, w.gnss_noise_s) = (seed * 7919, 20_000.0, noise_s);
                for t in 1..=20_000 {
                    w.second(t);
                    if t > 3000 {
                        (squares, n) = (squares + w.off_s().powi(2), n + 1.0);
                    }
                }
            }
            let rms_s = f64::sqrt(squares / n);
            println!("{servo}, noise {noise_s} s: {rms_s:.3e} s RMS");
            assert!(
                rms_s < most_s,
                "{servo}, noise {noise_s} s: {rms_s:.3e} s RMS"
            );
        }
    }

    /// The only server's clock is set: the clock follows it, but does not
    /// take the step for a change of the crystal.
    #[test]
    fn a_lone_server_that_is_set_does_not_change_the_crystal() {
        for by_s in [0.02, -0.05, 0.1] {
            let mut w = World::of(0.0, good(1, 0.001), None);
            w.natural_ppb = 20_000.0;
            (1..=10_000).for_each(|t| w.second(t));
            w.servers[0].wrong_s = Some(by_s);
            for t in 10_001..=20_000 {
                w.second(t);
                let crystal = w.c.discipline.crystal_ppb() + 20_000.0;
                assert!(crystal.abs() < 3000.0, "{by_s} s: {crystal} ppb at {t}");
            }
            assert!((w.off_s() - by_s).abs() < 0.002, "{by_s}: {} s", w.off_s());
        }
    }

    /// The servers split into two camps of the same size, one of them wrong
    /// by the same: nobody can say which. The clock states what that may
    /// make it wrong by, does not go beyond either camp, and is right again
    /// soon after they agree.
    fn split_run(seed: u64) -> Result<(), String> {
        let mut w = World::of(0.0, Vec::new(), None);
        w.rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let half = 1 + (w.random() * 3.0) as usize;
        let sign = if w.random() < 0.5 { -1.0 } else { 1.0 };
        let lie_s = sign * 0.002 * 1e7f64.powf(w.random());
        let base_s = 0.0002 * 50.0f64.powf(w.random());
        let start_s = if w.random() < 0.3 {
            0.0
        } else {
            0.05 * 1e9f64.powf(w.random()) * if w.random() < 0.5 { -1.0 } else { 1.0 }
        };
        let from = if w.random() < 0.5 { 0 } else { 5000 };
        let servo = if w.random() < 0.3 { "pi" } else { "kalman" };
        let (natural_ppb, shift_s) = (5e4 * (2.0 * w.random() - 1.0), 1024.0 * w.random());
        let mut w = World {
            rng: w.rng,
            natural_ppb,
            ..World::with_servo(start_s, good(2 * half, base_s), None, shift_s, servo)
        };
        let what = format!(
            "seed {seed}: {half} and {half}, {lie_s:.3} s apart from {from} s on, paths {:.1} ms, {servo}, start {start_s:.3} s",
            base_s * 1e3
        );
        let heal = from + 9000 + (w.random() * 5000.0) as u32;
        // (Two servers do not set it by more than 1000 s.)
        let settable = half > 1 || start_s.abs() + lie_s.abs() < 900.0;
        for t in 1..=heal + 6000 {
            let wrong = (from..heal).contains(&t);
            for p in &mut w.servers[..half] {
                p.wrong_s = Some(if wrong { lie_s } else { 0.0 });
            }
            w.second(t);
            let off = w.off_s();
            if let Some(most) = w.stated_s()
                && off.abs() > most + base_s / 10.0
            {
                return Err(format!(
                    "{what}: at {t} s {off:.4} s off, {most:.4} s stated"
                ));
            }
            if settable && t >= heal + RIGHT_AFTER_OUTAGE_S {
                let right = w.stated_s().is_some_and(|m| m < 0.25) && off.abs() < 0.01;
                if !right {
                    let stated = w.stated_s();
                    return Err(format!(
                        "{what}: they agree from {heal} s on, at {t} s {off:.4} s off, {stated:.4?} s stated"
                    ));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn two_camps_of_servers_are_stated_and_got_over() {
        let of = |name: &str, or: u64| {
            let given = std::env::var(name).ok();
            given.and_then(|n| n.parse().ok()).unwrap_or(or)
        };
        let (n, from) = (of("RUNS", 40), of("FROM", 1));
        let bad: Vec<String> = (from..from + n)
            .filter_map(|seed| split_run(seed).err())
            .collect();
        assert!(
            bad.is_empty(),
            "{} of {n}:\n{}",
            bad.len(),
            bad[..bad.len().min(12)].join("\n")
        );
    }

    /// By when the clock is right, s after the last thing that happened to
    /// it or its sources: [`random_mishaps`].
    const RIGHT_AFTER_S: u32 = 600;
    /// And after an outage, in which nobody can say when the servers are
    /// back before they are asked: by up to the longest poll later.
    const RIGHT_AFTER_OUTAGE_S: u32 = 1024 + RIGHT_AFTER_S;

    /// The other half of the promise: the clock does get set. From any error
    /// at the start, up to years, and after gaps, wakes, someone else's
    /// settings, a card that comes, goes or comes late, and servers that go
    /// and come back: [`RIGHT_AFTER_S`] after the last of it
    /// ([`RIGHT_AFTER_OUTAGE_S`] after an outage), if a right
    /// reference is there or most of the servers that answer are right, the
    /// clock is within the error it states, that is small, and it is served.
    fn random_mishaps(seed: u64) -> Result<(), String> {
        let mut w = World::of(0.0, Vec::new(), None);
        w.rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let log = |w: &mut World, low: f64, high: f64| {
            let sign = if w.random() < 0.5 { -1.0 } else { 1.0 };
            sign * low * (high / low).powf(w.random())
        };
        // Three right ones at least, or a card: fewer may not set the clock
        // by more than 1000 s.
        let n = (w.random() * 9.0) as usize;
        // As many false ones, each in its own way, as leave three right and
        // most of them.
        let most = n.saturating_sub(3).min(n.saturating_sub(1) / 2);
        let false_ones = if w.random() < 0.5 {
            (w.random() * (most + 1) as f64) as usize
        } else {
            0
        };
        let base_s = 0.0002 * 100.0f64.powf(w.random());
        let mut servers = good(n, base_s);
        for (i, p) in servers.iter_mut().enumerate() {
            // They differ by what they state, or a little more.
            p.wrong_s = Some(0.0012 * (2.0 * w.random() - 1.0));
            if i < false_ones {
                p.wrong_s = Some(log(&mut w, 0.05, 5000.0));
            }
        }
        let card_too = n < 3 || w.random() < 0.6;
        // It comes with the servers, or late.
        let card_at = if w.random() < 0.5 {
            0
        } else {
            (w.random() * 200.0) as u32
        };
        let (enough, start_s) = (n >= 3, log(&mut w, 1e-3, TEN_YEARS));
        let servo = if w.random() < 0.3 { "pi" } else { "kalman" };
        let (natural_ppb, shift_s) = (1e5 * (2.0 * w.random() - 1.0), 1024.0 * w.random());
        let mut w = World {
            rng: w.rng,
            natural_ppb,
            ..World::with_servo(start_s, servers, None, shift_s, servo)
        };
        let mut what = format!(
            "seed {seed}: {n} servers, {false_ones} false, paths {:.1} ms, {servo}, {natural_ppb:.0} ppb, card {card_too} at {card_at} s, start {start_s:.3} s;",
            base_s * 1e3
        );
        let (mut card, mut t, mut may_take_s) = (false, 0, RIGHT_AFTER_S);
        for _ in 0..8 {
            // Nothing happens for as long as it may take, and a while.
            let last = t;
            let until = last + may_take_s + (w.random() * 4000.0) as u32;
            while t < until {
                t += 1;
                if card_too && !card && last == 0 && t >= card_at {
                    (w.gnss, card) = (Some(0.0), true);
                }
                w.second(t);
                if t < last + may_take_s || (last == 0 && card_too && t < card_at + may_take_s) {
                    continue;
                }
                let off = w.off_s();
                match w.stated_s() {
                    None => return Err(format!("{what} at {t} s: not served, {off:.3} s off")),
                    Some(most) if off.abs() > most + base_s || most > 0.25 => {
                        return Err(format!(
                            "{what} at {t} s: {:.2} ms off, {:.2} ms stated",
                            off * 1e3,
                            most * 1e3
                        ));
                    }
                    _ => {}
                }
            }
            may_take_s = RIGHT_AFTER_S;
            match (w.random() * 5.0) as u32 {
                // Someone sets the clock, or the machine wakes with it wrong.
                0 | 1 => {
                    let by_s = log(&mut w, 1e-3, 1e8);
                    what += &format!(" {t}: set {by_s:.3} s wrong;");
                    w.clock.0.lock().unwrap().0 += (by_s * 1e9) as i128;
                    if w.c.clock_broke(at(f64::from(t)).boot_s).is_err() {
                        return Err(format!("{what} not restarted"));
                    }
                }
                // The card goes, if the servers are enough, or comes back.
                2 if enough && card_too => {
                    card = !card;
                    what += &format!(" {t}: card {card};");
                    w.gnss = card.then_some(0.0);
                }
                // The network is down for a while.
                _ => {
                    let for_s = log(&mut w, 20.0, 6000.0).abs() as u32;
                    what += &format!(" {t}: down for {for_s} s;");
                    w.silent_until = t + for_s;
                    may_take_s = RIGHT_AFTER_OUTAGE_S;
                    while t < w.silent_until {
                        t += 1;
                        w.second(t);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn the_clock_gets_set_and_soon() {
        let of = |name: &str, or: u64| {
            let given = std::env::var(name).ok();
            given.and_then(|n| n.parse().ok()).unwrap_or(or)
        };
        let (n, from) = (of("RUNS", 40), of("FROM", 1));
        let bad: Vec<String> = (from..from + n)
            .filter_map(|seed| random_mishaps(seed).err())
            .collect();
        assert!(
            bad.is_empty(),
            "{} of {n}:\n{}",
            bad.len(),
            bad[..bad.len().min(12)].join("\n")
        );
    }

    /// Twelve hours of a few servers, one of which lies, where answers are
    /// lost: the liar is often the only one with enough of them. What the
    /// true error was past the error stated by, at the most, s.
    fn lossy_run(seed: u64) -> Result<(), String> {
        let mut w = World::of(0.0, Vec::new(), None);
        w.rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let right = 2 + (w.random() * 1.5) as usize;
        let lie_s = 0.03 * 33.0f64.powf(w.random()) * if w.random() < 0.5 { -1.0 } else { 1.0 };
        let base_s = 0.0002 * 100.0f64.powf(w.random());
        let mut servers = good(right + 1, base_s);
        let liar = (w.random() * servers.len() as f64) as usize;
        servers[liar].wrong_s = Some(lie_s);
        let loss = 0.6 * w.random().sqrt();
        let natural_ppb = 5e4 * (2.0 * w.random() - 1.0);
        let start_s = 0.05 * (2.0 * w.random() - 1.0);
        let shift_s = 1024.0 * w.random();
        // Its lie may grow, and either servo may be the one misled. (LIE_PPM
        // for more than 20 ppm.)
        let most_ppm = std::env::var("LIE_PPM").ok();
        let most_ppm: f64 = most_ppm.and_then(|p| p.parse().ok()).unwrap_or(20.0);
        let lie_drift = if w.random() < 0.4 {
            most_ppm * 1e-6 * (2.0 * w.random() - 1.0)
        } else {
            0.0
        };
        let servo = if w.random() < 0.3 { "pi" } else { "kalman" };
        let mut w = World {
            rng: w.rng,
            natural_ppb,
            loss,
            ..World::with_servo(start_s, servers, None, shift_s, servo)
        };
        // The unevenness of the paths, which is in every right answer.
        let theirs = base_s / 10.0;
        for t in 1..=43_200 {
            if let Some(e) = &mut w.servers[liar].wrong_s {
                *e += lie_drift;
            }
            w.second(t);
            if let Some(most) = w.stated_s() {
                let off = w.off_s().abs();
                if off > most + theirs {
                    return Err(format!(
                        "seed {seed}: {right} right, number {liar} {:.1} ms wrong, paths {:.1} ms, lie grows {:.0} ppm, {servo}, lost {loss:.2}, {natural_ppb:.0} ppb: at {t} s {:.2} ms off, {:.2} ms stated",
                        lie_s * 1e3,
                        base_s * 1e3,
                        lie_drift * 1e6,
                        off * 1e3,
                        most * 1e3
                    ));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn a_liar_where_answers_are_lost_is_in_the_error_stated() {
        let of = |name: &str, or: u64| {
            let given = std::env::var(name).ok();
            given.and_then(|n| n.parse().ok()).unwrap_or(or)
        };
        let (n, from) = (of("RUNS", 20), of("FROM", 1));
        let bad: Vec<String> = (from..from + n)
            .filter_map(|seed| lossy_run(seed).err())
            .collect();
        assert!(
            bad.is_empty(),
            "{} of {n}:\n{}",
            bad.len(),
            bad[..bad.len().min(12)].join("\n")
        );
    }

    const TEN_YEARS: f64 = 10.0 * 365.25 * 86_400.0;

    /// The review's case: the clock right, three good servers, and a
    /// receiver ten years ahead.
    #[test]
    fn a_receiver_ten_years_ahead_does_not_set_the_clock_past_the_servers() {
        let good = [Some(0.0); 3];
        let mut w = World::new(0.0, &good, Some(TEN_YEARS));
        for t in 1..=300 {
            w.second(t);
            assert!(w.off_s().abs() < 1.0, "at {t} s: {} s", w.off_s());
        }
        assert!(w.c.serving.is_some(), "{:?}", w.c.last_miss);
    }

    #[test]
    fn a_receiver_sets_the_clock_alone_when_no_server_answers() {
        // None configured: at once.
        let mut w = World::new(-TEN_YEARS, &[], Some(0.0));
        for t in 1..=5 {
            w.second(t);
        }
        assert!(w.off_s().abs() < 0.001, "{} s", w.off_s());
        // Silent ones are waited for, for the time stated and no longer.
        let mut w = World::new(-TEN_YEARS, &[None; 3], Some(0.0));
        for t in 1..=(SERVERS_FIRST_S as u32 - 1) {
            w.second(t);
        }
        assert_eq!(w.c.stats.steps, 0);
        assert!(matches!(w.c.last_miss, Some(NoUpdate::Held(_))));
        for t in SERVERS_FIRST_S as u32..=SERVERS_FIRST_S as u32 + 5 {
            w.second(t);
        }
        assert!(w.off_s().abs() < 0.001, "{} s", w.off_s());
        // Servers that agree with it: once their burst is in.
        let mut w = World::new(-TEN_YEARS, &[Some(0.0); 3], Some(0.0));
        for t in 1..=25 {
            w.second(t);
        }
        assert!(w.off_s().abs() < 0.001, "{} s", w.off_s());
    }

    /// The network comes up after the receiver has set the clock wrong.
    #[test]
    fn a_step_by_a_receiver_the_servers_contradict_is_undone() {
        for wrong_s in [TEN_YEARS, 500.0, -400.0] {
            let mut w = World::new(0.0, &[None; 3], Some(wrong_s));
            for t in 1..=200 {
                w.second(t);
            }
            assert!((w.off_s() - wrong_s).abs() < 1.0, "{} s", w.off_s());
            w.servers = vec![peer(Some(0.0)); 3];
            for t in 201..=1200 {
                w.second(t);
            }
            assert!(w.off_s().abs() < 0.001, "{wrong_s}: {} s", w.off_s());
            assert_eq!(w.c.stats.steps, 2, "there and back");
            assert!(w.c.serving.is_some());
        }
    }

    /// Two servers may undo what the receiver did, not set another date.
    #[test]
    fn two_servers_undo_a_step_and_no_more() {
        let mut w = World::new(0.0, &[None; 2], Some(TEN_YEARS));
        for t in 1..=200 {
            w.second(t);
        }
        w.servers = vec![peer(Some(2.0 * TEN_YEARS)); 2];
        for t in 201..=1200 {
            w.second(t);
        }
        assert!((w.off_s() - TEN_YEARS).abs() < 1.0, "{} s", w.off_s());
        w.servers = vec![peer(Some(0.0)); 2];
        for t in 1201..=4000 {
            w.second(t);
        }
        assert!(w.off_s().abs() < 0.001, "{} s", w.off_s());
    }

    #[test]
    fn when_a_grant_ends_the_servers_are_asked_at_once() {
        let mut w = World::new(0.0, &[Some(0.0); 3], Some(0.0));
        for t in 1..=20_000 {
            w.second(t);
        }
        let long = w.c.peers.report(21_000.0).iter().map(|r| r.poll).max();
        assert_eq!(long, Some(8), "while the receiver leads");
        // (The burst.)
        assert!(w.lost <= 16, "{} s, at the start only", w.lost);
        w.lost = 0;
        w.gnss = None;
        w.c.grant(GNSS, 0.0, at(20_000.5), at(20_000.5)).unwrap();
        for t in 20_001..=21_100 {
            w.second(t);
        }
        assert!(w.lost <= 20, "not synchronised for {} s", w.lost);
    }

    /// A virtual clock that keeps what it is told of its errors.
    struct Told(
        VirtualClock,
        std::sync::Arc<std::sync::Mutex<Vec<Option<ClockErrors>>>>,
    );

    impl SteeredClock for Told {
        fn unix_ns(&self) -> i128 {
            self.0.unix_ns()
        }
        fn at_system(&self, ns: i128) -> i128 {
            self.0.at_system(ns)
        }
        fn step_ns(&mut self, by_ns: i64) -> io::Result<()> {
            self.0.step_ns(by_ns)
        }
        fn set_frequency_ppb(&mut self, ppb: f64) -> io::Result<()> {
            self.0.set_frequency_ppb(ppb)
        }
        fn frequency_ppb(&self) -> io::Result<f64> {
            self.0.frequency_ppb()
        }
        fn set_leap(&mut self, leap: Leap) -> io::Result<()> {
            self.0.set_leap(leap)
        }
        fn set_errors(&mut self, errors: Option<ClockErrors>) -> io::Result<()> {
            self.1.lock().unwrap().push(errors);
            Ok(())
        }
    }

    #[test]
    fn the_kernel_hears_the_errors_while_synchronised_and_no_longer() {
        let told = std::sync::Arc::default();
        let clock = Told(VirtualClock::new(0.0), std::sync::Arc::clone(&told));
        let cfg = core().cfg.clone();
        let mut c = ClientCore::new(cfg, Box::new(clock), &[], -20, at(0.0)).unwrap();
        c.state_errors(true, 1000.0).unwrap();
        assert_eq!(told.lock().unwrap().pop(), Some(None), "nothing to go by");
        assert!(served(&mut c));
        c.state_errors(true, 1008.0).unwrap();
        let first = told.lock().unwrap().pop().unwrap().unwrap();
        assert!(first.estimated_ns > 0.0 && first.max_ns >= 1e3 * 0.1);
        c.state_errors(true, 1108.0).unwrap();
        let later = told.lock().unwrap().pop().unwrap().unwrap();
        assert!((later.max_ns - first.max_ns - c.rate * 1e11).abs() < 1.0);
        assert!(c.rate >= PHI);
        c.state_errors(false, 1108.0).unwrap();
        assert_eq!(told.lock().unwrap().pop(), Some(None));
        c.leave().unwrap();
        assert_eq!(told.lock().unwrap().pop(), Some(None));
    }

    /// The device's reading against the clock steered, here one that is
    /// `ahead_s` of the system clock.
    fn device(ahead_s: f64, leaps: &str, taken: Taken) -> Result<f64, String> {
        let cfg = Config::parse(
            "[client]\n[[refclock]]\nreference_id = \"GNSS\"\nphc = \"/dev/none\"\nerror_s = 1e-6\ngated = false\n",
        )
        .unwrap();
        let clock = Box::new(VirtualClock::new(ahead_s));
        let mut c = ClientCore::new(cfg.client.unwrap(), clock, &[], -20, at(0.0)).unwrap();
        c.leaps = LeapTable::parse(leaps);
        c.device_sample(GNSS, taken, 1e-6, at(1.0), at(1.0))?;
        let r = c.peers.report(1001.0);
        assert!(r[0].root_distance_s.unwrap() > 1e-6, "its stated error");
        Ok(r[0].offset_s.unwrap())
    }

    #[test]
    fn a_card_s_clock_on_tai_is_read_through_the_leap_second_table() {
        // 37 s from 2017 on, 38 from 2026-12-31 on (made up), expires in
        // mid 2027.
        let table = "#@ 4023129600\n3692217600 37\n4007750400 38\n";
        let s = 1_000_000_000i64;
        let sys = crate::clocks::read().unwrap();
        let sys_ns = sys.wall_minus_boot_ns + (sys.boot_s * 1e9) as i64;
        let card = |ref_ns, tai| Taken::Time {
            sys_ns,
            ref_ns,
            tai,
            window_ns: 1_000,
        };
        let near = |got: f64, want: f64| assert!((got - want).abs() < 1e-4, "{got} {want}");
        // The system clock 3 ms behind the card; and one steered besides,
        // that is 20 ms ahead of the system clock.
        let leap = if sys_ns / s >= 1_798_761_600 { 38 } else { 37 };
        let r = sys_ns + 3_000_000;
        near(device(0.0, table, card(r + leap * s, true)).unwrap(), 0.003);
        near(
            device(0.02, table, card(r + leap * s, true)).unwrap(),
            -0.017,
        );
        near(device(0.0, table, card(r, false)).unwrap(), 0.003);
        // No table, one that has expired, and a card years ahead of it.
        assert!(device(0.0, "", card(r + leap * s, true)).is_err());
        let old = "#@ 3900000000\n3692217600 37\n";
        assert!(device(0.0, old, card(r + leap * s, true)).is_err());
        assert!(device(0.0, table, card(r + 315_576_000 * s, true)).is_err());
        // Within seconds of the leap itself.
        let edge = (1_798_761_600 + 37) * s;
        assert!(device(0.0, table, card(edge + 2 * s, true)).is_err());
    }

    #[test]
    fn the_leap_second_table_s_end_is_said_sixty_days_before() {
        let table = LeapTable::parse("#@ 4023129600\n3692217600 37\n").unwrap();
        let end = 1_814_140_800; // 2027-06-28
        let path = Path::new("/x/leap-seconds.list");
        let at = |days: i64| leap_note(Some(&table), path, true, end - days * 86_400);
        assert_eq!(at(61), None);
        let soon = at(60).unwrap();
        for part in [
            "expires on 2027-06-28",
            "in 60 days",
            "gives no time",
            "tzdata",
        ] {
            assert!(soon.contains(part), "{part}: {soon}");
        }
        assert!(at(0).unwrap().contains("expired on 2027-06-28"));
        assert!(
            leap_note(None, path, true, end)
                .unwrap()
                .contains("no leap-second table")
        );
        // Without a card on TAI it costs less, and says so.
        let servers = leap_note(Some(&table), path, false, end).unwrap();
        assert!(servers.contains("known only from the sources"), "{servers}");
    }

    #[test]
    fn a_pulse_gives_the_phase_of_the_second_of_the_clock_steered() {
        let s = 1_000_000_000i64;
        let sys = crate::clocks::read().unwrap();
        let now = sys.wall_minus_boot_ns + (sys.boot_s * 1e9) as i64;
        let second = now.div_euclid(s) * s;
        for (late_ns, ahead_s, want) in [
            (2_000_000, 0.0, -0.002),
            (-2_000_000, 0.0, 0.002),
            (2_000_000, 0.01, -0.012),
            (400_000_000, 0.0, -0.4),
            (600_000_000, 0.0, 0.4),
        ] {
            let sys_ns = second + late_ns;
            let got = device(ahead_s, "", Taken::Pulse { sys_ns }).unwrap();
            assert!((got - want).abs() < 1e-4, "{late_ns} {ahead_s}: {got}");
        }
    }

    /// The system clock seconds off at the start: until it has been set,
    /// nothing is served, and so nothing is said to the kernel.
    #[test]
    fn a_clock_about_to_be_stepped_is_not_served() {
        for off_s in [3.6, -0.5, 0.2] {
            let mut w = World::new(off_s, &[], Some(0.0));
            for t in 1..=10 {
                w.second(t);
                assert!(
                    w.c.serving.is_none() || w.off_s().abs() < 0.001,
                    "{off_s}: served at {t} s, {} s off",
                    w.off_s()
                );
            }
            assert!(w.c.serving.is_some() && w.c.stats.steps == 1);
        }
        // One that is right is served once its filter knows it to a second.
        let mut w = World::new(0.001, &[], Some(0.0));
        for t in 1..=6 {
            w.second(t);
        }
        assert!(w.c.serving.is_some());
    }

    #[test]
    fn a_large_step_is_loud_in_the_log() {
        // From 1970-01-01 00:01:00 to 2026-12-22 12:00:00.
        let after = 1_797_940_800;
        let l = step_line((after - 60) * 1_000_000_000, after, "reference clock GNSS");
        for part in [
            "*** THE CLOCK WAS SET",
            "+1797940740.000 s",
            "(20809.5 days)",
            "from 1970-01-01 00:01:00 UTC to 2026-12-22 12:00:00 UTC",
            "by reference clock GNSS",
        ] {
            assert!(l.contains(part), "{part}: {l}");
        }
        let small = step_line(-300_000_000, after, "192.0.2.1:123");
        assert!(
            small.contains("-0.300000 s") && !small.contains("***"),
            "{small}"
        );
    }
}
