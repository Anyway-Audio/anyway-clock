// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Faults an independent review of the server found, kept as tests.
//! Loopback; the wildcard tests run in a network namespace of their own,
//! where only its loopback exists.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, UdpSocket};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyway_ntp::packet::{Leap, Packet, ReferenceId};
use anyway_ntpd::config::Config;
use anyway_ntpd::control::{self, Made, OfferRequest, Request};
use anyway_ntpd::daemon::{Daemon, Running};
use anyway_ntpd::discipline::{SteeredClock, VirtualClock};

static N: AtomicU32 = AtomicU32::new(0);

fn control_path() -> PathBuf {
    let n = N.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("review-{}-{n}.sock", std::process::id()))
}

struct Up {
    running: Option<Running>,
    addrs: Vec<SocketAddr>,
    control: PathBuf,
}

impl Drop for Up {
    fn drop(&mut self) {
        if let Some(r) = self.running.take() {
            r.stop();
        }
    }
}

fn config(listen: &str, control: &Path) -> Config {
    Config::parse(&format!(
        "listen = {listen}\nallow = [\"127.0.0.0/8\", \"::1\"]\ncontrol = {control:?}\n"
    ))
    .unwrap()
}

fn start(listen: &str) -> Up {
    let control = control_path();
    let d = Daemon::bind(&config(listen, &control)).unwrap();
    Up {
        addrs: d.local_addrs(),
        running: Some(d.spawn()),
        control,
    }
}

fn offer() -> OfferRequest {
    OfferRequest {
        made: Made::now().unwrap(),
        leap: "none".into(),
        stratum: 1,
        precision: -24,
        root_delay_s: 0.0,
        root_dispersion_s: 1e-6,
        reference_id: "GNSS".into(),
        reference_age_s: 0.5,
        dispersion_rate: 1e-8,
        valid_for_s: 60.0,
    }
}

/// One request from `from` to `to`; the answer, wherever it came from.
fn raw(from: &str, to: SocketAddr) -> (Packet, SocketAddr) {
    let s = UdpSocket::bind(from).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (_, p) = anyway_ntp::Request::new(
        anyway_ntp::net::nonce().unwrap(),
        anyway_ntp::Timestamp::now(),
        6,
    );
    s.send_to(&p.encode().unwrap(), to).unwrap();
    let mut buf = [0u8; 256];
    let (n, who) = s.recv_from(&mut buf).unwrap();
    (Packet::decode(&buf[..n]).unwrap(), who)
}

fn assert_init(p: &Packet) {
    assert_eq!(
        (p.header.leap, p.header.stratum, p.header.reference_id),
        (Leap::Unknown, 0, ReferenceId(*b"INIT")),
        "{:?}",
        p.header
    );
}

/// Runs `body` in a network namespace of its own with only a loopback.
/// Where the host does not allow one: skipped, or failed when
/// `ANYWAY_NETNS=require`.
fn isolated(name: &str, body: fn()) {
    const INSIDE: &str = "ANYWAY_NETNS_INSIDE";
    if std::env::var_os(INSIDE).is_some() {
        assert!(
            Command::new("ip")
                .args(["link", "set", "lo", "up"])
                .status()
                .unwrap()
                .success()
        );
        return body();
    }
    let unshare = || {
        let mut c = Command::new("unshare");
        c.args(["--user", "--map-root-user", "--net", "--"]);
        c
    };
    if !unshare()
        .arg("true")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        assert!(
            std::env::var("ANYWAY_NETNS").as_deref() != Ok("require"),
            "no unprivileged network namespaces here"
        );
        eprintln!("skipped: no unprivileged network namespaces here");
        return;
    }
    let ok = unshare()
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(INSIDE, "1")
        .status()
        .unwrap()
        .success();
    assert!(ok, "{name} failed in its namespace");
}

#[test]
fn stratum_16_goes_out_as_not_synchronised() {
    let up = start("[\"127.0.0.1:0\"]");
    for stratum in [16, 200] {
        let mut o = offer();
        o.stratum = stratum;
        control::ask(&up.control, &Request::Offer(o)).unwrap();
        assert_init(&raw("127.0.0.1:0", up.addrs[0]).0);
    }
}

#[test]
fn a_hopeless_root_dispersion_goes_out_as_not_synchronised() {
    let up = start("[\"127.0.0.1:0\"]");
    let mut o = offer();
    o.root_dispersion_s = 1000.0;
    control::ask(&up.control, &Request::Offer(o)).unwrap();
    assert_init(&raw("127.0.0.1:0", up.addrs[0]).0);
}

#[test]
fn a_lease_past_ninety_seconds_is_refused() {
    let up = start("[\"127.0.0.1:0\"]");
    let mut o = offer();
    o.valid_for_s = 91.0;
    let a = control::ask(&up.control, &Request::Offer(o)).unwrap();
    assert_eq!(a["ok"], false, "{a}");
}

#[test]
fn the_documented_wildcard_pair_binds_and_answers_from_the_address_asked() {
    isolated(
        "the_documented_wildcard_pair_binds_and_answers_from_the_address_asked",
        || {
            let up = start("[\"0.0.0.0:123\", \"[::]:123\"]");
            control::ask(&up.control, &Request::Offer(offer())).unwrap();
            for (from, to) in [
                ("127.0.0.1:0", "127.0.0.1:123"),
                ("127.0.0.1:0", "127.0.0.2:123"),
                ("[::1]:0", "[::1]:123"),
            ] {
                let to: SocketAddr = to.parse().unwrap();
                let (p, who) = raw(from, to);
                assert_eq!(p.header.stratum, 1);
                assert_eq!(who, to, "answered from another address");
            }
        },
    );
}

#[test]
fn a_slow_control_peer_blocks_nobody() {
    let up = start("[\"127.0.0.1:0\"]");
    control::ask(&up.control, &Request::Offer(offer())).unwrap();
    // Connected, half a line sent, then a byte now and then.
    let mut slow: Vec<UnixStream> = (0..40)
        .map(|_| {
            let mut s = UnixStream::connect(&up.control).unwrap();
            s.write_all(b"{\"comm").unwrap();
            s
        })
        .collect();
    let dripping = slow[0].try_clone().unwrap();
    let t = Instant::now();
    let drip = std::thread::spawn(move || {
        while t.elapsed() < Duration::from_secs(4) {
            if (&dripping).write_all(b" ").is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });
    let a = control::ask(&up.control, &Request::Withdraw).unwrap();
    assert_eq!(a["ok"], true);
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert_init(&raw("127.0.0.1:0", up.addrs[0]).0);
    // The deadline is on the whole request, not on each byte.
    let mut line = String::new();
    slow[0]
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let _ = BufReader::new(&mut slow[0]).read_line(&mut line);
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    drip.join().unwrap();
    let t = Instant::now();
    drop(up);
    assert!(
        t.elapsed() < Duration::from_secs(1),
        "stop: {:?}",
        t.elapsed()
    );
}

#[test]
fn a_long_control_line_is_cut_off_while_it_is_read() {
    let up = start("[\"127.0.0.1:0\"]");
    let mut s = UnixStream::connect(&up.control).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(1))).unwrap();
    let chunk = [b' '; 65_536];
    let mut sent = 0;
    while sent < 64 << 20 {
        match s.write(&chunk) {
            Ok(n) => sent += n,
            Err(_) => break,
        }
    }
    // The limit, and what the kernel's socket buffers hold.
    assert!(sent < 2 << 20, "the daemon read {sent} bytes of one line");
    assert_eq!(
        control::ask(&up.control, &Request::State).unwrap()["ok"],
        true
    );
}

/// A client with a global address asks a link-local one: the answer has
/// to name the interface.
#[test]
fn a_link_local_address_answers_a_global_one() {
    isolated("a_link_local_address_answers_a_global_one", || {
        let ip = |args: &str| {
            let o = Command::new("ip").args(args.split(' ')).output().unwrap();
            assert!(o.status.success(), "ip {args}: {o:?}");
            String::from_utf8(o.stdout).unwrap()
        };
        ip("link add name a0 type dummy");
        ip("-6 addr add fe80::1/64 dev a0 nodad");
        ip("-6 addr add 2001:db8::1/64 dev a0 nodad");
        ip("link set a0 up");
        let index: u32 = ip("-o link show a0")
            .split(':')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let control = control_path();
        let cfg = Config::parse(&format!(
            "listen = [\"[::]:123\"]\nallow = [\"2001:db8::/64\"]\ncontrol = {control:?}\n"
        ))
        .unwrap();
        let up = Up {
            running: Some(Daemon::bind(&cfg).unwrap().spawn()),
            addrs: Vec::new(),
            control,
        };
        control::ask(&up.control, &Request::Offer(offer())).unwrap();
        let to = std::net::SocketAddrV6::new("fe80::1".parse().unwrap(), 123, 0, index);
        let (p, who) = raw("[2001:db8::1]:0", to.into());
        assert_eq!(p.header.stratum, 1);
        assert_eq!(who.ip(), *to.ip());
    });
}

#[test]
fn asking_a_daemon_that_never_answers_ends() {
    let path = control_path();
    let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let p = path.clone();
    std::thread::spawn(move || tx.send(control::ask(&p, &Request::State).is_err()));
    let r = rx.recv_timeout(Duration::from_secs(10));
    drop(l);
    let _ = std::fs::remove_file(&path);
    assert_eq!(r, Ok(true));
}

#[test]
fn a_file_that_is_not_a_socket_is_left_alone() {
    let path = control_path();
    std::fs::write(&path, b"precious").unwrap();
    assert!(Daemon::bind(&config("[\"127.0.0.1:0\"]", &path)).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"precious");
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn an_offer_made_before_a_step_a_suspend_or_long_ago_is_refused() {
    let up = start("[\"127.0.0.1:0\"]");
    for edit in [
        // The system clock stepped back an hour since.
        (|m: &mut Made| m.wall_minus_boot_ns += 3_600_000_000_000) as fn(&mut Made),
        // Ten seconds of suspend since.
        |m| m.suspended_ns -= 10_000_000_000,
        // Held up in a queue past its lease.
        |m| m.boot_s -= 61.0,
        // Of another boot.
        |m| m.boot_s += 1e6,
    ] {
        let mut o = offer();
        edit(&mut o.made);
        let a = control::ask(&up.control, &Request::Offer(o)).unwrap();
        assert_eq!(a["ok"], false, "{a}");
        assert_init(&raw("127.0.0.1:0", up.addrs[0]).0);
    }
}

#[test]
fn an_offer_made_before_a_withdrawal_does_not_undo_it() {
    let up = start("[\"127.0.0.1:0\"]");
    let late = offer();
    control::ask(&up.control, &Request::Withdraw).unwrap();
    let a = control::ask(&up.control, &Request::Offer(late)).unwrap();
    assert_eq!(a["ok"], false, "{a}");
    assert_init(&raw("127.0.0.1:0", up.addrs[0]).0);
}

#[test]
fn stopping_leaves_another_daemons_socket() {
    let mut up = start("[\"127.0.0.1:0\"]");
    std::fs::remove_file(&up.control).unwrap();
    let theirs = std::os::unix::net::UnixListener::bind(&up.control).unwrap();
    up.running.take().unwrap().stop();
    assert!(up.control.exists());
    drop(theirs);
    std::fs::remove_file(&up.control).unwrap();
}

/// The clock is taken over last: every socket is bound by then, and
/// nothing is left behind when it cannot be. (No test takes the system
/// clock over: this one stands in for it.)
#[test]
fn the_clock_is_taken_over_only_once_everything_is_bound() {
    let control = control_path();
    let text = |listen: &str| {
        format!(
            "listen = [\"{listen}\"]\ncontrol = {control:?}\n[client]\nservers = [\"127.0.0.1:9\"]\nsteer = \"system\"\nbench_steer_system = true\n"
        )
    };
    // The port is another's: never asked for the clock. (On a loopback
    // address of its own, where there are more than one: the port is given
    // back below, and a test that runs beside this one could get it.)
    let own = if cfg!(target_os = "linux") {
        "127.0.0.77:0"
    } else {
        "127.0.0.1:0"
    };
    let theirs = UdpSocket::bind(own).unwrap();
    let addr = theirs.local_addr().unwrap().to_string();
    let r = Daemon::bind_taking(&Config::parse(&text(&addr)).unwrap(), || {
        panic!("the clock was taken before the sockets")
    });
    assert_eq!(r.err().unwrap().kind(), std::io::ErrorKind::AddrInUse);
    drop(theirs);
    given_back(&addr);
    // Bound, and then the clock is refused: all is given back.
    let r = Daemon::bind_taking(&Config::parse(&text(&addr)).unwrap(), || {
        assert!(UdpSocket::bind(&addr).is_err(), "not bound yet");
        assert!(control.exists());
        Err(std::io::Error::other("chronyd has it"))
    });
    assert!(r.is_err());
    assert!(!control.exists());
    given_back(&addr);
}

/// `addr` can be bound again, soon: a program that a test beside this one
/// starts holds a copy of every open socket between its fork and its exec.
fn given_back(addr: &str) {
    let t = Instant::now();
    while let Err(e) = UdpSocket::bind(addr) {
        assert!(t.elapsed() < Duration::from_secs(5), "{addr}: {e}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn another_steerer_or_not_knowing_refuses_the_system_clock() {
    use anyway_ntpd::daemon::steer_refusal;
    let why = steer_refusal(&[(12, "chronyd".into())], None).unwrap();
    assert!(why.contains("chronyd (pid 12)"), "{why}");
    assert!(steer_refusal(&[], Some("/proc hides processes")).is_some());
    assert_eq!(steer_refusal(&[], None), None);
}

/// One that starts later has the clock: this one stops, and does not
/// write to the clock again.
#[test]
fn another_steerer_that_starts_later_gets_the_clock() {
    let cfg = Config::parse(&format!(
        "control = {:?}\n[client]\nservers = [\"127.0.0.1:9\"]\n",
        control_path()
    ))
    .unwrap();
    let clock = VirtualClock::new(1_000.0);
    let mut theirs = clock.clone();
    let mut looks = 0;
    let daemon = Daemon::bind_with_clock(&cfg, Some(Box::new(clock.clone())))
        .unwrap()
        .watching(Duration::from_millis(50), move || {
            looks += 1;
            if looks < 3 {
                return Ok(Vec::new());
            }
            theirs.set_frequency_ppb(77_000.0)?;
            Ok(vec![(12, "chronyd".into())])
        });
    let never = std::sync::atomic::AtomicBool::new(false);
    let t = Instant::now();
    daemon.spawn().wait(&never);
    assert!(t.elapsed() < Duration::from_secs(10));
    assert_eq!(clock.frequency_ppb().unwrap(), 77_000.0);
}

/// The program itself, stopped as systemd stops it.
#[test]
fn sigterm_leaves_the_clock_at_a_frequency_and_removes_the_socket() {
    let control = control_path();
    let file = control.with_extension("toml");
    std::fs::write(
        &file,
        format!("control = {control:?}\n[client]\nservers = [\"127.0.0.1:9\"]\n"),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_anyway-ntpd"))
        .args(["run", "--config"])
        .arg(&file)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let t = Instant::now();
    while control::ask(&control, &Request::State).is_err() {
        assert!(t.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(50));
    }
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("the clock is left at 0 ppb"), "{said}");
    assert!(!control.exists());
    std::fs::remove_file(file).unwrap();
}
