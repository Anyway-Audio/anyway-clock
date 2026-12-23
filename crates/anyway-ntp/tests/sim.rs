// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The client in simulation: [`Peers`] polling simulated servers over a
//! simulated network, in simulated time (no sockets, no clock touched).
//! The local clock here runs free; the closed loop through the shared
//! discipline is `anyway-ntpd`'s simulation.
//!
//! Each server's answer is built by this crate's own server code
//! (`server::reply`) at the server's clock, so the client's checks see
//! real packets.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use anyway_ntp::packet::{Leap, ReferenceId};
use anyway_ntp::peers::{LargeStep, Origin, Peers, PeersConfig, Role};
use anyway_ntp::refclock::{RefclockConfig, RefclockKind};
use anyway_ntp::server::{ServerState, kiss, reply};
use anyway_ntp::source::ANSWER_WAIT_S;
use anyway_ntp::time::{Interval, Timestamp};

const T0: u64 = 0xEC00_0000_0000_0000;

/// A small deterministic random source (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn uniform(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn exp(&mut self, mean: f64) -> f64 {
        -mean * (1.0 - self.uniform()).ln()
    }
}

#[derive(Clone, Copy)]
struct SimServer {
    /// Its clock less true time, s.
    bias_s: f64,
    /// One-way base delay, s, each way.
    base_s: f64,
    /// Extra delay one way (asymmetry), s.
    asym_s: f64,
    /// Mean exponential delay variation each way, s.
    pdv_s: f64,
    /// Share of exchanges lost.
    loss: f64,
    /// Answers with this kiss code instead.
    kiss: Option<&'static str>,
    stratum: u8,
}

impl SimServer {
    fn good(bias_s: f64) -> Self {
        SimServer {
            bias_s,
            base_s: 0.0002,
            asym_s: 0.0,
            pdv_s: 0.00005,
            loss: 0.0,
            kiss: None,
            stratum: 1,
        }
    }
}

struct World {
    rng: Rng,
    /// Local clock: offset at t = 0 and frequency error (local less true).
    local_offset_s: f64,
    local_freq: f64,
}

impl World {
    fn local(&self, t: f64) -> f64 {
        t + self.local_offset_s + self.local_freq * t
    }
    /// The true offset NTP should see: server time less local time, for a
    /// server with no bias.
    fn true_theta(&self, t: f64) -> f64 {
        -(self.local_offset_s + self.local_freq * t)
    }
}

fn ts(s: f64) -> Timestamp {
    Timestamp::from_bits(T0).add(Interval::from_seconds(s))
}

fn state(st: u8, at: f64) -> ServerState {
    ServerState {
        leap: Leap::None,
        stratum: st,
        precision: -20,
        root_delay_s: 0.0,
        root_dispersion_s: 0.0001,
        reference_id: ReferenceId::from_ascii("GNSS").unwrap(),
        reference_time: ts(at - 1.0),
    }
}

/// Runs `peers` against `servers` (one per id, in order) for `duration_s`,
/// calling `each` after every update with the time and the update.
fn run(
    peers: &mut Peers,
    servers: &dyn Fn(usize) -> SimServer,
    world: &mut World,
    duration_s: f64,
    mut each: impl FnMut(f64, &anyway_ntp::system::Update, &Peers),
) {
    let mut t = 0.0;
    let mut nonce = 1u64;
    while t < duration_s {
        let mut last = t;
        for (id, _) in peers.due(t) {
            let s = servers(id);
            nonce += 1;
            let Some(req) = peers.poll(
                id,
                t,
                Timestamp::from_bits(nonce * 0x9E37_79B9),
                ts(world.local(t)),
            ) else {
                continue;
            };
            if world.rng.uniform() < s.loss {
                continue;
            }
            let down = s.base_s + s.asym_s + world.rng.exp(s.pdv_s);
            let up = s.base_s + world.rng.exp(s.pdv_s);
            let at_server = t + down;
            let answer = match s.kiss {
                Some(code) => kiss(&req, ReferenceId::from_ascii(code).unwrap()).unwrap(),
                None => {
                    let rx = ts(at_server + s.bias_s);
                    let tx = ts(at_server + 0.00001 + s.bias_s);
                    reply(&req, rx, &state(s.stratum, at_server), tx).unwrap()
                }
            };
            let back = at_server + 0.00001 + up;
            peers.receive(id, &answer, ts(world.local(back)), back);
            last = last.max(back);
        }
        // The round's answers are in, or the last wait for one is over.
        if !peers.ready(last) {
            last += ANSWER_WAIT_S;
        }
        if peers.ready(last)
            && let Ok(u) = peers.update(last, LargeStep::Refuse)
        {
            each(last, &u, peers);
        }
        t = peers.next_due_s().unwrap_or(t + 1.0).max(t + 0.001);
    }
}

fn addr(i: u8) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, i)), 123)
}

#[test]
fn four_good_servers_track_the_offset_and_never_overstate_their_accuracy() {
    let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
    for i in 0..4 {
        peers.add_server(addr(i + 1), 0.0);
    }
    let mut world = World {
        rng: Rng(7),
        local_offset_s: 0.020,
        local_freq: 10e-6,
    };
    let mut updates = 0;
    let mut worst = 0.0f64;
    run(
        &mut peers,
        &|_| SimServer::good(0.0),
        &mut world,
        6.0 * 3600.0,
        |t, u, _| {
            updates += 1;
            let err = u.offset_s - world_theta(t);
            // The truth lies inside the stated root distance, always.
            assert!(
                err.abs() <= u.root_distance_s(),
                "t {t}: error {err} past {}",
                u.root_distance_s()
            );
            if t > 600.0 {
                worst = worst.max(err.abs());
            }
            assert_eq!(u.stratum, 2);
            assert!(u.falsetickers.is_empty());
        },
    );
    fn world_theta(t: f64) -> f64 {
        -(0.020 + 10e-6 * t)
    }
    assert!(updates > 100, "{updates}");
    // The frequency error moves the offset by 10 µs/s; the least-delay
    // sample can be up to eight polls old, so allow 8 × 64 s × 10 µs/s.
    assert!(worst < 0.006, "worst {worst}");
}

#[test]
fn a_falseticker_is_cast_off_and_never_system_peer() {
    let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
    for i in 0..4 {
        peers.add_server(addr(i + 1), 0.0);
    }
    let mut world = World {
        rng: Rng(11),
        local_offset_s: 0.0,
        local_freq: 0.0,
    };
    let servers = |id: usize| SimServer::good(if id == 3 { 0.050 } else { 0.0 });
    let (mut seen_false, mut seen_outlier) = (0, 0);
    // While every filter is young (root distances near 1 s), a 50 ms
    // falseticker's interval overlaps the others' and it cannot be told
    // apart. Once the distances shrink, selection casts it off. At 1024 s
    // polls the distances grow again (PHI over eight polls, about 60 ms),
    // the intervals overlap once more, and the cluster algorithm drops it
    // as the outlier instead (section 11.2.2). Either way it never counts.
    run(&mut peers, &servers, &mut world, 3.0 * 3600.0, |t, u, p| {
        if t > 300.0 {
            assert_ne!(u.system_peer, 3);
            assert!(!u.survivors.contains(&3), "{u:?}");
            assert!(u.offset_s.abs() < 0.001, "{u:?}");
            match p.report(t)[3].role {
                Role::Falseticker => seen_false += 1,
                Role::Outlier => seen_outlier += 1,
                r => panic!("t {t}: the falseticker is {r:?}"),
            }
        }
    });
    assert!(seen_false > 10, "{seen_false} as a falseticker");
    let _ = seen_outlier;
    let _ = world.true_theta(0.0);
}

#[test]
fn a_steady_clock_lengthens_the_poll_to_maxpoll() {
    let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
    for i in 0..3 {
        peers.add_server(addr(i + 1), 0.0);
    }
    let mut world = World {
        rng: Rng(3),
        local_offset_s: 0.0,
        local_freq: 0.0,
    };
    run(
        &mut peers,
        &|_| SimServer::good(0.0),
        &mut world,
        2.0 * 86_400.0,
        |_, _, _| {},
    );
    for r in peers.report(2.0 * 86_400.0) {
        assert_eq!(r.poll, 10, "{r:?}");
    }
}

#[test]
fn a_pool_replaces_a_member_that_says_deny() {
    let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
    let pool = peers.add_pool("pool.example.com", 4);
    assert_eq!(
        peers.pools_to_resolve(0.0),
        [(pool, "pool.example.com".to_owned())]
    );
    let first: Vec<IpAddr> = (1..=6).map(|i| addr(i).ip()).collect();
    let ids = peers.resolved(pool, &first, 0.0);
    assert_eq!(ids.len(), 4);
    let mut world = World {
        rng: Rng(5),
        local_offset_s: 0.0,
        local_freq: 0.0,
    };
    // The member at .2 (id 1) says DENY.
    let servers = |id: usize| SimServer {
        kiss: (id == 1).then_some("DENY"),
        ..SimServer::good(0.0)
    };
    run(&mut peers, &servers, &mut world, 60.0, |_, _, _| {});
    let left: Vec<Origin> = peers.report(60.0).into_iter().map(|r| r.origin).collect();
    assert_eq!(left.len(), 3);
    assert!(!left.contains(&Origin::Pool(pool, addr(2))));
    // Short of members: it asks again after the resolve interval, and
    // the DENY address is not taken back.
    assert!(peers.pools_to_resolve(100.0).is_empty());
    assert_eq!(peers.pools_to_resolve(400.0).len(), 1);
    let added = peers.resolved(pool, &first, 400.0);
    assert_eq!(added.len(), 1);
    let now: Vec<Origin> = peers.report(400.0).into_iter().map(|r| r.origin).collect();
    assert!(now.contains(&Origin::Pool(pool, addr(5))));
    assert!(!now.contains(&Origin::Pool(pool, addr(2))));
}

#[test]
fn a_rate_kiss_slows_that_server_only() {
    let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
    for i in 0..2 {
        peers.add_server(addr(i + 1), 0.0);
    }
    let mut world = World {
        rng: Rng(9),
        local_offset_s: 0.0,
        local_freq: 0.0,
    };
    let servers = |id: usize| SimServer {
        kiss: (id == 0).then_some("RATE"),
        ..SimServer::good(0.0)
    };
    run(&mut peers, &servers, &mut world, 4.0 * 3600.0, |_, _, _| {});
    let r = peers.report(4.0 * 3600.0);
    assert_eq!(r[0].poll, anyway_ntp::source::RATE_MAX_POLL, "{:?}", r[0]);
    assert!(r[1].poll <= 10);
}

#[test]
fn an_asymmetric_path_stays_inside_the_stated_distance() {
    // All four servers behind the same 3 ms one-way asymmetry: the offset
    // is wrong by 1.5 ms, which NTP cannot see, but the root distance
    // (half the delay and more) still covers it.
    let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
    for i in 0..4 {
        peers.add_server(addr(i + 1), 0.0);
    }
    let mut world = World {
        rng: Rng(13),
        local_offset_s: 0.0,
        local_freq: 0.0,
    };
    let servers = |_| SimServer {
        asym_s: 0.003,
        base_s: 0.005,
        pdv_s: 0.001,
        loss: 0.05,
        ..SimServer::good(0.0)
    };
    run(&mut peers, &servers, &mut world, 6.0 * 3600.0, |t, u, _| {
        assert!(u.offset_s.abs() <= u.root_distance_s(), "t {t}: {u:?}");
    });
}

/// Four good servers, and four that never answer, a quarter of a burst and
/// its poll apart, so that a request to one of them is always open if each
/// poll of them is a burst.
/// Looked at as the daemon does: every 10 ms.
#[test]
fn dead_servers_do_not_hold_up_the_others() {
    let mut cfg = PeersConfig::default();
    (cfg.source.minpoll, cfg.source.maxpoll) = (4, 4);
    let mut peers = Peers::new(cfg, -20).unwrap();
    for i in 0..8 {
        peers.add_server(
            addr(i + 1),
            if i < 4 { 0.0 } else { f64::from(i - 4) * 7.5 },
        );
    }
    let (mut last, mut gap, mut nonce) = (0.0, 0.0f64, 1u64);
    for tick in 0..(1800 * 100) {
        let t = f64::from(tick) * 0.01;
        for (id, _) in peers.due(t) {
            nonce += 1;
            let Some(req) = peers.poll(id, t, Timestamp::from_bits(nonce * 0x9E37_79B9), ts(t))
            else {
                continue;
            };
            if id < 4 {
                let answer = reply(&req, ts(t + 0.001), &state(1, t), ts(t + 0.001)).unwrap();
                peers.receive(id, &answer, ts(t + 0.002), t + 0.002);
            }
        }
        if peers.ready(t) && peers.update(t, LargeStep::Refuse).is_ok() {
            gap = gap.max(t - last);
            last = t;
        }
    }
    gap = gap.max(1800.0 - last);
    assert!(gap < 40.0, "{gap} s without an update");
}

/// Every member of a pool goes silent after four hours, at 1024 s polls;
/// the name then resolves to other addresses.
#[test]
fn a_pool_wholly_dead_is_resolved_again() {
    let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
    peers.add_pool("pool.example.com", 4);
    let died = 4.0 * 3600.0;
    let (mut t, mut nonce) = (0.0, 1u64);
    let mut lookups = Vec::new();
    let mut recovered = None;
    while t < died + 12.0 * 3600.0 && recovered.is_none() {
        for (pool, _) in peers.pools_to_resolve(t) {
            lookups.push(t);
            let first = if t < died { 1 } else { 11 };
            // For the first hour after, the resolver is down as well.
            let found: Vec<_> = (first..first + 4).map(|i| addr(i).ip()).collect();
            let down = (died..died + 3600.0).contains(&t);
            peers.resolved(pool, if down { &[] } else { &found }, t);
        }
        for (id, to) in peers.due(t) {
            nonce += 1;
            let Some(req) = peers.poll(id, t, Timestamp::from_bits(nonce * 0x9E37_79B9), ts(t))
            else {
                continue;
            };
            let old = to.ip() < addr(10).ip();
            if old && t >= died {
                continue;
            }
            let at = t + 0.001;
            let answer = reply(&req, ts(at), &state(1, at), ts(at)).unwrap();
            peers.receive(id, &answer, ts(at + 0.001), at + 0.001);
            if !old {
                recovered.get_or_insert(t);
            }
        }
        if peers.ready(t + ANSWER_WAIT_S) {
            let _ = peers.update(t + ANSWER_WAIT_S, LargeStep::Refuse);
        }
        t = (t + 10.0).min(peers.next_due_s().unwrap_or(t + 10.0).max(t + 0.001));
    }
    let after = recovered.expect("never recovered") - died;
    assert!(after < 2.0 * 3600.0, "{after} s");
    let tries = lookups.iter().filter(|l| **l > died).count();
    assert!(tries < 30, "{tries} lookups");
}

/// One reference clock and four servers, one round after another every
/// 64 s for `rounds`: the reference `reference_s(t)` ahead of the local
/// clock, server i `server_s(i, t)`, each way of the path given.
fn with_reference(
    rounds: u32,
    reference_s: impl Fn(f64) -> Option<f64>,
    server: impl Fn(usize, f64) -> (f64, f64, f64),
    mut each: impl FnMut(
        f64,
        &Result<anyway_ntp::system::Update, anyway_ntp::system::NoUpdate>,
        &Peers,
        usize,
    ),
) {
    let mut cfg = PeersConfig::default();
    cfg.source.maxpoll = 6;
    let mut peers = Peers::new(cfg, -20).unwrap();
    let gnss = peers.add_refclock(RefclockConfig {
        reference_id: ReferenceId::from_ascii("GNSS").unwrap(),
        kind: RefclockKind::Time,
        precision: -20,
        interval_s: 16.0,
        gated: false,
    });
    for i in 0..4 {
        peers.add_server(addr(i + 1), 0.0);
    }
    let mut nonce = 1u64;
    let mut t = 0.0;
    while t < f64::from(rounds) * 64.0 {
        for (id, _) in peers.due(t) {
            nonce += 1;
            let req = peers
                .poll(id, t, Timestamp::from_bits(nonce * 0x9E37_79B9), ts(t))
                .unwrap();
            let (ahead, down, up) = server(id - 1, t);
            let at = t + down;
            let answer = reply(&req, ts(at + ahead), &state(1, at), ts(at + ahead)).unwrap();
            peers.receive(id, &answer, ts(at + up), at + up);
        }
        if let Some(o) = reference_s(t) {
            peers.refclock_sample(gnss, o, 1e-6, Leap::None, t);
        }
        let now = t + 0.2;
        if peers.ready(now) {
            let u = peers.update(now, LargeStep::Refuse);
            each(now, &u, &peers, gnss);
        }
        t = (t + 2.0).min(peers.next_due_s().unwrap().max(t + 0.001));
    }
}

#[test]
fn servers_with_a_shared_asymmetry_do_not_outvote_a_reference_clock() {
    let mut n = 0;
    with_reference(
        40,
        |_| Some(0.0),
        // 5 ms there, 65 ms back: every server seems 30 ms behind.
        |_, _| (0.0, 0.005, 0.065),
        |t, u, _, gnss| {
            let Ok(u) = u else { return };
            assert_eq!(u.system_peer, gnss, "at {t}");
            assert_eq!(u.survivors, [gnss]);
            assert!(u.steer_offset_s.unwrap().abs() < 1e-6, "{u:?}");
            n += 1;
        },
    );
    assert!(n > 100, "{n}");
}

#[test]
fn servers_that_agree_cast_doubt_on_a_reference_clock_until_it_is_right() {
    let (mut doubted, mut back) = (false, false);
    with_reference(
        80,
        |t| {
            Some(if (1000.0..3000.0).contains(&t) {
                0.5
            } else {
                0.0
            })
        },
        |_, _| (0.0, 0.005, 0.005),
        |t, u, p, gnss| {
            let usable = p.refclock_usable(gnss, t);
            if (1200.0..3000.0).contains(&t) {
                assert!(!usable, "at {t}");
                doubted = true;
                if let Ok(u) = u {
                    assert_ne!(u.system_peer, gnss);
                    assert!(u.offset_s.abs() < 0.01, "{u:?}");
                }
            } else if t > 3300.0 {
                assert!(usable, "at {t}");
                back = true;
            }
        },
    );
    assert!(doubted && back);
}

#[test]
fn one_lying_server_casts_no_doubt() {
    with_reference(
        40,
        |_| Some(0.0),
        |i, _| (if i == 0 { 0.5 } else { 0.0 }, 0.005, 0.005),
        |t, _, p, gnss| assert!(p.refclock_usable(gnss, t), "at {t}"),
    );
    // Nor one that is the only one to answer usefully.
    with_reference(
        40,
        |_| Some(0.0),
        // The others are too far to be candidates (over MAXDIST).
        |i, _| {
            if i == 0 {
                (0.5, 0.005, 0.005)
            } else {
                (0.0, 2.0, 2.0)
            }
        },
        |t, _, p, gnss| assert!(p.refclock_usable(gnss, t), "at {t}"),
    );
}

/// A server that was good for hours starts to lie, inside what its filter
/// allows: its lying samples are a little slower, so the filter goes on
/// giving its old good one.
#[test]
fn a_server_that_turns_does_not_move_the_clock_by_its_newest_sample() {
    let mut worst = 0.0f64;
    with_reference(
        60,
        |_| None,
        |i, t| {
            if i == 3 && t > 1800.0 {
                (0.080, 0.0055, 0.0055)
            } else {
                (0.0, 0.005, 0.005)
            }
        },
        |t, u, _, _| {
            if let (true, Ok(u)) = (t > 1800.0, u) {
                worst = worst.max(u.steer_offset_s.map_or(0.0, f64::abs));
            }
        },
    );
    assert!(worst < 0.002, "the clock would be moved by {worst} s");
}

#[test]
fn a_large_step_needs_three_servers_that_agree() {
    let run = |liars: usize, large: LargeStep| {
        let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
        for i in 0..liars {
            peers.add_server(addr(i as u8 + 1), 0.0);
        }
        let mut nonce = 1u64;
        for k in 0..8 {
            let t = f64::from(k) * 2.0;
            for (id, _) in peers.due(t) {
                nonce += 1;
                let req = peers
                    .poll(id, t, Timestamp::from_bits(nonce * 0x9E37_79B9), ts(t))
                    .unwrap();
                let far = ts(t + 0.001 + 5000.0);
                let answer = reply(&req, far, &state(1, t + 5000.0), far).unwrap();
                peers.receive(id, &answer, ts(t + 0.002), t + 0.002);
            }
        }
        peers.update(14.1, large)
    };
    let agreed = LargeStep::Agreed {
        servers: 3,
        configured: 3,
        refclock: false,
    };
    for n in [1, 2] {
        let r = run(n, agreed);
        assert!(
            matches!(r, Err(anyway_ntp::system::NoUpdate::Panic(_))),
            "{r:?}"
        );
    }
    assert!(run(3, agreed).is_ok());
    assert!(run(1, LargeStep::Allow).is_ok());
    assert!(run(4, LargeStep::Refuse).is_err());
}

#[test]
fn the_same_server_twice_has_one_voice() {
    let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
    let a = peers.add_server(addr(1), 0.0);
    assert_eq!(peers.add_server(addr(1), 0.0), a);
    let mapped: SocketAddr = "[::ffff:192.0.2.1]:123".parse().unwrap();
    assert_eq!(peers.add_server(mapped, 0.0), a);
    let pool = peers.add_pool("pool.example.com", 4);
    let added = peers.resolved(pool, &[addr(1).ip(), addr(2).ip()], 0.0);
    assert_eq!(added.len(), 1);
    let other = peers.add_pool("other.example.com", 4);
    assert!(peers.resolved(other, &[addr(2).ip()], 0.0).is_empty());
    assert_eq!(peers.report(0.0).len(), 2);
}

/// One server a switch away: 30 µs there and back at best, and now and
/// then a thread that wakes 20 µs late at each end, which shows in the
/// delay and not as jitter. No update is without an offset.
#[test]
fn a_late_wakeup_on_a_quiet_lan_still_steers() {
    let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
    peers.add_server(addr(1), 0.0);
    let (mut nonce, mut updates) = (1u64, 0);
    for k in 0..60 {
        let t = peers.next_due_s().unwrap();
        for (id, _) in peers.due(t) {
            nonce += 1;
            let req = peers
                .poll(id, t, Timestamp::from_bits(nonce * 0x9E37_79B9), ts(t))
                .unwrap();
            let way = if k % 3 == 0 { 15e-6 } else { 35e-6 };
            let at = t + way;
            let answer = reply(&req, ts(at), &state(1, at), ts(at)).unwrap();
            peers.receive(id, &answer, ts(at + way), at + way);
        }
        if let Ok(u) = peers.update(t + 0.001, LargeStep::Refuse) {
            updates += 1;
            assert!(u.steer_offset_s.is_some(), "{u:?}");
        }
    }
    assert!(updates > 40, "{updates}");
}

/// Asks every server due at `t`, each at stratum `stratum(id)`, `rate(id,
/// t)` saying whether it answers with a RATE kiss for a poll of 13.
fn round(
    peers: &mut Peers,
    t: f64,
    nonce: &mut u64,
    stratum: impl Fn(usize) -> u8,
    rate: impl Fn(usize, f64) -> bool,
) {
    for (id, _) in peers.due(t) {
        *nonce += 1;
        let bits = nonce.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let req = peers.poll(id, t, Timestamp::from_bits(bits), ts(t));
        let Some(req) = req else { continue };
        let mut answer = reply(&req, ts(t + 0.001), &state(stratum(id), t), ts(t + 0.001)).unwrap();
        if rate(id, t) {
            answer.header.stratum = 0;
            answer.header.leap = Leap::Unknown;
            answer.header.reference_id = ReferenceId::from_ascii("RATE").unwrap();
            answer.header.poll = 13;
        }
        peers.receive(id, &answer, ts(t + 0.002), t + 0.002);
    }
}

/// The only stratum 1 server asks for a poll of over two hours: the other
/// three go on giving updates at theirs.
#[test]
fn a_rate_kiss_from_the_system_peer_does_not_slow_the_updates() {
    let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
    for i in 0..4 {
        peers.add_server(addr(i + 1), 0.0);
    }
    let (mut nonce, mut last, mut widest) = (1u64, None::<f64>, 0.0f64);
    let kissed = std::cell::Cell::new(false);
    for k in 0..60_000u32 {
        let t = f64::from(k);
        round(
            &mut peers,
            t,
            &mut nonce,
            |id| if id == 0 { 1 } else { 2 },
            |id, t| id == 0 && t > 3000.0 && !kissed.replace(true),
        );
        let now = t + ANSWER_WAIT_S;
        if peers.ready(now) && peers.update(now, LargeStep::Refuse).is_ok() {
            if t > 3000.0 {
                widest = widest.max(t - last.unwrap());
            }
            last = Some(t);
        }
    }
    assert!(kissed.get());
    // A poll and a half where a longer one begins.
    assert!(widest <= 1536.0, "{widest} s without an update");
}

/// Two machines that start in the same second.
#[test]
fn machines_that_start_together_do_not_ask_in_step() {
    let asked = |shift_s: f64| {
        let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
        peers.shift_grid(shift_s);
        peers.add_server(addr(1), 0.0);
        let (mut nonce, mut at) = (1u64, Vec::new());
        for k in 0..20_000u32 {
            let t = f64::from(k);
            if !peers.due(t).is_empty() {
                at.push(t);
            }
            round(&mut peers, t, &mut nonce, |_| 1, |_, _| false);
            let _ = peers.update(t + ANSWER_WAIT_S, LargeStep::Refuse);
        }
        at
    };
    let (a, b) = (asked(0.0), asked(733.0));
    assert_eq!((a[0], b[0]), (0.0, 0.0), "the first at once");
    let near = |t: &f64| b.iter().any(|u| (t - u).abs() < 5.0);
    let late: Vec<_> = a.iter().filter(|t| **t > 200.0).collect();
    assert!(late.len() > 15);
    assert!(!late.iter().any(|t| near(t)), "in step: {a:?} {b:?}");
}

/// A card's clock and a pulse per second that is `late_s` late (the wrong
/// edge, say): how far the clock would be moved, and by which.
fn card_and_pulse(late_s: f64, card_error_s: f64) -> (f64, usize, bool) {
    let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
    let clock = |name, kind| RefclockConfig {
        reference_id: ReferenceId::from_ascii(name).unwrap(),
        kind,
        precision: -20,
        interval_s: 1.0,
        gated: false,
    };
    let card = peers.add_refclock(clock("GNSS", RefclockKind::Time));
    let pulse = peers.add_refclock(clock("PPS", RefclockKind::Pps));
    let (mut worst, mut last) = (0.0f64, card);
    for k in 0..60 {
        let t = f64::from(k);
        // Either may come first.
        for id in if k % 2 == 0 {
            [card, pulse]
        } else {
            [pulse, card]
        } {
            let (offset, error) = if id == card {
                (0.2 * card_error_s, card_error_s)
            } else {
                (-late_s, 1e-5)
            };
            peers.refclock_sample(id, offset, error, Leap::None, t);
            if let Ok(u) = peers.update(t, LargeStep::Refuse) {
                worst = worst.max(u.steer_offset_s.unwrap_or(0.0).abs());
                last = u.system_peer;
            }
        }
    }
    (worst, last, last == pulse)
}

#[test]
fn a_pulse_that_the_card_s_clock_contradicts_is_not_followed() {
    for late_s in [0.238, 0.1, 0.000_2] {
        let (worst, _, by_pulse) = card_and_pulse(late_s, 1e-5);
        assert!(!by_pulse && worst < 1e-5, "{late_s}: {worst}");
    }
    // One that agrees with a coarse time is the better of the two.
    let (_, _, by_pulse) = card_and_pulse(0.002, 0.05);
    assert!(by_pulse);
    // But not one that is outside even that.
    let (worst, _, by_pulse) = card_and_pulse(0.1, 0.05);
    assert!(!by_pulse && worst < 0.05, "{worst}");
}
