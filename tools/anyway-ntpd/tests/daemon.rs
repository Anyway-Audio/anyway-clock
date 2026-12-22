// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The daemon over loopback: bound to 127.0.0.1 (and ::1 when the host
//! has it) on ports the kernel picks, its control socket under Cargo's
//! test directory, queried with `anyway_ntp::net`. Nothing is served on
//! a real interface and no clock is touched.

use std::net::{SocketAddr, UdpSocket};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyway_ntp::client::Reject;
use anyway_ntp::net::{self, QueryError, QueryOptions};
use anyway_ntp::packet::ReferenceId;
use anyway_ntpd::config::Config;
use anyway_ntpd::control::{self, Made, OfferRequest, Request};
use anyway_ntpd::daemon::{Daemon, Running};
use serde_json::Value;

static N: AtomicU32 = AtomicU32::new(0);

fn control_path() -> PathBuf {
    let n = N.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("ntpd-{}-{n}.sock", std::process::id()))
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

fn start(extra: &str) -> Up {
    let control = control_path();
    let cfg = Config::parse(&format!(
        "listen = [\"127.0.0.1:0\"]\nallow = [\"127.0.0.0/8\", \"::1\"]\ncontrol = {:?}\n{extra}",
        control.to_str().unwrap()
    ))
    .unwrap();
    let d = Daemon::bind(&cfg).unwrap();
    let addrs = d.local_addrs();
    Up {
        running: Some(d.spawn()),
        addrs,
        control,
    }
}

fn opts() -> QueryOptions {
    QueryOptions {
        timeout: Duration::from_millis(1500),
        poll: 6,
        precision: net::measure_precision(),
    }
}

fn locked(valid_for_s: f64) -> Request {
    Request::Offer(OfferRequest {
        made: Made::now().unwrap(),
        leap: "none".into(),
        stratum: 1,
        precision: -24,
        root_delay_s: 0.0,
        root_dispersion_s: 1e-6,
        reference_id: "GNSS".into(),
        reference_age_s: 0.5,
        dispersion_rate: 1e-8,
        valid_for_s,
    })
}

#[test]
fn not_synchronised_until_offered_then_stratum_1_then_the_lease_runs_out() {
    let up = start("");
    let addr = up.addrs[0];
    let e = net::query(addr, opts()).unwrap_err();
    assert!(
        matches!(e, QueryError::Rejected(Reject::Kiss(c)) if c == ReferenceId(*b"INIT")),
        "{e}"
    );
    assert_eq!(up.ask(&Request::State)["synchronised"], false);

    assert_eq!(up.ask(&locked(1.0))["ok"], true);
    let r = net::query(addr, opts()).unwrap();
    assert_eq!(r.stratum, 1);
    assert_eq!(r.reference_id, ReferenceId(*b"GNSS"));
    let m = r.measurement;
    assert!(
        m.offset_s.abs() <= m.delay_s / 2.0 + m.dispersion_s + 1e-6,
        "{r:?}"
    );
    assert!(r.root_dispersion_s >= 1e-6);
    // The reference time is half a second before the offer.
    let age = r.timestamps.t3.since(r.reference_time).to_seconds();
    assert!((0.5..1.6).contains(&age), "{age}");
    let state = up.ask(&Request::State);
    assert_eq!(state["synchronised"], true);
    assert_eq!(state["reference_id"], "GNSS");

    // Not renewed: after a second, not synchronised again.
    std::thread::sleep(Duration::from_millis(1200));
    let e = net::query(addr, opts()).unwrap_err();
    assert!(matches!(e, QueryError::Rejected(Reject::Kiss(_))), "{e}");

    let stats = up.ask(&Request::Serverstats);
    assert_eq!(stats["answered"], 3);
    assert_eq!(stats["unsynchronised"], 2);
    assert_eq!(stats["kernel_stamps"], 3, "{stats}");
    assert_eq!(stats["user_stamps"], 0);
    let clients = up.ask(&Request::Clients);
    assert_eq!(clients["clients"][0]["address"], "127.0.0.1");
    assert_eq!(clients["clients"][0]["hits"], 3);
}

#[test]
fn a_withdrawn_offer_ends_at_once() {
    let up = start("");
    up.ask(&locked(90.0));
    assert!(net::query(up.addrs[0], opts()).is_ok());
    assert_eq!(up.ask(&Request::Withdraw)["ok"], true);
    assert!(matches!(
        net::query(up.addrs[0], opts()),
        Err(QueryError::Rejected(Reject::Kiss(_)))
    ));
}

#[test]
fn a_bad_offer_is_refused_and_says_why() {
    let up = start("");
    let mut bad = match locked(90.0) {
        Request::Offer(o) => o,
        _ => unreachable!(),
    };
    bad.dispersion_rate = -1.0;
    let a = up.ask(&Request::Offer(bad));
    assert_eq!(a["ok"], false);
    assert!(
        a["error"].as_str().unwrap().contains("dispersion rate"),
        "{a}"
    );
    // Garbage on the control socket gets an error line, not a hang.
    use std::io::{BufRead, BufReader, Write};
    let mut s = std::os::unix::net::UnixStream::connect(&up.control).unwrap();
    s.write_all(b"not json\n").unwrap();
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).unwrap();
    assert!(line.contains("\"ok\":false"), "{line}");
}

#[test]
fn a_network_not_allowed_gets_nothing() {
    let control = control_path();
    let cfg = Config::parse(&format!(
        "listen = [\"127.0.0.1:0\"]\nallow = [\"192.0.2.0/24\"]\ncontrol = {:?}\n",
        control.to_str().unwrap()
    ))
    .unwrap();
    let d = Daemon::bind(&cfg).unwrap();
    let addr = d.local_addrs()[0];
    let up = Up {
        running: Some(d.spawn()),
        addrs: vec![addr],
        control,
    };
    up.ask(&locked(90.0));
    let e = net::query(
        addr,
        QueryOptions {
            timeout: Duration::from_millis(400),
            ..opts()
        },
    )
    .unwrap_err();
    assert!(matches!(e, QueryError::Timeout { .. }), "{e}");
    let stats = up.ask(&Request::Serverstats);
    assert_eq!(
        (stats["denied"].as_u64(), stats["answered"].as_u64()),
        (Some(1), Some(0))
    );
}

#[test]
fn a_flood_is_rate_limited() {
    let up = start("[ratelimit]\ninterval = 6\nburst = 2\nleak = 4\n");
    up.ask(&locked(90.0));
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let (_, p) = anyway_ntp::Request::new(net::nonce().unwrap(), anyway_ntp::Timestamp::now(), 6);
    let bytes = p.encode().unwrap();
    for _ in 0..12 {
        s.send_to(&bytes, up.addrs[0]).unwrap();
    }
    let mut buf = [0u8; 256];
    let mut answers = 0;
    while s.recv(&mut buf).is_ok() {
        answers += 1;
    }
    let stats = up.ask(&Request::Serverstats);
    let answered = stats["answered"].as_u64().unwrap();
    let limited = stats["rate_limited"].as_u64().unwrap();
    assert_eq!(answered + limited, 12, "{stats}");
    assert_eq!(answers, answered);
    // Two in the burst; one in 16 of the rest leaks.
    assert!((2..=6).contains(&answered), "{stats}");
}

#[test]
fn dual_stack_when_the_host_has_ipv6() {
    if UdpSocket::bind("[::1]:0").is_err() {
        eprintln!("no IPv6 loopback here: skipped");
        return;
    }
    let control = control_path();
    let cfg = Config::parse(&format!(
        "listen = [\"127.0.0.1:0\", \"[::1]:0\"]\nallow = [\"127.0.0.0/8\", \"::1\"]\ncontrol = {:?}\n",
        control.to_str().unwrap()
    ))
    .unwrap();
    let d = Daemon::bind(&cfg).unwrap();
    let addrs = d.local_addrs();
    let up = Up {
        running: Some(d.spawn()),
        addrs,
        control,
    };
    up.ask(&locked(90.0));
    for a in &up.addrs {
        assert_eq!(net::query(*a, opts()).unwrap().stratum, 1, "{a}");
    }
}

#[test]
fn the_control_socket_is_owner_and_group_only_and_not_shared() {
    let up = start("");
    let mode = std::fs::metadata(&up.control).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o660);
    // A second daemon on the same control socket is refused.
    let cfg = Config::parse(&format!(
        "listen = [\"127.0.0.1:0\"]\ncontrol = {:?}\n",
        up.control.to_str().unwrap()
    ))
    .unwrap();
    let e = Daemon::bind(&cfg).err().expect("refused");
    assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse);
    // A stale socket file (no daemon behind it) is replaced.
    let stale = control_path();
    let _ = std::os::unix::net::UnixListener::bind(&stale).unwrap();
    let cfg = Config::parse(&format!(
        "listen = [\"127.0.0.1:0\"]\ncontrol = {:?}\n",
        stale.to_str().unwrap()
    ))
    .unwrap();
    Daemon::bind(&cfg).unwrap().spawn().stop();
}
