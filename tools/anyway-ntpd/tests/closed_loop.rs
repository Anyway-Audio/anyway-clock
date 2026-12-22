// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The whole client in simulation, closed loop: `anyway-ntp`'s sources,
//! selection, cluster and combine feed the shared discipline
//! (`anyway-clock-discipline`'s `SysSync`, Kalman servo, NTP settings),
//! which steers a simulated clock in simulated time. Nothing real is
//! touched.
//!
//! Checked for each scenario, after a warm-up:
//!
//! 1. one step at the start (the clock begins 0.4 s off), none after;
//! 2. the clock's true error stays within the root distance the client
//!    would serve (truthful clock quality);
//! 3. the RMS and the largest true error are within the scenario's
//!    bounds;
//! 4. the poll interval reaches 1024 s on the LAN.
//!
//! The figures print with `--nocapture`.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use anyway_clock_discipline::ServoKind;
use anyway_ntp::packet::{Leap, ReferenceId};
use anyway_ntp::peers::{Peers, PeersConfig};
use anyway_ntp::server::{ServerState, reply};
use anyway_ntp::source::Received;
use anyway_ntp::system::effective_leap;
use anyway_ntp::time::Timestamp;
use anyway_ntpd::discipline::{Discipline, SteeredClock};

/// xorshift64*.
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
    fn normal(&mut self) -> f64 {
        let (u, v) = (self.uniform().max(1e-300), self.uniform());
        (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()
    }
}

/// A clock in simulated time: true time `t`, its own error `err_s` that
/// grows at its natural frequency error plus the adjustment set, with a
/// random walk of frequency.
struct SimClock {
    t: f64,
    err_s: f64,
    natural: f64,
    set_ppb: f64,
    steps: Vec<(f64, i64)>,
}

/// 2026-12-01 00:00:00 UTC, ns.
const EPOCH_UNIX_NS: i128 = 1_796_083_200_000_000_000;

impl SimClock {
    fn advance(&mut self, to: f64, rng: &mut Rng, rwfm: f64) {
        let dt = to - self.t;
        if dt <= 0.0 {
            return;
        }
        self.err_s += (self.natural + self.set_ppb * 1e-9) * dt;
        self.natural += rwfm * dt.sqrt() * rng.normal();
        self.t = to;
    }
    fn local_s(&self) -> f64 {
        self.t + self.err_s
    }
}

impl SteeredClock for SimClock {
    fn unix_ns(&self) -> i128 {
        EPOCH_UNIX_NS + (self.local_s() * 1e9) as i128
    }
    fn at_system(&self, system_unix_ns: i128) -> i128 {
        system_unix_ns
    }
    fn step_ns(&mut self, by_ns: i64) -> io::Result<()> {
        self.err_s += by_ns as f64 * 1e-9;
        self.steps.push((self.t, by_ns));
        Ok(())
    }
    fn set_frequency_ppb(&mut self, ppb: f64) -> io::Result<()> {
        self.set_ppb = ppb;
        Ok(())
    }
    fn frequency_ppb(&self) -> io::Result<f64> {
        Ok(self.set_ppb)
    }
    fn set_leap(&mut self, _: Leap) -> io::Result<()> {
        Ok(())
    }
}

fn ntp(unix_s: f64) -> Timestamp {
    Timestamp::from_unix_ns(EPOCH_UNIX_NS + (unix_s * 1e9) as i128)
}

#[derive(Clone, Copy)]
struct Path {
    base_s: f64,
    asym_s: f64,
    pdv_s: f64,
    loss: f64,
}

struct Scenario {
    name: &'static str,
    servers: usize,
    path: Path,
    duration_s: f64,
    warmup_s: f64,
    rms_max_s: f64,
    peak_max_s: f64,
    expect_maxpoll: bool,
}

struct Figures {
    rms_s: f64,
    peak_s: f64,
    steps: usize,
    late_steps: usize,
    untruthful: usize,
    updates: usize,
    final_polls: Vec<i8>,
}

fn run(sc: &Scenario, seed: u64) -> Figures {
    let mut rng = Rng(seed);
    let mut peers = Peers::new(PeersConfig::default(), -20).unwrap();
    for i in 0..sc.servers {
        peers.add_server(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, i as u8 + 1)), 123),
            0.0,
        );
    }
    // A Raspberry Pi's crystal, 15 ppm off, random-walk FM 3e-9 at 1 s
    // (Stream's measured crystal model), 0.4 s off at the start.
    let mut clock = SimClock {
        t: 0.0,
        err_s: 0.4,
        natural: 15e-6,
        set_ppb: 0.0,
        steps: Vec::new(),
    };
    let mut disc = Discipline::new(ServoKind::Kalman, 64.0, 0.0);
    let state = ServerState {
        leap: Leap::None,
        stratum: 1,
        precision: -20,
        root_delay_s: 0.0,
        root_dispersion_s: 0.0001,
        reference_id: ReferenceId::from_ascii("GNSS").unwrap(),
        reference_time: ntp(0.0),
    };
    let (mut sq, mut n, mut peak) = (0.0, 0usize, 0.0f64);
    let (mut untruthful, mut updates) = (0, 0);
    let mut nonce = 1u64;
    let mut t = 0.0;
    while t < sc.duration_s {
        for (id, _) in peers.due(t) {
            // Each request leaves when the one before it is done.
            let t = t.max(clock.t);
            clock.advance(t, &mut rng, 3e-9);
            nonce += 1;
            let t1 = ntp(clock.local_s());
            let Some(req) = peers.poll(
                id,
                t,
                Timestamp::from_bits(nonce.wrapping_mul(0x9E37_79B9_7F4A_7C15)),
                t1,
            ) else {
                continue;
            };
            if rng.uniform() < sc.path.loss {
                continue;
            }
            let down = sc.path.base_s + sc.path.asym_s + rng.exp(sc.path.pdv_s);
            let up = sc.path.base_s + rng.exp(sc.path.pdv_s);
            let at = t + down;
            let mut st = state;
            st.reference_time = ntp(at - 1.0);
            let answer = reply(&req, ntp(at), &st, ntp(at + 0.00002)).unwrap();
            let back = at + 0.00002 + up;
            clock.advance(back, &mut rng, 3e-9);
            let r = peers.receive(id, &answer, ntp(clock.local_s()), back);
            if !matches!(r, Received::Sample(_)) {
                continue;
            }
            if let Ok(u) = peers.update(back, false) {
                updates += 1;
                let poll_s = peers
                    .report(back)
                    .iter()
                    .find(|r| r.id == u.system_peer)
                    .map(|r| anyway_ntp::time::log2_seconds(r.poll))
                    .unwrap_or(64.0);
                // The served root distance must cover the true error.
                if back > sc.warmup_s && clock.err_s.abs() > u.root_distance_s() {
                    untruthful += 1;
                }
                let leap = effective_leap(u.leap, (clock.unix_ns() / 1_000_000_000) as i64);
                let a = disc.apply(&u, poll_s, leap, &mut clock).unwrap();
                if a.step_ns.is_some() {
                    peers.after_step();
                }
            }
        }
        let next = peers.next_due_s().unwrap_or(t + 1.0).max(t + 0.001);
        // Sample the true error once a second between polls.
        let mut s = t.ceil().max(t + 1.0);
        while s < next {
            clock.advance(s, &mut rng, 3e-9);
            if s > sc.warmup_s {
                sq += clock.err_s * clock.err_s;
                n += 1;
                peak = peak.max(clock.err_s.abs());
            }
            s += 1.0;
        }
        t = next;
    }
    Figures {
        rms_s: (sq / n.max(1) as f64).sqrt(),
        peak_s: peak,
        steps: clock.steps.len(),
        late_steps: clock
            .steps
            .iter()
            .filter(|(at, _)| *at > sc.warmup_s)
            .count(),
        untruthful,
        updates,
        final_polls: peers.report(sc.duration_s).iter().map(|r| r.poll).collect(),
    }
}

fn check(sc: &Scenario) {
    for seed in [1, 2, 3] {
        let f = run(sc, seed);
        eprintln!(
            "{} seed {seed}: RMS {:.1} µs, peak {:.1} µs, {} steps ({} late), {} updates, {} untruthful, polls {:?}",
            sc.name,
            f.rms_s * 1e6,
            f.peak_s * 1e6,
            f.steps,
            f.late_steps,
            f.updates,
            f.untruthful,
            f.final_polls
        );
        assert_eq!(f.steps, 1, "{}: one step at the start", sc.name);
        assert_eq!(f.late_steps, 0);
        assert_eq!(
            f.untruthful, 0,
            "{}: the served distance understated the error",
            sc.name
        );
        assert!(f.rms_s < sc.rms_max_s, "{}: RMS {}", sc.name, f.rms_s);
        assert!(f.peak_s < sc.peak_max_s, "{}: peak {}", sc.name, f.peak_s);
        if sc.expect_maxpoll {
            assert!(
                f.final_polls.iter().all(|p| *p == 10),
                "{:?}",
                f.final_polls
            );
        }
    }
}

#[test]
fn four_lan_servers() {
    check(&Scenario {
        name: "LAN, 4 servers",
        servers: 4,
        path: Path {
            base_s: 0.0001,
            asym_s: 0.0,
            pdv_s: 0.00002,
            loss: 0.0,
        },
        duration_s: 2.0 * 86_400.0,
        warmup_s: 6.0 * 3600.0,
        rms_max_s: 250e-6,
        peak_max_s: 1.5e-3,
        expect_maxpoll: true,
    });
}

#[test]
fn four_internet_servers() {
    check(&Scenario {
        name: "internet, 4 servers",
        servers: 4,
        path: Path {
            base_s: 0.010,
            asym_s: 0.0002,
            pdv_s: 0.001,
            loss: 0.01,
        },
        duration_s: 2.0 * 86_400.0,
        warmup_s: 6.0 * 3600.0,
        rms_max_s: 2e-3,
        peak_max_s: 10e-3,
        expect_maxpoll: false,
    });
}
