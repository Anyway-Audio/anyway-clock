// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The client over real sockets and an impaired network: each test re-runs
//! itself inside its own user, network and mount namespaces (`unshare`),
//! joins one namespace per server and one for the client with a bridge,
//! and shapes the paths with `tc netem`. No packet can leave, addresses
//! are documentation ones (RFC 5737), and only virtual clocks are steered.
//!
//! The servers give this machine's system clock, so the virtual clock's
//! offset from it is the true error; the virtual clock is 0.3 s off at
//! the start and runs 10 ppm fast by itself.
//!
//! Ignored by default (minutes long; needs ip, tc, sch_netem and either
//! root or unprivileged user namespaces). Run them, all at once, with
//! `cargo test -p anyway-ntpd --test netns -- --ignored`. Asked for, a
//! missing tool is a failure, not a skip. `ANYWAY_TC` names another `tc`.
#![cfg(target_os = "linux")]

use std::fs::File;
use std::io;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyway_ntp::packet::{Leap, Packet, ReferenceId};
use anyway_ntp::server::{self, ServerState};
use anyway_ntp::time::{Interval, Timestamp};
use anyway_ntpd::config::Config;
use anyway_ntpd::control::{self, Made, OfferRequest, Request};
use anyway_ntpd::daemon::{Daemon, Running};
use anyway_ntpd::discipline::{SteeredClock, VirtualClock};
use nix::sched::{CloneFlags, setns};
use serde_json::Value;

const INSIDE: &str = "ANYWAY_NETNS_INSIDE";
const NATURAL_PPB: f64 = 10_000.0;
const START_OFFSET_S: f64 = 0.3;

/// A virtual clock with a frequency error of its own.
struct Drifting(VirtualClock);

impl Drifting {
    fn new() -> (Self, VirtualClock) {
        let mut clock = VirtualClock::new(START_OFFSET_S);
        clock.set_frequency_ppb(NATURAL_PPB).unwrap();
        (Drifting(clock.clone()), clock)
    }
}

impl SteeredClock for Drifting {
    fn unix_ns(&self) -> i128 {
        self.0.unix_ns()
    }
    fn at_system(&self, ns: i128) -> i128 {
        self.0.at_system(ns)
    }
    fn step_ns(&mut self, by: i64) -> io::Result<()> {
        self.0.step_ns(by)
    }
    fn set_frequency_ppb(&mut self, ppb: f64) -> io::Result<()> {
        self.0.set_frequency_ppb(ppb + NATURAL_PPB)
    }
    fn frequency_ppb(&self) -> io::Result<f64> {
        Ok(self.0.frequency_ppb()? - NATURAL_PPB)
    }
    fn set_leap(&mut self, leap: Leap) -> io::Result<()> {
        self.0.set_leap(leap)
    }
}

/// Runs `body` in fresh namespaces: this test binary again, for `name`.
fn isolated(name: &str, body: fn()) {
    if std::env::var_os(INSIDE).is_some() {
        body();
        return;
    }
    let mut c = Command::new("unshare");
    if !nix::unistd::geteuid().is_root() {
        c.args(["--user", "--map-root-user"]);
    }
    let status = c
        .args(["--net", "--mount", "--"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", name, "--ignored", "--nocapture"])
        .env(INSIDE, "1")
        .status()
        .expect("unshare (util-linux)");
    assert!(status.success(), "{name} failed inside its namespaces");
}

fn sh(program: &str, args: &str) {
    let out = Command::new(program)
        .args(args.split_whitespace())
        .output()
        .unwrap_or_else(|e| panic!("{program}: {e}"));
    assert!(
        out.status.success(),
        "{program} {args}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn tc() -> String {
    std::env::var("ANYWAY_TC").unwrap_or_else(|_| "tc".into())
}

/// Runs `f` on a thread in namespace `ns`; the threads it starts and the
/// sockets it opens are there too.
fn within<T: Send + 'static>(ns: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let file = File::open(format!("/run/netns/{ns}")).unwrap();
    thread::spawn(move || {
        setns(file, CloneFlags::CLONE_NEWNET).expect("setns");
        f()
    })
    .join()
    .unwrap()
}

/// One bridge, `servers` namespaces s1.. at 192.0.2.1.., the client c.
fn network(servers: usize) {
    // Hides the host's /run in this mount namespace only.
    sh("mount", "-t tmpfs tmpfs /run");
    std::fs::create_dir("/run/netns").unwrap();
    sh("ip", "link add name br0 type bridge");
    sh("ip", "link set br0 up");
    let hosts = (1..=servers)
        .map(|i| (format!("s{i}"), i))
        .chain([("c".to_owned(), 100)]);
    for (h, n) in hosts {
        sh("ip", &format!("netns add {h}"));
        sh(
            "ip",
            &format!("link add name v{h} type veth peer name eth0 netns {h}"),
        );
        sh("ip", &format!("link set v{h} master br0 up"));
        sh("ip", &format!("-n {h} addr add 192.0.2.{n}/24 dev eth0"));
        sh("ip", &format!("-n {h} link set eth0 up"));
    }
}

/// netem on the way to server `i` (requests) and back (answers).
fn shape(i: usize, to: &str, from: &str) {
    sh(&tc(), &format!("qdisc replace dev vs{i} root netem {to}"));
    sh(
        &tc(),
        &format!("-n s{i} qdisc replace dev eth0 root netem {from}"),
    );
}

struct Server {
    running: Option<Running>,
    control: PathBuf,
    renewer: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
}

impl Server {
    /// anyway-ntpd in namespace s`i` with its default rate limit, not
    /// synchronised yet.
    fn start(i: usize) -> Server {
        let control = PathBuf::from(format!("/run/s{i}.sock"));
        let text = format!(
            "listen = [\"192.0.2.{i}:123\"]\nallow = [\"192.0.2.0/24\"]\ncontrol = {control:?}\n"
        );
        let running = within(&format!("s{i}"), move || {
            Daemon::bind(&Config::parse(&text).unwrap())
                .unwrap()
                .spawn()
        });
        Server {
            running: Some(running),
            control,
            renewer: None,
        }
    }

    fn synchronised(i: usize) -> Server {
        let mut s = Server::start(i);
        s.offer();
        s
    }

    /// Offers the state, and again every 30 s, as its maker would.
    fn offer(&mut self) {
        Self::offer_once(&self.control);
        let stop = Arc::new(AtomicBool::new(false));
        let (stopped, control) = (Arc::clone(&stop), self.control.clone());
        let t = thread::spawn(move || {
            let mut last = Instant::now();
            while !stopped.load(Ordering::Relaxed) {
                if last.elapsed() > Duration::from_secs(30) {
                    Self::offer_once(&control);
                    last = Instant::now();
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        self.renewer = Some((stop, t));
    }

    fn offer_once(control: &std::path::Path) {
        let ok = control::ask(
            control,
            &Request::Offer(OfferRequest {
                made: Made::now().unwrap(),
                leap: "none".into(),
                stratum: 1,
                precision: -24,
                root_delay_s: 0.0,
                root_dispersion_s: 1e-6,
                reference_id: "GNSS".into(),
                reference_age_s: 0.5,
                dispersion_rate: 1e-8,
                valid_for_s: 90.0,
            }),
        )
        .unwrap();
        assert_eq!(ok["ok"], true, "{ok}");
    }

    fn stop(&mut self) {
        if let Some((stop, t)) = self.renewer.take() {
            stop.store(true, Ordering::Relaxed);
            t.join().unwrap();
        }
        if let Some(r) = self.running.take() {
            r.stop();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A server in namespace s`i` whose clock is `skew_s` ahead, and says it
/// is good.
struct Liar {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Liar {
    fn start(i: usize, skew_s: f64) -> Liar {
        let socket = within(&format!("s{i}"), move || {
            UdpSocket::bind(format!("192.0.2.{i}:123")).unwrap()
        });
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let skew = Interval::from_seconds(skew_s);
        let thread = thread::spawn(move || {
            let mut buf = [0u8; 1024];
            while !stopped.load(Ordering::Relaxed) {
                let Ok((n, from)) = socket.recv_from(&mut buf) else {
                    continue;
                };
                let now = || Timestamp::now().add(skew);
                let state = ServerState {
                    leap: Leap::None,
                    stratum: 1,
                    precision: -20,
                    root_delay_s: 0.0,
                    root_dispersion_s: 1e-6,
                    reference_id: ReferenceId::from_ascii("GNSS").unwrap(),
                    reference_time: now().add(Interval::from_seconds(-1.0)),
                };
                let request = Packet::decode(&buf[..n]).unwrap();
                let answer = server::reply(&request, now(), &state, now()).unwrap();
                socket.send_to(&answer.encode().unwrap(), from).unwrap();
            }
        });
        Liar {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Liar {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Client {
    running: Option<Running>,
    control: PathBuf,
    clock: VirtualClock,
    start: Instant,
}

/// What was seen over a watch.
#[derive(Debug, Default)]
struct Seen {
    rms_s: f64,
    peak_s: f64,
    mean_s: f64,
    /// Times the true error was past the stated root distance.
    untruthful: u32,
    n: u32,
}

impl Client {
    fn start(servers: usize) -> Client {
        let list: Vec<String> = (1..=servers).map(|i| format!("\"192.0.2.{i}\"")).collect();
        let control = PathBuf::from("/run/c.sock");
        let text = format!(
            "control = {control:?}\n[client]\nservers = [{}]\nminpoll = 4\nmaxpoll = 4\n",
            list.join(", ")
        );
        let (steered, clock) = Drifting::new();
        let running = within("c", move || {
            Daemon::bind_with_clock(&Config::parse(&text).unwrap(), Some(Box::new(steered)))
                .unwrap()
                .spawn()
        });
        Client {
            running: Some(running),
            control,
            clock,
            start: Instant::now(),
        }
    }

    fn tracking(&self) -> Value {
        control::ask(&self.control, &Request::Tracking).unwrap()
    }

    /// Source `i`, by its address.
    fn source(&self, i: usize) -> Value {
        let s = control::ask(&self.control, &Request::Sources).unwrap();
        let name = format!("192.0.2.{i}:123");
        s["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == name)
            .unwrap_or_else(|| panic!("{name} in {s}"))
            .clone()
    }

    fn steps(&self) -> usize {
        self.clock.0.lock().unwrap().steps.len()
    }

    fn wait(&self, what: &str, limit_s: u64, mut f: impl FnMut(&Client) -> bool) {
        let t = Instant::now();
        while !f(self) {
            assert!(
                t.elapsed() < Duration::from_secs(limit_s),
                "{what}: not in {limit_s} s: {} {}",
                self.tracking(),
                control::ask(&self.control, &Request::Sources).unwrap()
            );
            thread::sleep(Duration::from_millis(250));
        }
        eprintln!("  {:6.1} s: {what}", self.start.elapsed().as_secs_f64());
    }

    fn settle(&self) {
        self.wait("the first step", 120, |c| c.steps() == 1);
        // The frequency is learnt over the next polls.
        thread::sleep(Duration::from_secs(90));
    }

    fn watch(&self, what: &str, for_s: u64) -> Seen {
        let end = Instant::now() + Duration::from_secs(for_s);
        let mut s = Seen::default();
        while Instant::now() < end {
            let err = self.clock.offset_ns() * 1e-9;
            let last = &self.tracking()["last"];
            let f = |k: &str| last[k].as_f64().unwrap_or_else(|| panic!("{k}: {last}"));
            // Its dispersion as a server would state it now: PHI since.
            let distance = f("root_delay_s") / 2.0 + f("root_dispersion_s") + 15e-6 * f("ago_s");
            if err.abs() > distance {
                s.untruthful += 1;
                eprintln!("  untruthful: error {err}, stated {distance}");
            }
            s.n += 1;
            s.mean_s += err;
            s.rms_s += err * err;
            s.peak_s = s.peak_s.max(err.abs());
            thread::sleep(Duration::from_millis(500));
        }
        s.mean_s /= f64::from(s.n);
        s.rms_s = (s.rms_s / f64::from(s.n)).sqrt();
        eprintln!(
            "  {:6.1} s: {what}: {s:?}",
            self.start.elapsed().as_secs_f64()
        );
        s
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(r) = self.running.take() {
            r.stop();
        }
    }
}

const PATH: &str = "delay 5ms 500us distribution normal";

#[test]
#[ignore = "minutes; needs namespaces and tc netem"]
fn loss_and_jitter() {
    isolated("loss_and_jitter", || {
        network(4);
        for i in 1..=4 {
            let p = "delay 10ms 2ms distribution normal loss 10%";
            shape(i, p, p);
        }
        let _servers: Vec<Server> = (1..=4).map(Server::synchronised).collect();
        let c = Client::start(4);
        c.settle();
        let s = c.watch("10 ms +- 2 ms, 10 % lost, each way", 180);
        assert!(c.tracking()["timeouts"].as_u64().unwrap() > 0, "loss seen");
        assert_eq!(c.steps(), 1);
        assert_eq!(s.untruthful, 0);
        // Still settling: the first frequency is learnt from samples 16 s
        // apart with milliseconds of jitter. In the closed-loop simulation
        // of this path the worst of 20 seeds peaks at 15 ms in the same
        // minutes, and is at 0.6 ms RMS after twenty.
        assert!(s.peak_s < 0.020, "{s:?}");
    });
}

#[test]
#[ignore = "minutes; needs namespaces and tc netem"]
fn asymmetry_is_inside_the_stated_distance() {
    isolated("asymmetry_is_inside_the_stated_distance", || {
        network(4);
        // 2 ms there, 8 ms back: no NTP client can see the 3 ms error.
        for i in 1..=4 {
            shape(i, "delay 2ms", "delay 8ms");
        }
        let _servers: Vec<Server> = (1..=4).map(Server::synchronised).collect();
        let c = Client::start(4);
        c.settle();
        let s = c.watch("2 ms there, 8 ms back", 120);
        assert_eq!(c.steps(), 1);
        assert_eq!(s.untruthful, 0);
        // Half the difference: answers slower than requests make the
        // clock slow.
        assert!((s.mean_s + 0.003).abs() < 0.001, "{s:?}");
    });
}

#[test]
#[ignore = "minutes; needs namespaces and tc netem"]
fn a_falseticker_is_left_out() {
    isolated("a_falseticker_is_left_out", || {
        network(4);
        for i in 1..=4 {
            shape(i, PATH, PATH);
        }
        let _servers: Vec<Server> = (1..=3).map(Server::synchronised).collect();
        let _liar = Liar::start(4, 0.100);
        let c = Client::start(4);
        c.settle();
        let s = c.watch("one of four 100 ms ahead", 120);
        assert_eq!(c.source(4)["role"], "Falseticker");
        assert_eq!(c.steps(), 1);
        assert_eq!(s.untruthful, 0);
        assert!(s.peak_s < 0.005, "{s:?}");
    });
}

#[test]
#[ignore = "minutes; needs namespaces and tc netem"]
fn servers_disappear_one_then_all_then_return() {
    isolated("servers_disappear_one_then_all_then_return", || {
        network(4);
        for i in 1..=4 {
            shape(i, PATH, PATH);
        }
        let _servers: Vec<Server> = (1..=4).map(Server::synchronised).collect();
        let c = Client::start(4);
        c.settle();
        // The path goes, not the process: nothing says so to the client.
        shape(1, "loss 100%", "loss 100%");
        c.wait("server 1 unreachable", 180, |c| {
            c.source(1)["unfit"] == "Unreachable"
        });
        let s = c.watch("three left", 60);
        assert_eq!(s.untruthful, 0);
        assert!(s.peak_s < 0.005, "{s:?}");

        for i in 2..=4 {
            shape(i, "loss 100%", "loss 100%");
        }
        c.wait("holdover", 120, |c| c.tracking()["state"] == "holdover");
        let s = c.watch("holdover", 90);
        assert_eq!(s.untruthful, 0);
        assert!(s.peak_s < 0.010, "{s:?}");

        for i in 1..=4 {
            shape(i, PATH, PATH);
        }
        c.wait("following again", 120, |c| {
            c.tracking()["state"] != "holdover"
        });
        let s = c.watch("after the return", 90);
        assert_eq!(c.steps(), 1, "no step on the return");
        assert_eq!(s.untruthful, 0);
        assert!(s.peak_s < 0.010, "{s:?}");
    });
}

#[test]
#[ignore = "minutes; needs namespaces and tc netem"]
fn the_only_server_restarts() {
    isolated("the_only_server_restarts", || {
        network(1);
        shape(1, PATH, PATH);
        let mut server = Server::synchronised(1);
        let c = Client::start(1);
        c.settle();
        server.stop();
        thread::sleep(Duration::from_secs(20));
        // Back, but not synchronised: LI 3, stratum 0, INIT.
        let mut server = Server::start(1);
        c.wait("holdover while it says INIT", 120, |c| {
            c.tracking()["state"] == "holdover"
        });
        let updates = c.tracking()["updates"].as_u64().unwrap();
        let s = c.watch("the server not synchronised", 40);
        assert_eq!(s.untruthful, 0);
        assert_eq!(
            c.tracking()["updates"].as_u64().unwrap(),
            updates,
            "nothing taken from an unsynchronised server"
        );
        server.offer();
        c.wait("following again", 120, |c| {
            c.tracking()["updates"].as_u64().unwrap() > updates + 1
        });
        let s = c.watch("after the restart", 90);
        assert_eq!(c.steps(), 1, "no step");
        assert_eq!(s.untruthful, 0);
        assert!(s.peak_s < 0.010, "{s:?}");
    });
}
