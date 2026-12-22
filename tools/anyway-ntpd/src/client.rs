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
//! the root dispersion growing at PHI from the update, and a lease of
//! three polls, so a client that stops getting answers stops serving
//! (LI 3, stratum 0, INIT) rather than serve a guess.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

use anyway_ntp::packet::{Leap, Packet};
use anyway_ntp::peers::{Peers, PeersConfig};
use anyway_ntp::server::ServerState;
use anyway_ntp::service::Offer;
use anyway_ntp::source::Received;
use anyway_ntp::system::{NoUpdate, SystemConfig, Update, effective_leap, reference_id_of};
use anyway_ntp::time::{Timestamp, log2_seconds};
use anyway_ntp::{PHI, PORT};

use crate::config::{ClientConfig, Steer};
use crate::discipline::{Applied, Discipline, SteeredClock};
use crate::socket::StampedSocket;

/// How long an answer is waited for, s.
pub const ANSWER_TIMEOUT_S: f64 = 2.0;
/// How often a name that did not resolve is tried again, s.
pub const RETRY_RESOLVE_S: f64 = 60.0;
/// Steps to before this time are refused (RFC 8633 section 5.2: not
/// before the daemon was built): 2026-12-01 00:00:00 UTC.
pub const NOT_BEFORE_UNIX_S: i64 = 1_796_083_200;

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
    started: bool,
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

fn resolve(name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    Ok((name, port).to_socket_addrs()?.collect())
}

impl ClientCore {
    /// The client for `cfg`, steering `clock`, at `now_s`; `own` are the
    /// addresses this machine serves on.
    pub fn new(
        cfg: ClientConfig,
        clock: Box<dyn SteeredClock>,
        own: &[IpAddr],
        precision: i8,
        now_s: f64,
    ) -> Result<Self, String> {
        let mut peers = Peers::new(
            PeersConfig {
                source: cfg.source,
                system: SystemConfig {
                    min_candidates: cfg.min_sources,
                    ..SystemConfig::default()
                },
                pool_port: PORT,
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
        Ok(ClientCore {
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
            started: false,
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
            match resolve(&host, port) {
                Ok(addrs) if !addrs.is_empty() => {
                    // One source per configured server: its first address.
                    self.peers.add_server(addrs[0], now_s);
                }
                _ => still.push((name, now_s + RETRY_RESOLVE_S)),
            }
        }
        self.pending_names = still;
        for (pool, name) in self.peers.pools_to_resolve(now_s) {
            let addrs: Vec<IpAddr> = resolve(&name, PORT)
                .map(|v| v.into_iter().map(|a| a.ip()).collect())
                .unwrap_or_default();
            self.peers.resolved(pool, &addrs, now_s);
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

    fn receive(&mut self, now_s: f64) -> bool {
        let mut got_sample = false;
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
                    Received::Sample(_) => {
                        got_sample = true;
                        done = true;
                        break;
                    }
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
        got_sample
    }

    /// One pass at `now_s`: names, requests, answers, an update. Returns
    /// the offer to serve when the system clock is steered.
    pub fn pass(&mut self, now_s: f64) -> Option<Result<Offer, ()>> {
        self.resolve_names(now_s);
        self.send_due(now_s);
        let got = self.receive(now_s);
        if got { self.update(now_s) } else { None }
    }

    /// A reference clock sample came in (control socket): update now.
    pub fn refclock_sample(
        &mut self,
        reference_id: anyway_ntp::packet::ReferenceId,
        offset_s: f64,
        error_s: f64,
        leap: Leap,
        now_s: f64,
    ) -> Result<Option<Result<Offer, ()>>, String> {
        let id = self
            .peers
            .refclock_id(reference_id)
            .ok_or_else(|| format!("no refclock {reference_id}"))?;
        if !(offset_s.is_finite() && error_s.is_finite() && error_s >= 0.0) {
            return Err("offset_s and error_s: finite, error_s not negative".into());
        }
        self.peers
            .refclock_sample(id, offset_s, error_s, leap, now_s);
        Ok(self.update(now_s))
    }

    /// Grants a gated reference clock for `for_s` from `now_s` (0 revokes).
    pub fn grant(
        &mut self,
        reference_id: anyway_ntp::packet::ReferenceId,
        for_s: f64,
        now_s: f64,
    ) -> Result<(), String> {
        let id = self
            .peers
            .refclock_id(reference_id)
            .ok_or_else(|| format!("no refclock {reference_id}"))?;
        if !(for_s.is_finite() && (0.0..=3600.0).contains(&for_s)) {
            return Err(format!("for_s {for_s}: 0 to 3600"));
        }
        self.peers.grant(id, (for_s > 0.0).then_some(now_s + for_s));
        Ok(())
    }

    fn update(&mut self, now_s: f64) -> Option<Result<Offer, ()>> {
        let allow_panic = !self.started && self.cfg.first_step_any;
        let u = match self.peers.update(now_s, allow_panic) {
            Ok(u) => u,
            Err(e) => {
                self.last_miss = Some(e);
                // Stale is no failure: the system peer had nothing new.
                if e != NoUpdate::Stale {
                    let _ = self.discipline.failed(now_s, self.clock.as_mut());
                }
                return None;
            }
        };
        self.stats.updates += 1;
        let unix_s = (self.clock.unix_ns() / 1_000_000_000) as i64;
        // Never step to before the build date.
        if let Some(o) = u.steer_offset_s
            && (unix_s as f64 + o) < NOT_BEFORE_UNIX_S as f64
        {
            self.stats.refused_steps += 1;
            return None;
        }
        let leap = effective_leap(u.leap, unix_s);
        let poll_s = self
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
        let applied = match self.discipline.apply(&u, poll_s, leap, self.clock.as_mut()) {
            Ok(a) => a,
            Err(_) => return Some(Err(())),
        };
        self.started = true;
        if applied.step_ns.is_some() {
            self.stats.steps += 1;
            self.peers.after_step();
        }
        let offer = (self.cfg.steer == Steer::System).then(|| {
            let state = ServerState {
                leap,
                stratum: u.stratum,
                precision: -20,
                root_delay_s: u.root_delay_s,
                root_dispersion_s: u.root_dispersion_s,
                reference_id: u.reference_id,
                reference_time: self.clock.now(),
            };
            Ok(Offer {
                state,
                as_of_s: now_s,
                dispersion_rate: PHI,
                valid_for_s: (3.0 * poll_s).clamp(16.0, anyway_ntp::service::MAX_OFFER_S),
            })
        });
        self.last = Some((u, now_s, applied));
        offer
    }
}
