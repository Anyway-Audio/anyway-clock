// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The client over loopback: daemons on 127.0.0.1 serve (offered
//! stratum 1), and a client daemon follows them, steering a virtual
//! clock that starts 0.3 s off. A reference clock is fed and granted over
//! the control socket. Nothing is served on a real interface and no real
//! clock is touched.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyway_ntpd::config::Config;
use anyway_ntpd::control::{self, Grant, Made, OfferRequest, RefclockSample, Request};
use anyway_ntpd::daemon::{Daemon, Running};
use anyway_ntpd::discipline::VirtualClock;
use serde_json::Value;

static N: AtomicU32 = AtomicU32::new(0);

fn control_path() -> PathBuf {
    let n = N.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("client-{}-{n}.sock", std::process::id()))
}

struct Up {
    running: Option<Running>,
    addrs: Vec<SocketAddr>,
    control: PathBuf,
}

impl Up {
    fn ask(&self, r: &Request) -> Value {
        control::ask(&self.control, r).unwrap()
    }
}

impl Drop for Up {
    fn drop(&mut self) {
        if let Some(r) = self.running.take() {
            r.stop();
        }
    }
}

fn start(text: &str, clock: Option<VirtualClock>) -> Up {
    let control = control_path();
    let cfg = Config::parse(&format!(
        "control = {:?}\n{text}",
        control.to_str().unwrap()
    ))
    .unwrap();
    let d = Daemon::bind_with_clock(&cfg, clock.map(|c| Box::new(c) as _)).unwrap();
    let addrs = d.local_addrs();
    Up {
        running: Some(d.spawn()),
        addrs,
        control,
    }
}

fn server() -> Up {
    let s = start(
        "listen = [\"127.0.0.1:0\"]\nallow = [\"127.0.0.0/8\"]\n[ratelimit]\nburst = 64\ninterval = -4\n",
        None,
    );
    let ok = s.ask(&Request::Offer(OfferRequest {
        made: Made::now().unwrap(),
        leap: "none".into(),
        stratum: 1,
        precision: -24,
        root_delay_s: 0.0,
        root_dispersion_s: 1e-6,
        reference_id: "GNSS".into(),
        reference_age_s: 0.5,
        dispersion_rate: 15e-6,
        valid_for_s: 90.0,
    }));
    assert_eq!(ok["ok"], true, "{ok}");
    s
}

fn wait_for(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed() < limit {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
fn a_client_follows_two_loopback_servers_and_steps_once() {
    let (a, b) = (server(), server());
    let clock = VirtualClock::new(0.3);
    let c = start(
        &format!(
            "[client]\nservers = [\"{}\", \"{}\"]\nminpoll = 4\n",
            a.addrs[0], b.addrs[0]
        ),
        Some(clock.clone()),
    );
    // The burst (8 requests, 2 s apart) gives the first update, the next
    // polls (16 s) the next; the servo decides on its second reading.
    assert!(
        wait_for(Duration::from_secs(80), || clock
            .0
            .lock()
            .unwrap()
            .steps
            .len()
            == 1),
        "no step: {} {}",
        c.ask(&Request::Tracking),
        c.ask(&Request::Sources)
    );
    let step = clock.0.lock().unwrap().steps[0];
    assert!((step + 300_000_000).abs() < 5_000_000, "stepped {step} ns");
    assert!(
        clock.offset_ns().abs() < 5e6,
        "{} ns after the step",
        clock.offset_ns()
    );
    let t = c.ask(&Request::Tracking);
    assert_eq!(t["ok"], true);
    assert_eq!(t["steer"], "virtual");
    let d = t["clock_minus_system_s"].as_f64().unwrap();
    // Stepped onto the servers' time, which is this machine's.
    assert!(
        d.abs() < 0.005,
        "the virtual clock is {d} s from the system's"
    );
    assert_eq!(t["last"]["stratum"], 2, "{t}");
    // The step reset both sources (RFC 5905 section 11.2.3); the next
    // poll reaches them again.
    let reached = || {
        let s = c.ask(&Request::Sources);
        let list = s["sources"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        list.iter()
            .all(|x| x["kind"] == "server" && x["reach"].as_u64().unwrap() > 0)
    };
    assert!(wait_for(Duration::from_secs(40), reached));
    // A virtual clock is never offered: the server half is not synchronised.
    assert_eq!(c.ask(&Request::State)["synchronised"], false);
    drop(c);
}

#[test]
fn a_gated_reference_clock_counts_only_while_granted() {
    let clock = VirtualClock::new(0.0);
    let c = start(
        "[client]\n[[refclock]]\nreference_id = \"GNSS\"\ninterval_s = 1\n",
        Some(clock.clone()),
    );
    let sample = |c: &Up| {
        c.ask(&Request::Refclock(RefclockSample {
            made: Made::now().unwrap(),
            reference_id: "GNSS".into(),
            offset_s: 0.000_2,
            error_s: 1e-7,
            leap: "none".into(),
        }))
    };
    for _ in 0..4 {
        assert_eq!(sample(&c)["ok"], true);
        std::thread::sleep(Duration::from_millis(50));
    }
    let t = c.ask(&Request::Tracking);
    assert!(t["last"].is_null(), "not granted: {t}");
    let g = c.ask(&Request::Grant(Grant {
        made: Made::now().unwrap(),
        reference_id: "GNSS".into(),
        for_s: 90.0,
    }));
    assert_eq!(g["ok"], true);
    for _ in 0..8 {
        sample(&c);
        std::thread::sleep(Duration::from_millis(50));
    }
    let t = c.ask(&Request::Tracking);
    assert_eq!(t["last"]["stratum"], 1, "{t}");
    assert_eq!(t["last"]["reference_id"], "GNSS");
    // The state is never without its error.
    let said = t["summary"].as_str().unwrap();
    assert!(said.starts_with(t["state"].as_str().unwrap()), "{said}");
    // After one reading it is not known; the largest it can be is.
    assert!(t["estimated_error_s"].is_null() && t["max_error_s"].as_f64() > Some(0.0));
    assert!(said.contains("estimated error not known, at most"), "{t}");
    // Revoked: no further update.
    let n = t["updates"].as_u64().unwrap();
    c.ask(&Request::Grant(Grant {
        made: Made::now().unwrap(),
        reference_id: "GNSS".into(),
        for_s: 0.0,
    }));
    for _ in 0..4 {
        sample(&c);
    }
    assert_eq!(c.ask(&Request::Tracking)["updates"].as_u64().unwrap(), n);
    // Unknown names and bad values are refused.
    let bad = c.ask(&Request::Refclock(RefclockSample {
        made: Made::now().unwrap(),
        reference_id: "PPS".into(),
        offset_s: 0.0,
        error_s: 0.0,
        leap: "none".into(),
    }));
    assert_eq!(bad["ok"], false);
    let bad = c.ask(&Request::Grant(Grant {
        made: Made::now().unwrap(),
        reference_id: "GNSS".into(),
        for_s: 1e9,
    }));
    assert_eq!(bad["ok"], false);
}

/// One server, 5000 s from the clock: it may not set any date by itself,
/// unless the settings say so.
#[test]
fn one_server_may_ask_for_a_large_first_step_only_if_told_so() {
    let run = |extra: &str, wait_s: u64| {
        let a = server();
        let clock = VirtualClock::new(-5000.0);
        let c = start(
            &format!(
                "[client]\nservers = [\"{}\"]\nminpoll = 4\n{extra}",
                a.addrs[0]
            ),
            Some(clock.clone()),
        );
        let stepped = wait_for(Duration::from_secs(wait_s), || {
            !clock.0.lock().unwrap().steps.is_empty()
        });
        (stepped, c.ask(&Request::Tracking)["last_miss"].clone())
    };
    // The step takes a second reading. That is a poll after the burst, and
    // where the poll falls is random, and a slow answer is not used: 23 to
    // 90 s on a busy machine.
    let told = std::thread::spawn(move || run("first_step_any = true\n", 180));
    let (stepped, miss) = run("", 45);
    assert!(!stepped);
    assert!(miss.as_str().unwrap().starts_with("Panic"), "{miss}");
    assert!(told.join().unwrap().0);
}

/// A driver that keeps a reading for ever, and one that fails: the daemon
/// answers, says so, and stops.
#[test]
fn a_device_that_hangs_or_fails_holds_nothing_up() {
    use anyway_ntpd::daemon::Daemon;
    let control = control_path();
    let cfg = Config::parse(&format!(
        "control = {control:?}\n[client]\n[[refclock]]\nreference_id = \"GNSS\"\nphc = \"/dev/none\"\nerror_s = 1e-6\ngated = false\n"
    ))
    .unwrap();
    let device = cfg.client.as_ref().unwrap().devices[0].clone();
    let (reading, hung) = std::sync::mpsc::channel();
    let daemon = Daemon::bind(&cfg).unwrap().reading(device, move || {
        let reading = reading.clone();
        Ok(Box::new(move || {
            let _ = reading.send(());
            loop {
                std::thread::park();
            }
        }))
    });
    let running = daemon.spawn();
    hung.recv_timeout(Duration::from_secs(5)).unwrap();
    let t = Instant::now();
    let r = control::ask(&control, &Request::Sources).unwrap();
    assert_eq!(r["sources"][0]["unfit"], "NoData", "{r}");
    // Nobody else may feed a clock that is read here.
    let fed = control::ask(
        &control,
        &Request::Refclock(RefclockSample {
            made: Made::now().unwrap(),
            reference_id: "GNSS".into(),
            offset_s: 0.0,
            error_s: 1e-7,
            leap: "none".into(),
        }),
    )
    .unwrap();
    assert!(
        fed["error"].as_str().unwrap().contains("read here"),
        "{fed}"
    );
    running.stop();
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
}
