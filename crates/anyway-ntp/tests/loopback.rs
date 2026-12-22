// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A client exchange over loopback: a test responder on 127.0.0.1 (or ::1)
//! built on `server::reply`, and `net::query` against it. Nothing leaves
//! the host and the system clock is only read.

use std::net::{SocketAddr, UdpSocket};
use std::thread;
use std::time::Duration;

use anyway_ntp::client::Reject;
use anyway_ntp::net::{self, QueryError, QueryOptions};
use anyway_ntp::packet::{Leap, Packet, ReferenceId};
use anyway_ntp::server::{self, ServerState};
use anyway_ntp::time::{Interval, Timestamp};

/// What the responder does with each request.
#[derive(Clone, Copy)]
enum Behaviour {
    /// Answer with its clock `skew_s` ahead of the system clock.
    Answer { skew_s: f64 },
    /// Send a datagram that is not an answer first (a wrong origin), then
    /// the real answer.
    ForgeryFirst,
    /// Send garbage first, then the real answer.
    GarbageFirst,
    /// Kiss-o'-Death RATE.
    Kiss,
    /// Say nothing.
    Silent,
}

/// The responder's clock is the system clock plus `skew`; it was last
/// set a second ago on that clock.
fn state_at(skew: Interval) -> ServerState {
    ServerState {
        leap: Leap::None,
        stratum: 1,
        precision: -20,
        root_delay_s: 0.0,
        root_dispersion_s: 0.000_05,
        reference_id: ReferenceId::from_ascii("GNSS").unwrap(),
        reference_time: Timestamp::now().add(skew).add(Interval::from_seconds(-1.0)),
    }
}

fn state() -> ServerState {
    state_at(Interval(0))
}

/// A responder on `bind` that handles one request, then stops.
fn responder(bind: &str, behaviour: Behaviour) -> Option<(SocketAddr, thread::JoinHandle<()>)> {
    let socket = UdpSocket::bind(bind).ok()?;
    let addr = socket.local_addr().unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let handle = thread::spawn(move || {
        let mut buf = [0u8; 1024];
        let Ok((n, from)) = socket.recv_from(&mut buf) else {
            return;
        };
        let skew = match behaviour {
            Behaviour::Answer { skew_s } => Interval::from_seconds(skew_s),
            _ => Interval(0),
        };
        let rx = Timestamp::now().add(skew);
        let request = Packet::decode(&buf[..n]).expect("the client's request reads");
        assert!(request.extensions.is_empty() && request.mac.is_none());
        let answer = match behaviour {
            Behaviour::Silent => return,
            Behaviour::Kiss => server::kiss(&request, ReferenceId(*b"RATE")).unwrap(),
            _ => server::reply(&request, rx, &state_at(skew), Timestamp::now().add(skew)).unwrap(),
        };
        match behaviour {
            Behaviour::ForgeryFirst => {
                let mut forged = answer.clone();
                forged.header.origin = Timestamp::from_bits(answer.header.origin.to_bits() ^ 0xFF);
                forged.header.transmit = forged.header.transmit.add(Interval::from_seconds(100.0));
                socket.send_to(&forged.encode().unwrap(), from).unwrap();
            }
            Behaviour::GarbageFirst => {
                socket.send_to(&[0x24; 20], from).unwrap();
            }
            _ => {}
        }
        socket.send_to(&answer.encode().unwrap(), from).unwrap();
    });
    Some((addr, handle))
}

/// Whether an offset measured on one machine's clock is `skew_s` as far as
/// the exchange can tell: the error of an offset is at most half the round
/// trip (RFC 5905 section 8), whatever the load.
fn measures(m: &anyway_ntp::onwire::Measurement, skew_s: f64) -> bool {
    (m.offset_s - skew_s).abs() <= m.delay_s / 2.0 + m.dispersion_s + 1e-6
}

fn opts() -> QueryOptions {
    QueryOptions {
        timeout: Duration::from_secs(2),
        poll: 6,
        precision: net::measure_precision(),
    }
}

#[test]
fn the_same_clock_measures_near_zero_over_ipv4_loopback() {
    let (addr, h) = responder("127.0.0.1:0", Behaviour::Answer { skew_s: 0.0 }).unwrap();
    let r = net::query(addr, opts()).unwrap();
    h.join().unwrap();
    let m = r.measurement;
    // Same clock on both ends: the offset is the asymmetry of two thread
    // wake-ups.
    assert!(measures(&m, 0.0), "{m:?}");
    assert!(m.delay_s >= 0.0, "{m:?}");
    assert!(m.dispersion_s > 0.0 && m.dispersion_s < 1e-3, "{m:?}");
    assert_eq!(r.stratum, 1);
    assert_eq!(r.reference_id.ascii(), Some("GNSS"));
    assert!(r.root_distance_s() >= m.delay_s / 2.0);
}

#[test]
fn a_server_ahead_by_half_a_second_is_measured_so() {
    let (addr, h) = responder("127.0.0.1:0", Behaviour::Answer { skew_s: 0.5 }).unwrap();
    let r = net::query(addr, opts()).unwrap();
    h.join().unwrap();
    assert!(measures(&r.measurement, 0.5), "{r:?}");
}

#[test]
fn a_server_behind_is_measured_so() {
    let (addr, h) = responder("127.0.0.1:0", Behaviour::Answer { skew_s: -2.25 }).unwrap();
    let r = net::query(addr, opts()).unwrap();
    h.join().unwrap();
    assert!(measures(&r.measurement, -2.25), "{r:?}");
}

#[test]
fn ipv6_loopback_too_when_the_host_has_it() {
    let Some((addr, h)) = responder("[::1]:0", Behaviour::Answer { skew_s: 0.0 }) else {
        eprintln!("no IPv6 loopback here: skipped");
        return;
    };
    let r = net::query(addr, opts()).unwrap();
    h.join().unwrap();
    assert!(measures(&r.measurement, 0.0), "{r:?}");
}

#[test]
fn a_forged_answer_is_passed_over_for_the_real_one() {
    let (addr, h) = responder("127.0.0.1:0", Behaviour::ForgeryFirst).unwrap();
    let r = net::query(addr, opts()).unwrap();
    h.join().unwrap();
    assert!(
        measures(&r.measurement, 0.0),
        "the forgery's 100 s was not taken: {r:?}"
    );
}

#[test]
fn garbage_is_passed_over_for_the_real_answer() {
    let (addr, h) = responder("127.0.0.1:0", Behaviour::GarbageFirst).unwrap();
    assert!(net::query(addr, opts()).is_ok());
    h.join().unwrap();
}

#[test]
fn a_kiss_of_death_comes_back_as_a_refusal() {
    let (addr, h) = responder("127.0.0.1:0", Behaviour::Kiss).unwrap();
    let e = net::query(addr, opts()).unwrap_err();
    h.join().unwrap();
    assert!(
        matches!(e, QueryError::Rejected(Reject::Kiss(code)) if code.ascii() == Some("RATE")),
        "{e}"
    );
}

#[test]
fn silence_is_a_timeout() {
    let (addr, h) = responder("127.0.0.1:0", Behaviour::Silent).unwrap();
    let e = net::query(
        addr,
        QueryOptions {
            timeout: Duration::from_millis(300),
            ..opts()
        },
    )
    .unwrap_err();
    h.join().unwrap();
    assert!(matches!(e, QueryError::Timeout { ignored: 0 }), "{e}");
}

#[test]
fn each_query_uses_a_fresh_source_port() {
    // RFC 9109 section 4: the responder sees two different ports.
    let mut ports = Vec::new();
    for _ in 0..2 {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let h = thread::spawn(move || {
            let mut buf = [0u8; 1024];
            let (n, from) = socket.recv_from(&mut buf).unwrap();
            let req = Packet::decode(&buf[..n]).unwrap();
            let a = server::reply(&req, Timestamp::now(), &state(), Timestamp::now()).unwrap();
            socket.send_to(&a.encode().unwrap(), from).unwrap();
            from.port()
        });
        net::query(addr, opts()).unwrap();
        ports.push(h.join().unwrap());
    }
    assert_ne!(ports[0], ports[1]);
}
