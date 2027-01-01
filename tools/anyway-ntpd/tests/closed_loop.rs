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
use anyway_clock_discipline::sys::SysState;
use anyway_ntp::packet::{Leap, ReferenceId};
use anyway_ntp::peers::{LargeStep, Peers, PeersConfig, SteerOn};
use anyway_ntp::server::{ServerState, reply};
use anyway_ntp::source::ANSWER_WAIT_S;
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

#[derive(Clone, Copy)]
struct Scenario {
    name: &'static str,
    servers: usize,
    path: Path,
    duration_s: f64,
    warmup_s: f64,
    rms_max_s: f64,
    peak_max_s: f64,
    expect_maxpoll: bool,
    /// The poll range, log2 s.
    polls: (i8, i8),
    /// The last server's clock is this far ahead, s.
    last_skew_s: f64,
    start_s: f64,
    /// The local clock's own frequency error.
    natural: f64,
}

#[derive(Debug)]
struct Figures {
    rms_s: f64,
    peak_s: f64,
    steps: usize,
    late_steps: usize,
    untruthful: usize,
    updates: usize,
    /// Seconds "locked", and those with the clock further off than the
    /// estimate said beside it (half the paths' asymmetry allowed for,
    /// which no client can see).
    locked: usize,
    beyond: usize,
    /// And by how much at the most, s.
    beyond_by_s: f64,
    final_polls: Vec<i8>,
}

impl Figures {
    /// Whether the estimated error is worth what is said of it. In 300
    /// seeds of each scenario here (3,600 runs) the true error was past it
    /// for 0.24 % of the time on the worst path, 6.7 % of the worst run, and
    /// by 0.8 ms at the most; this leaves room for a worse seed.
    fn estimate_holds(&self) -> bool {
        self.beyond * 10 <= self.locked && self.beyond_by_s < 1.5e-3
    }
}

/// How the loop is run: the peers' settings, the servo, and how many
/// times the poll interval the servo is told its updates are apart.
#[derive(Clone, Copy)]
struct Loop {
    peers: PeersConfig,
    servo: ServoKind,
    told: f64,
}

impl Default for Loop {
    fn default() -> Self {
        Loop {
            peers: PeersConfig::default(),
            servo: ServoKind::Kalman,
            told: 1.0,
        }
    }
}

fn run(sc: &Scenario, seed: u64, how: Loop) -> Figures {
    let config = how.peers;
    let mut rng = Rng(seed);
    let mut cfg = config;
    (cfg.source.minpoll, cfg.source.maxpoll) = sc.polls;
    let mut peers = Peers::new(cfg, -20).unwrap();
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
        err_s: sc.start_s,
        natural: sc.natural,
        set_ppb: 0.0,
        steps: Vec::new(),
    };
    let mut disc = Discipline::new(
        how.servo,
        anyway_ntp::time::log2_seconds(sc.polls.0) * how.told,
        0.0,
    );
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
    let mut served: Option<(f64, f64)> = None;
    let mut nonce = 1u64;
    let (mut locked, mut beyond, mut beyond_by_s) = (0usize, 0usize, 0.0f64);
    let mut t = 0.0;
    // As the daemon does: the samples kept follow the steering.
    let mut accounted = 0.0;
    macro_rules! account {
        () => {{
            let dt = clock.t - accounted;
            disc.crystal_shown(peers.take_rates());
            let moved = disc.moved(dt, &clock).unwrap();
            peers.slewed(moved);
            disc.slewed(moved.by_s, dt, &mut clock).unwrap();
            accounted = clock.t;
        }};
    }
    macro_rules! take_update {
        () => {{
            let back = clock.t;
            account!();
            if let Ok(u) = peers.update(back, LargeStep::Refuse) {
                updates += 1;
                let poll_s = peers
                    .report(back)
                    .iter()
                    .find(|r| r.id == u.system_peer)
                    .map(|r| anyway_ntp::time::log2_seconds(r.poll))
                    .unwrap_or(64.0);
                let leap = effective_leap(u.leap, (clock.unix_ns() / 1_000_000_000) as i64);
                let a = disc.apply(&u, poll_s * how.told, leap, &mut clock).unwrap();
                if a.step_ns.is_some() {
                    peers.after_step(back);
                }
                served = Some((back, u.root_distance_s()));
            }
        }};
    }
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
            let skew = if id + 1 == sc.servers {
                sc.last_skew_s
            } else {
                0.0
            };
            let answer = reply(&req, ntp(at + skew), &st, ntp(at + skew + 0.00002)).unwrap();
            let back = at + 0.00002 + up;
            clock.advance(back, &mut rng, 3e-9);
            account!();
            peers.receive(id, &answer, ntp(clock.local_s()), back);
            // The daemon asks all of a round at once, so it has no update
            // before the last answer, except under the RFC's rule alone.
            if config.steer_on == (SteerOn::Filter { paced: false }) && peers.ready(back) {
                take_update!();
            }
        }
        // The last wait for a lost answer is over.
        if !peers.ready(clock.t) && peers.ready(clock.t + ANSWER_WAIT_S) {
            clock.advance(clock.t + ANSWER_WAIT_S, &mut rng, 3e-9);
        }
        if peers.ready(clock.t) {
            take_update!();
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
                // The root distance served, grown at PHI since the update,
                // must cover the true error at every moment.
                // (Before the first update nothing is served.)
                let covers = served
                    .is_none_or(|(at, d)| clock.err_s.abs() <= d + anyway_ntp::PHI * (s - at));
                untruthful += usize::from(!covers);
                if let Some((at, _)) = served {
                    let st = disc.status(s - at);
                    // (The PI servo makes no estimate.)
                    if st.state == SysState::Locked
                        && let Some(e_ns) = st.estimated_error_ns
                    {
                        let e = e_ns * 1e-9;
                        locked += 1;
                        let over = clock.err_s.abs() - e - sc.path.asym_s / 2.0;
                        beyond += usize::from(over > 0.0);
                        beyond_by_s = beyond_by_s.max(over);
                        assert!(e <= 0.005, "{}: locked, within {e} s", sc.name);
                    }
                }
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
        locked,
        beyond,
        beyond_by_s,
        final_polls: peers.report(sc.duration_s).iter().map(|r| r.poll).collect(),
    }
}

fn check(sc: &Scenario) {
    for seed in [1, 2, 3] {
        let f = run(sc, seed, Loop::default());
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
        let steps = usize::from(sc.start_s > 0.125);
        assert_eq!(f.steps, steps, "{}: a step at the start only", sc.name);
        assert_eq!(f.late_steps, 0);
        assert_eq!(
            f.untruthful, 0,
            "{}: the served distance understated the error",
            sc.name
        );
        assert!(f.locked > 0 && f.estimate_holds(), "{}: {f:?}", sc.name);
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

fn lan() -> Scenario {
    Scenario {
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
        rms_max_s: 0.15e-3,
        peak_max_s: 1e-3,
        expect_maxpoll: true,
        polls: (6, 10),
        last_skew_s: 0.0,
        start_s: 0.4,
        natural: 15e-6,
    }
}

#[test]
fn four_lan_servers() {
    check(&lan());
}

fn internet() -> Scenario {
    Scenario {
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
        rms_max_s: 0.6e-3,
        peak_max_s: 2.5e-3,
        expect_maxpoll: false,
        polls: (6, 10),
        last_skew_s: 0.0,
        start_s: 0.4,
        natural: 15e-6,
    }
}

#[test]
fn four_internet_servers() {
    check(&internet());
}

/// Public pool servers as two runs on a Raspberry Pi saw them (2026-12-22):
/// root delays of 16 to 54 ms, and from one update to the next the
/// survivors' newest samples scattered by milliseconds.
fn pool() -> Scenario {
    Scenario {
        name: "public pool, 4 servers",
        servers: 4,
        path: Path {
            base_s: 0.012,
            asym_s: 0.0,
            pdv_s: 0.005,
            loss: 0.01,
        },
        duration_s: 2.0 * 86_400.0,
        warmup_s: 6.0 * 3600.0,
        rms_max_s: 1e-3,
        peak_max_s: 4e-3,
        expect_maxpoll: false,
        polls: (6, 8),
        last_skew_s: 0.0,
        start_s: 0.004,
        natural: 15e-6,
    }
}

fn one_false() -> Scenario {
    Scenario {
        name: "one of four 100 ms ahead, 16 s polls",
        servers: 4,
        path: Path {
            base_s: 0.005,
            asym_s: 0.0,
            pdv_s: 0.0005,
            loss: 0.0,
        },
        duration_s: 3600.0,
        warmup_s: 900.0,
        rms_max_s: 0.15e-3,
        peak_max_s: 0.6e-3,
        expect_maxpoll: false,
        polls: (4, 4),
        last_skew_s: 0.100,
        start_s: 0.3,
        natural: 15e-6,
    }
}

#[test]
fn one_of_four_false_at_short_polls() {
    check(&one_false());
}

/// Ten seeds of one loop: a line of a table.
/// One line of a table: ten seeds with TABLE set, as the design document
/// has them, or else one, so that CI runs these too.
fn line(sc: &Scenario, how: Loop, label: &str) {
    let seeds = if std::env::var_os("TABLE").is_some() {
        10
    } else {
        1
    };
    let mut rms = Vec::new();
    let (mut peak, mut steps, mut untruthful, mut updates) = (0.0f64, 0, 0, 0);
    for seed in 1..=seeds {
        let f = run(sc, seed, how);
        rms.push(f.rms_s * 1e3);
        peak = peak.max(f.peak_s * 1e3);
        steps = steps.max(f.steps);
        untruthful += f.untruthful;
        updates += f.updates;
    }
    rms.sort_by(f64::total_cmp);
    eprintln!(
        "{:<36} {label:<34} RMS ms median {:8.3} best {:8.3} worst {:8.3}, peak {peak:8.2}, steps {steps}, updates {}, understated s {untruthful}",
        sc.name,
        (rms[(rms.len() - 1) / 2] + rms[rms.len() / 2]) / 2.0,
        rms[0],
        rms[rms.len() - 1],
        updates / rms.len()
    );
    // What the daemon does: Kalman on the newest samples.
    if how.servo == ServoKind::Kalman && how.peers.steer_on == SteerOn::Newest {
        assert_eq!(untruthful, 0, "{} {label}: understated", sc.name);
        assert!(rms[rms.len() - 1] < 2.0, "{} {label}: {rms:?}", sc.name);
    }
}

/// The daemon's two departures from RFC 5905 against its own rules
/// (docs/design/ntp-daemon.md, "Departures"): what the clock is steered
/// on (section 11.2.3) and when the filter's dispersion moves (section
/// 10). Run with `TABLE=1` and `-- --nocapture` for the table.
#[test]
fn the_departures_from_rfc_5905_compared() {
    for sc in [lan(), internet(), pool(), one_false()] {
        for servo in [ServoKind::Kalman, ServoKind::Pi] {
            for (steer_on, refresh, told) in [
                (SteerOn::Newest, true, 1.0),
                (SteerOn::Newest, false, 1.0),
                (SteerOn::Filter { paced: false }, false, 1.0),
                (SteerOn::Filter { paced: false }, false, 4.0),
                (SteerOn::Filter { paced: true }, false, 1.0),
                (SteerOn::Filter { paced: true }, false, 4.0),
                (SteerOn::Filter { paced: true }, false, 8.0),
            ] {
                let mut how = Loop {
                    servo,
                    told,
                    ..Loop::default()
                };
                how.peers.steer_on = steer_on;
                how.peers.source.refresh_dispersion = refresh;
                let on = match steer_on {
                    SteerOn::Newest => "newest",
                    SteerOn::Filter { paced: true } => "filter, paced",
                    SteerOn::Filter { paced: false } => "filter",
                };
                let label = format!("{} {on} refresh {refresh} x{told}", servo.name());
                line(&sc, how, &label);
            }
        }
    }
}

/// The two servos at each poll interval, held fixed, and with the poll
/// adapting from 64 s up to each maxpoll.
#[test]
fn the_servos_by_poll_interval() {
    for base in [lan(), internet(), pool()] {
        for polls in (4..=10).map(|p| (p, p)).chain((8..=10).map(|p| (6, p))) {
            for servo in [ServoKind::Kalman, ServoKind::Pi] {
                let sc = Scenario { polls, ..base };
                let how = Loop {
                    servo,
                    ..Loop::default()
                };
                line(&sc, how, &format!("{} polls {polls:?}", servo.name()));
            }
        }
    }
}

/// The first hour, which the runs above leave out as warm-up, from the
/// sixth minute on, with a crystal 15 ppm and one 100 ppm off. (On the
/// bench a client on public servers went astray here: the servo threw
/// their noisy readings out.)
#[test]
fn the_first_hour_on_every_path() {
    for (base, rms_max_s, peak_max_s) in [
        (lan(), 0.2e-3, 1.5e-3),
        (internet(), 1e-3, 4e-3),
        (pool(), 3e-3, 8e-3),
        (one_false(), 0.2e-3, 1e-3),
    ] {
        for natural in [15e-6, -100e-6] {
            let sc = Scenario {
                natural,
                start_s: 0.004,
                warmup_s: 360.0,
                duration_s: 3600.0,
                ..base
            };
            for seed in 1..=10 {
                let f = run(&sc, seed, Loop::default());
                let what = format!("{} seed {seed}, {natural}: {f:?}", sc.name);
                assert!(f.rms_s < rms_max_s && f.peak_s < peak_max_s, "{what}");
                assert_eq!((f.untruthful, f.steps), (0, 0), "{what}");
                assert!(f.estimate_holds(), "{what}");
            }
        }
    }
}

#[test]
fn four_public_pool_servers() {
    check(&pool());
}
