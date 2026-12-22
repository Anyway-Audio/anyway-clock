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
use std::sync::mpsc;
use std::time::Duration;

use anyway_ntp::leap::{effective_leap, near_month_end};
use anyway_ntp::packet::{Leap, Packet};
use anyway_ntp::peers::{Peers, PeersConfig};
use anyway_ntp::server::ServerState;
use anyway_ntp::service::{ClockReading, MAX_OFFER_S, Offer};
use anyway_ntp::source::Received;
use anyway_ntp::system::{NoUpdate, SystemConfig, Update, reference_id_of};
use anyway_ntp::time::{Timestamp, log2_seconds};
use anyway_ntp::{PHI, PORT};

use crate::config::{ClientConfig, Steer};
use crate::discipline::{Applied, Discipline, SteeredClock};
use crate::socket::StampedSocket;

/// How long an answer is waited for, s.
pub const ANSWER_TIMEOUT_S: f64 = anyway_ntp::source::ANSWER_WAIT_S;
/// How often a name that did not resolve is tried again, s.
pub const RETRY_RESOLVE_S: f64 = 60.0;
/// Steps to before this time are refused (RFC 8633 section 5.2: not
/// before the daemon was built): 2026-12-01 00:00:00 UTC.
pub const NOT_BEFORE_UNIX_S: i64 = 1_796_083_200;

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
}

/// Names being looked up: each on a thread of its own, since a lookup may
/// block for many seconds.
struct Lookups {
    tx: mpsc::Sender<(Lookup, Vec<SocketAddr>)>,
    rx: mpsc::Receiver<(Lookup, Vec<SocketAddr>)>,
    /// Pools being looked up.
    pools: Vec<usize>,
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
    /// When this client last stepped its clock.
    stepped_s: f64,
    /// When each reference clock's last sample was read, by its id.
    last_sample_s: HashMap<usize, f64>,
    /// When the last grant taken was made, by the reference clock's id.
    last_grant_s: HashMap<usize, f64>,
}

impl Serving {
    fn offer(&self, now: &ClockReading) -> Offer {
        let mut state = self.state;
        state.root_dispersion_s += PHI * (now.boot_s - self.made.boot_s).max(0.0);
        Offer {
            state,
            made: *now,
            dispersion_rate: PHI,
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
        peers.set_own_reference_ids(
            own.iter()
                .filter(|a| !a.is_unspecified())
                .map(|a| reference_id_of(*a))
                .collect(),
        );
        for p in &cfg.pools {
            peers.add_pool(p, cfg.pool_sources);
        }
        for r in &cfg.refclocks {
            peers.add_refclock(*r);
        }
        let freq = clock.frequency_ppb().unwrap_or(0.0);
        let discipline = Discipline::new(cfg.servo, log2_seconds(cfg.source.minpoll), freq);
        let poll_s = log2_seconds(cfg.source.minpoll);
        Ok(ClientCore {
            lookups: Lookups::new(),
            seen: now,
            next_miss_s: None,
            poll_s,
            serving: None,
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
            last_miss: None,
            stats: ClientStats::default(),
        })
    }

    /// Which clock it steers.
    pub fn steer(&self) -> Steer {
        self.cfg.steer
    }

    /// The discipline's status.
    pub fn discipline(&self) -> anyway_clock_discipline::sys::SysStatus {
        self.discipline.status()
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
                Lookup::Server(name) => match addrs.first() {
                    Some(a) => {
                        self.peers.add_server(*a, now_s);
                    }
                    None => self.pending_names.push((name, now_s + RETRY_RESOLVE_S)),
                },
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
            let Ok(nonce) = getrandom::u64() else {
                self.nonce_errors += 1;
                continue;
            };
            let nonce = Timestamp::from_bits(nonce.max(1));
            let socket = match StampedSocket::bind(any, Duration::from_millis(1)) {
                Ok(s) => s,
                Err(_) => {
                    self.stats.send_errors += 1;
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
                    });
                }
                Err(_) => self.stats.send_errors += 1,
            }
        }
    }

    fn receive(&mut self, now_s: f64) {
        let mut buf = [0u8; 1024];
        let mut keep = Vec::new();
        for o in std::mem::take(&mut self.outstanding) {
            let mut done = false;
            while let Ok(Some(r)) = o.socket.recv(&mut buf) {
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
            if now_s > o.deadline_s {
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
            self.clock_broke(now_s);
            self.seen = now;
            return (self.cfg.steer == Steer::System).then_some(Serve::Withdraw);
        }
        self.seen = now;
        self.resolve_names(now_s);
        self.send_due(now_s);
        self.receive(now_s);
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

    /// Someone else stepped the system clock, or the machine slept.
    fn clock_broke(&mut self, now_s: f64) {
        self.stats.breaks += 1;
        self.outstanding.clear();
        self.peers.after_step(now_s);
        self.peers.revoke_all();
        self.discipline.restart();
        self.next_miss_s = None;
        self.serving = None;
        self.last = None;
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
        reference_id: anyway_ntp::packet::ReferenceId,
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
        self.peers
            .refclock_sample(id, offset_s, error_s, leap, made.boot_s);
        Ok(self.update(now))
    }

    /// Grants a gated reference clock for `for_s` from `made` (0 revokes).
    pub fn grant(
        &mut self,
        reference_id: anyway_ntp::packet::ReferenceId,
        for_s: f64,
        made: ClockReading,
        now: ClockReading,
    ) -> Result<(), String> {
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
        Ok(())
    }

    fn update(&mut self, now: ClockReading) -> Option<Serve> {
        let now_s = now.boot_s;
        let unix_s = (self.clock.unix_ns() / 1_000_000_000) as i64;
        if near_month_end(unix_s, LEAP_MARGIN_S) {
            return None;
        }
        // Until the first decision, not the first reading: the servo steps
        // on its second.
        let allow_panic = !self.discipline.decided() && self.cfg.first_step_any;
        let u = match self.peers.update(now_s, allow_panic) {
            Ok(u) => u,
            Err(e) => {
                self.last_miss = Some(e);
                return None;
            }
        };
        self.stats.updates += 1;
        // Never step to before the build date.
        if let Some(o) = u.steer_offset_s
            && (unix_s as f64 + o) < NOT_BEFORE_UNIX_S as f64
        {
            self.stats.refused_steps += 1;
            return None;
        }
        let leap = effective_leap(u.leap, unix_s);
        self.poll_s = self
            .peers
            .report(now_s)
            .iter()
            .find(|r| r.id == u.system_peer)
            .map(|r| {
                if r.poll == 0 {
                    1.0
                } else {
                    log2_seconds(r.poll)
                }
            })
            .unwrap_or_else(|| log2_seconds(self.cfg.source.minpoll));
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
        if u.steer_offset_s.is_some() {
            self.next_miss_s = Some(now_s + self.poll_s + ANSWER_TIMEOUT_S);
        }
        let mut made = now;
        if applied.step_ns.is_some() {
            self.stats.steps += 1;
            self.stepped_s = now_s;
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
        self.last = Some((u, now_s, applied));
        if self.cfg.steer != Steer::System {
            return None;
        }
        let serving = Serving {
            state,
            made,
            until_s: made.boot_s + (3.0 * self.poll_s).max(16.0),
            offered_s: made.boot_s,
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

    const GNSS: ReferenceId = ReferenceId(*b"GNSS");

    /// Readings of made-up clocks, `s` after a fixed start.
    fn at(s: f64) -> ClockReading {
        ClockReading {
            boot_s: 1000.0 + s,
            wall_minus_boot_ns: 1_797_900_000_000_000_000,
            suspended_ns: 0,
            spread_ns: 100,
        }
    }

    /// A client that thinks it steers the system clock; it steers a
    /// virtual one.
    fn core() -> ClientCore {
        let cfg = Config::parse(
            "[client]\nsteer = \"system\"\n[[refclock]]\nreference_id = \"GNSS\"\ninterval_s = 1\n",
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
        assert_eq!(c.discipline().state.name(), "holdover");
        assert_eq!(withdrawn_at, Some(24), "16 s after the last update");
    }

    #[test]
    fn a_state_is_offered_again_inside_its_lease_with_its_dispersion_grown() {
        let mut c = core();
        assert!(served(&mut c));
        let s = c.serving.as_mut().unwrap();
        s.until_s = s.made.boot_s + 3072.0;
        let first = s.state.root_dispersion_s;
        c.next_miss_s = None;
        let (mut last, mut n) = (8.0, 0);
        for k in 9..3000 {
            if let Some(Serve::Offer(o)) = c.pass(at(f64::from(k))) {
                assert!(o.check().is_ok());
                assert!(f64::from(k) - last <= 31.0);
                let grown = PHI * (f64::from(k) - 8.0);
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
}
