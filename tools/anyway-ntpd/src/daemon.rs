// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The running server: one thread per UDP socket, one for the control
//! socket, and the [`Service`] they share.
//!
//! Each answer's transmit timestamp (T3) is read from the system clock
//! just before it is encoded and sent; its receive timestamp (T2) is the
//! kernel's ([`crate::socket`]).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{fs, io};

use anyway_ntp::packet::Packet;
use anyway_ntp::service::{Outcome, Service};
use anyway_ntp::time::Timestamp;
use serde_json::{Value, json};

use crate::config::Config;
use crate::control::{self, Request};
use crate::socket::StampedSocket;

/// How long a thread waits before looking at the stop flag.
const POLL: Duration = Duration::from_millis(200);

struct Shared {
    service: Mutex<Service>,
    start: Instant,
    stop: AtomicBool,
    kernel_stamps: AtomicU64,
    user_stamps: AtomicU64,
    send_errors: AtomicU64,
}

impl Shared {
    fn now_s(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    fn service(&self) -> std::sync::MutexGuard<'_, Service> {
        // A thread that panicked holding the lock leaves the counts as they
        // were; the server goes on.
        self.service.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A daemon bound to its sockets, not yet running.
pub struct Daemon {
    shared: Arc<Shared>,
    sockets: Vec<StampedSocket>,
    control: UnixListener,
    control_path: PathBuf,
}

/// A running daemon.
pub struct Running {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
    control_path: PathBuf,
}

fn bind_control(path: &Path, mode: u32) -> io::Result<UnixListener> {
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{}: another daemon answers there", path.display()),
            ));
        }
        fs::remove_file(path)?;
    }
    let l = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    l.set_nonblocking(true)?;
    Ok(l)
}

impl Daemon {
    /// Binds every listen address and the control socket.
    pub fn bind(cfg: &Config) -> io::Result<Daemon> {
        let sockets = cfg
            .listen
            .iter()
            .map(|a| {
                StampedSocket::bind(*a, POLL)
                    .map_err(|e| io::Error::new(e.kind(), format!("listen {a}: {e}")))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let control = bind_control(&cfg.control, cfg.control_mode)?;
        Ok(Daemon {
            shared: Arc::new(Shared {
                service: Mutex::new(Service::new(cfg.allow.clone(), cfg.ratelimit, cfg.clients)),
                start: Instant::now(),
                stop: AtomicBool::new(false),
                kernel_stamps: AtomicU64::new(0),
                user_stamps: AtomicU64::new(0),
                send_errors: AtomicU64::new(0),
            }),
            sockets,
            control,
            control_path: cfg.control.clone(),
        })
    }

    /// The UDP addresses bound (with the ports the kernel chose for 0).
    pub fn local_addrs(&self) -> Vec<std::net::SocketAddr> {
        self.sockets
            .iter()
            .filter_map(|s| s.local_addr().ok())
            .collect()
    }

    /// Starts the threads.
    pub fn spawn(self) -> Running {
        let mut threads = Vec::new();
        for socket in self.sockets {
            let shared = Arc::clone(&self.shared);
            threads.push(thread::spawn(move || serve_udp(&shared, &socket)));
        }
        let shared = Arc::clone(&self.shared);
        let control = self.control;
        threads.push(thread::spawn(move || serve_control(&shared, &control)));
        Running {
            shared: self.shared,
            threads,
            control_path: self.control_path,
        }
    }
}

impl Running {
    /// Stops the threads and removes the control socket.
    pub fn stop(self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for t in self.threads {
            let _ = t.join();
        }
        let _ = fs::remove_file(&self.control_path);
    }

    /// Waits until a thread ends (only on a fatal socket error).
    pub fn wait(mut self) {
        while !self.threads.iter().any(|t| t.is_finished()) {
            thread::sleep(POLL);
        }
        self.shared.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        let _ = fs::remove_file(&self.control_path);
    }
}

fn serve_udp(shared: &Shared, socket: &StampedSocket) {
    let mut buf = [0u8; 2048];
    while !shared.stop.load(Ordering::Relaxed) {
        let r = match socket.recv(&mut buf) {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(e) => {
                eprintln!("anyway-ntpd: receive: {e}");
                thread::sleep(POLL);
                continue;
            }
        };
        if r.kernel {
            shared.kernel_stamps.fetch_add(1, Ordering::Relaxed);
        } else {
            shared.user_stamps.fetch_add(1, Ordering::Relaxed);
        }
        let coin = getrandom::u32().unwrap_or(u32::MAX);
        let outcome =
            shared
                .service()
                .handle(&buf[..r.len], r.from.ip(), r.at, shared.now_s(), coin);
        let packet: Packet = match outcome {
            Outcome::Answer(mut p) => {
                p.header.transmit = Timestamp::now();
                p
            }
            Outcome::Kiss(p) => p,
            Outcome::Ignore(_) => continue,
        };
        let sent = packet
            .encode()
            .map_err(io::Error::other)
            .and_then(|bytes| socket.send_to(&bytes, r.from));
        if sent.is_err() {
            shared.send_errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn serve_control(shared: &Shared, listener: &UnixListener) {
    while !shared.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = answer_control(shared, stream);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20))
            }
            Err(e) => {
                eprintln!("anyway-ntpd: control: {e}");
                thread::sleep(POLL);
            }
        }
    }
}

fn answer_control(shared: &Shared, stream: UnixStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut line = String::new();
    // One line, at most 64 KiB.
    BufReader::new(io::Read::take(&stream, 65_536)).read_line(&mut line)?;
    let answer = match serde_json::from_str::<Request>(&line) {
        Ok(r) => handle(shared, r),
        Err(e) => control::error(format!("request: {e}")),
    };
    let mut out = serde_json::to_string(&answer).map_err(io::Error::other)?;
    out.push('\n');
    (&stream).write_all(out.as_bytes())
}

fn handle(shared: &Shared, request: Request) -> Value {
    let now = shared.now_s();
    match request {
        Request::Serverstats => {
            let s = shared.service().stats();
            json!({
                "ok": true,
                "received": s.received,
                "answered": s.answered,
                "kissed": s.kissed,
                "rate_limited": s.rate_limited,
                "denied": s.denied,
                "malformed": s.malformed,
                "not_requests": s.not_requests,
                "crypto_naks": s.crypto_naks,
                "unsynchronised": s.unsynchronised,
                "kernel_stamps": shared.kernel_stamps.load(Ordering::Relaxed),
                "user_stamps": shared.user_stamps.load(Ordering::Relaxed),
                "send_errors": shared.send_errors.load(Ordering::Relaxed),
            })
        }
        Request::Clients => {
            let clients: Vec<Value> = shared
                .service()
                .clients()
                .iter()
                .map(|c| {
                    json!({
                        "address": c.address.to_string(),
                        "hits": c.hits,
                        "drops": c.drops,
                        "kisses": c.kisses,
                        "last_ago_s": (now - c.last_s).max(0.0),
                    })
                })
                .collect();
            json!({"ok": true, "clients": clients})
        }
        Request::State => {
            let svc = shared.service();
            let s = svc.state_at(now);
            let left = svc
                .offer()
                .map(|o| (o.as_of_s + o.valid_for_s - now).max(0.0));
            json!({
                "ok": true,
                "synchronised": s.stratum < anyway_ntp::MAXSTRAT,
                "leap": control::leap_name(s.leap),
                "stratum": s.stratum,
                "precision": s.precision,
                "root_delay_s": s.root_delay_s,
                "root_dispersion_s": s.root_dispersion_s,
                "reference_id": s.reference_id.to_string(),
                "offer_left_s": left,
            })
        }
        Request::Offer(o) => match o.to_offer(now, Timestamp::now()) {
            Ok(offer) => match shared.service().set_offer(offer) {
                Ok(()) => json!({"ok": true}),
                Err(e) => control::error(e),
            },
            Err(e) => control::error(e),
        },
        Request::Withdraw => {
            shared.service().withdraw();
            json!({"ok": true})
        }
    }
}
