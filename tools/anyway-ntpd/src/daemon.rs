// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The running daemon: one thread per UDP socket, one that accepts on the
//! control socket, one for each control connection, one for the client
//! when there is a `[client]`, and the [`Service`] they share.
//!
//! Each answer's transmit timestamp (T3) is read from the system clock
//! just before it is encoded and sent; its receive timestamp (T2) is the
//! kernel's ([`crate::socket`]).

use std::collections::VecDeque;
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{fs, io};

use anyway_ntp::packet::{Packet, ReferenceId};
use anyway_ntp::service::{Outcome, Service};
use anyway_ntp::time::Timestamp;
use nix::sys::socket::{
    AddressFamily, Backlog, SockFlag, SockType, UnixAddr, bind, listen, socket,
};
use nix::sys::stat::{Mode, fchmod};
use serde_json::{Value, json};

use crate::client::{ClientCore, Serve};
use crate::clocks;
use crate::config::{Config, Steer};
use crate::control::{self, Request};
use crate::devices::{self, DeviceConfig, RETRY_S, Read, Taken};
use crate::discipline::{SteeredClock, VirtualClock, contradicted_in_words, in_words};
use crate::socket::StampedSocket;

/// Control connections served side by side; one more drops the oldest.
const MAX_CONTROL: usize = 16;
/// How long a thread waits before looking at the stop flag.
const POLL: Duration = Duration::from_millis(200);
/// How often a daemon that steers the system clock looks for another
/// program that has started to.
const LOOK_EVERY: Duration = Duration::from_secs(60);

struct Shared {
    service: Mutex<Service>,
    client: Option<Mutex<ClientCore>>,
    /// The client steers the system clock and sets the state served.
    client_serves: bool,
    stop: AtomicBool,
    /// Another program steers the clock now: it is no longer ours to set.
    let_go: AtomicBool,
    /// The reference clocks read here, from their devices.
    read_here: Vec<ReferenceId>,
    kernel_stamps: AtomicU64,
    user_stamps: AtomicU64,
    send_errors: AtomicU64,
    /// The reads of the reference clocks' devices, by name.
    reads: Mutex<Vec<(String, Arc<devices::Under>)>>,
}

impl Shared {
    fn client(&self) -> Option<std::sync::MutexGuard<'_, ClientCore>> {
        self.client
            .as_ref()
            .map(|c| c.lock().unwrap_or_else(|e| e.into_inner()))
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
    control_file: ControlFile,
    watch: Option<(Duration, LookForOthers)>,
    devices: Vec<(DeviceConfig, OpenDevice)>,
}

/// Opens a reference clock's device.
type OpenDevice = Box<dyn FnMut() -> io::Result<Read> + Send>;

/// Programs that steer the clock: their ids and names.
type Others = Vec<(u32, String)>;

/// Finds the other programs that steer the clock.
type LookForOthers = Box<dyn FnMut() -> io::Result<Others> + Send>;

/// The control socket's file: removed at the end only if it is still ours.
struct ControlFile {
    path: PathBuf,
    id: (u64, u64),
}

impl Drop for ControlFile {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) == self.id) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// A running daemon.
pub struct Running {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
    _control_file: ControlFile,
}

/// The other programs that steer the system clock now, and why one may be
/// there unseen.
#[cfg(target_os = "linux")]
fn other_steerers() -> io::Result<(Others, Option<String>)> {
    use anyway_clock_discipline::steerers::{SYSTEM_CLOCK_STEERERS, look_for_steerers};
    let look = look_for_steerers(SYSTEM_CLOCK_STEERERS)?;
    let found = look.found.into_iter().map(|s| (s.pid, s.name)).collect();
    Ok((found, look.unseen))
}

#[cfg(not(target_os = "linux"))]
fn other_steerers() -> io::Result<(Others, Option<String>)> {
    Ok((Vec::new(), None))
}

/// The system clock, if no other program steers it.
#[cfg(target_os = "linux")]
fn take_system_clock() -> io::Result<Box<dyn SteeredClock>> {
    let (others, unseen) = other_steerers()?;
    if let Some(why) = steer_refusal(&others, unseen.as_deref()) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
    }
    Ok(Box::new(crate::discipline::SystemClock::take_over()?))
}

#[cfg(not(target_os = "linux"))]
fn take_system_clock() -> io::Result<Box<dyn SteeredClock>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "steer = \"system\": Linux only",
    ))
}

/// Why the system clock may not be taken over: `others` steer it, or it is
/// not known whether any does.
pub fn steer_refusal(others: &[(u32, String)], unknown: Option<&str>) -> Option<String> {
    if !others.is_empty() {
        let list: Vec<String> = others
            .iter()
            .map(|(pid, name)| format!("{name} (pid {pid})"))
            .collect();
        return Some(format!(
            "steer = \"system\": {} may already steer the system clock; stop it first",
            list.join(", ")
        ));
    }
    unknown.map(|why| format!("steer = \"system\": {why}"))
}

fn bind_control(path: &Path, mode: u32) -> io::Result<(UnixListener, ControlFile)> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
        Ok(m) if !m.file_type().is_socket() => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{}: there, and not a socket", path.display()),
            ));
        }
        Ok(_) => {
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("{}: another daemon answers there", path.display()),
                ));
            }
            fs::remove_file(path)?;
        }
    }
    let fd = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        None,
    )?;
    // Before bind: on Linux the file is made with the socket's own mode
    // (less the umask), so it is never open to more than `mode` says. And
    // it takes connections only from listen on, after the exact mode.
    fchmod(&fd, Mode::from_bits_truncate(mode))?;
    bind(fd.as_raw_fd(), &UnixAddr::new(path)?)?;
    let m = fs::symlink_metadata(path)?;
    let file = ControlFile {
        path: path.to_owned(),
        id: (m.dev(), m.ino()),
    };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    listen(&fd, Backlog::new(64)?)?;
    Ok((UnixListener::from(fd), file))
}

impl Daemon {
    /// Binds every listen address and the control socket, and then, for a
    /// `[client]`, makes the clock it steers: a virtual one, or, with
    /// `steer = "system"`, the system clock, taken over last and only if
    /// nothing else steers it.
    pub fn bind(cfg: &Config) -> io::Result<Daemon> {
        let steer = cfg.client.as_ref().map(|c| c.steer);
        let daemon = Self::bind_taking(cfg, || match steer {
            None => Ok(None),
            Some(Steer::Virtual) => Ok(Some(Box::new(VirtualClock::new(0.0)) as _)),
            Some(Steer::System) => take_system_clock().map(Some),
        })?;
        let devices = cfg.client.iter().flat_map(|c| &c.devices);
        let daemon = devices.cloned().fold(daemon, |daemon, d| {
            let (device, name) = (d.device.clone(), d.reference_id.to_string());
            let mut was: Option<String> = None;
            daemon.reading(d, move || {
                let read = devices::open(&device)?;
                if let Some(is) = devices::name(&device) {
                    if let Some(what) = devices::opened(&device, was.as_deref(), &is) {
                        eprintln!("anyway-ntpd: refclock {name}: {what}");
                    }
                    was = Some(is);
                }
                Ok(read)
            })
        });
        Ok(if steer == Some(Steer::System) {
            daemon.watching(LOOK_EVERY, || other_steerers().map(|(others, _)| others))
        } else {
            daemon
        })
    }

    /// Reads reference clock `cfg` with what `open` gives, on a thread of
    /// its own, and opens it again after a failure.
    pub fn reading(
        mut self,
        cfg: DeviceConfig,
        open: impl FnMut() -> io::Result<Read> + Send + 'static,
    ) -> Daemon {
        self.devices.push((cfg, Box::new(open)));
        self
    }

    /// Looks for other programs that steer the clock, at the start and
    /// `every` so often: one can start after this one looked, or at the
    /// same moment. If `look` finds one, the daemon stops, and leaves the
    /// clock as the other program has set it.
    pub fn watching(
        mut self,
        every: Duration,
        look: impl FnMut() -> io::Result<Vec<(u32, String)>> + Send + 'static,
    ) -> Daemon {
        self.watch = Some((every, Box::new(look)));
        self
    }

    /// [`Daemon::bind`], the client steering `clock` (tests pass a
    /// [`VirtualClock`] they keep a handle to).
    pub fn bind_with_clock(
        cfg: &Config,
        clock: Option<Box<dyn SteeredClock>>,
    ) -> io::Result<Daemon> {
        Self::bind_taking(cfg, || Ok(clock))
    }

    /// [`Daemon::bind`], `take` giving the clock to steer. It is called
    /// when everything else that can fail has been done.
    pub fn bind_taking(
        cfg: &Config,
        take: impl FnOnce() -> io::Result<Option<Box<dyn SteeredClock>>>,
    ) -> io::Result<Daemon> {
        let sockets = cfg
            .listen
            .iter()
            .map(|a| {
                StampedSocket::bind(*a, POLL)
                    .map_err(|e| io::Error::new(e.kind(), format!("listen {a}: {e}")))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let (control, control_file) = bind_control(&cfg.control, cfg.control_mode)?;
        let own: Vec<std::net::IpAddr> = cfg.listen.iter().map(|a| a.ip()).collect();
        let precision = anyway_ntp::net::measure_precision();
        let now = clocks::read()?;
        let client = match (&cfg.client, take()?) {
            (Some(c), Some(clock)) => Some(Mutex::new(
                ClientCore::new(c.clone(), clock, &own, precision, now)
                    .map_err(io::Error::other)?,
            )),
            (Some(_), None) => return Err(io::Error::other("a [client] needs a clock")),
            _ => None,
        };
        Ok(Daemon {
            shared: Arc::new(Shared {
                service: Mutex::new(Service::new(cfg.allow.clone(), cfg.ratelimit, cfg.clients)),
                client,
                client_serves: cfg
                    .client
                    .as_ref()
                    .is_some_and(|c| c.steer == Steer::System),
                stop: AtomicBool::new(false),
                let_go: AtomicBool::new(false),
                read_here: cfg
                    .client
                    .iter()
                    .flat_map(|c| &c.devices)
                    .map(|d| d.reference_id)
                    .collect(),
                kernel_stamps: AtomicU64::new(0),
                user_stamps: AtomicU64::new(0),
                send_errors: AtomicU64::new(0),
                reads: Mutex::default(),
            }),
            sockets,
            control,
            control_file,
            watch: None,
            devices: Vec::new(),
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
        if self.shared.client.is_some() {
            let shared = Arc::clone(&self.shared);
            threads.push(thread::spawn(move || run_client(&shared)));
        }
        if let Some((every, look)) = self.watch {
            let shared = Arc::clone(&self.shared);
            threads.push(thread::spawn(move || watch(&shared, every, look)));
        }
        for (cfg, open) in self.devices {
            // Never waited for: a driver may keep it for as long as it
            // likes. It holds nothing while it reads, and ends by itself.
            let shared = Arc::clone(&self.shared);
            thread::spawn(move || read_device(&shared, &cfg, open));
        }
        let shared = Arc::clone(&self.shared);
        let control = self.control;
        threads.push(thread::spawn(move || serve_control(&shared, &control)));
        Running {
            shared: self.shared,
            threads,
            _control_file: self.control_file,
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
    }

    /// Waits until a thread ends (only on a fatal socket error) or `stop`
    /// says so, then stops the rest.
    pub fn wait(mut self, stop: &AtomicBool) {
        while !self.threads.iter().any(|t| t.is_finished()) && !stop.load(Ordering::Relaxed) {
            thread::sleep(POLL);
        }
        self.shared.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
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
        let now = match clocks::read() {
            Ok(n) => n,
            Err(e) => {
                eprintln!("anyway-ntpd: clocks: {e}");
                continue;
            }
        };
        let outcome = shared
            .service()
            .handle(&buf[..r.len], r.from.ip(), r.at, &now, coin);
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
            .and_then(|bytes| socket.reply(&bytes, &r));
        if sent.is_err() {
            shared.send_errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Says what is new about one device, and nothing twice in a row.
struct Say(String, Option<String>);

impl Say {
    fn say(&mut self, what: String) {
        if self.1.as_ref() != Some(&what) {
            eprintln!("anyway-ntpd: refclock {}: {what}", self.0);
            self.1 = Some(what);
        }
    }
}

/// See [`Daemon::reading`].
fn read_device(shared: &Shared, cfg: &DeviceConfig, mut open: OpenDevice) {
    let mut say = Say(cfg.reference_id.to_string(), None);
    let under = Arc::new(devices::Under::default());
    let entry = (cfg.reference_id.to_string(), Arc::clone(&under));
    shared
        .reads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(entry);
    let stopped = || shared.stop.load(Ordering::Relaxed);
    let wait_until = |t: Instant| {
        while !stopped() && Instant::now() < t {
            thread::sleep(POLL.min(t.saturating_duration_since(Instant::now())));
        }
    };
    while !stopped() {
        let failed = under.way(&mut open).and_then(|mut read| {
            let mut next = Instant::now();
            loop {
                wait_until(next);
                if stopped() {
                    return Ok(());
                }
                next = Instant::now().max(next + Duration::from_secs_f64(cfg.interval_s));
                // The lock is not held here.
                let before = clocks::read()?;
                let taken = under.way(&mut read)?;
                let after = clocks::read()?;
                let Some(taken) = taken else {
                    say.say("no pulse".into());
                    continue;
                };
                // The clock was set between the two: which one it was read
                // against is not known.
                if before.broken_by(&after).is_some() {
                    continue;
                }
                let made = match taken {
                    Taken::Time { .. } => before,
                    // It was waited for.
                    Taken::Pulse { .. } => {
                        next = Instant::now();
                        after
                    }
                };
                let r = {
                    let Some(mut c) = shared.client() else {
                        return Ok(());
                    };
                    let now = clocks::read()?;
                    c.device_sample(cfg.reference_id, taken, cfg.error_s, made, now)
                };
                match r {
                    Ok(offer) => {
                        say.say("read".into());
                        apply_offer(shared, offer);
                    }
                    Err(why) => say.say(why),
                }
            }
        });
        if let Err(e) = failed {
            say.say(e.to_string());
        }
        wait_until(Instant::now() + Duration::from_secs(RETRY_S));
    }
}

/// See [`Daemon::watching`].
fn watch(shared: &Shared, every: Duration, mut look: LookForOthers) {
    let mut said = false;
    while !shared.stop.load(Ordering::Relaxed) {
        match look() {
            Ok(others) => {
                said = false;
                if let Some(why) = steer_refusal(&others, None) {
                    eprintln!("anyway-ntpd: {why}. Stopping");
                    shared.let_go.store(true, Ordering::Relaxed);
                    shared.stop.store(true, Ordering::Relaxed);
                    return;
                }
            }
            Err(e) if !said => {
                eprintln!("anyway-ntpd: {e}");
                said = true;
            }
            Err(_) => {}
        }
        let next = Instant::now() + every;
        while Instant::now() < next && !shared.stop.load(Ordering::Relaxed) {
            thread::sleep(POLL.min(every));
        }
    }
}

fn run_client(shared: &Shared) {
    let mut said = false;
    while !shared.stop.load(Ordering::Relaxed) {
        match clocks::read() {
            Ok(now) => {
                said = false;
                let offer = shared.client().and_then(|mut c| c.pass(now));
                apply_offer(shared, offer);
                for (name, under) in shared
                    .reads
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                {
                    if let Some(what) = under.news(Instant::now()) {
                        eprintln!("anyway-ntpd: refclock {name}: {what}");
                    }
                }
            }
            Err(e) => {
                if !said {
                    eprintln!("anyway-ntpd: clocks: {e}");
                    said = true;
                }
                thread::sleep(Duration::from_secs(1));
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    if shared.let_go.load(Ordering::Relaxed) {
        return;
    }
    match shared.client().map(|mut c| c.leave()) {
        Some(Ok(ppb)) => eprintln!("anyway-ntpd: the clock is left at {ppb:.0} ppb"),
        Some(Err(e)) => eprintln!("anyway-ntpd: the clock's frequency at the end: {e}"),
        None => {}
    }
}

/// What the client said to do with the state served.
fn apply_offer(shared: &Shared, said: Option<Serve>) {
    let Some(said) = said else { return };
    let now = match clocks::read() {
        Ok(n) => n,
        Err(e) => {
            eprintln!("anyway-ntpd: clocks: {e}");
            return;
        }
    };
    if let Some(mut c) = shared.client()
        && let Err(e) = c.state_errors(matches!(said, Serve::Offer(_)), now.boot_s)
    {
        eprintln!("anyway-ntpd: stating the clock's errors to the kernel: {e}");
    }
    match said {
        Serve::Offer(o) => {
            if let Err(e) = shared.service().set_offer(o, &now) {
                eprintln!("anyway-ntpd: client offer: {e}");
            }
        }
        Serve::Withdraw => shared.service().withdraw(&now),
        Serve::SteerFailed(e) => {
            shared.service().withdraw(&now);
            eprintln!("anyway-ntpd: the clock could not be steered: {e}");
        }
    }
}

fn serve_control(shared: &Arc<Shared>, listener: &UnixListener) {
    let mut open: VecDeque<(UnixStream, JoinHandle<()>)> = VecDeque::new();
    while !shared.stop.load(Ordering::Relaxed) {
        open.retain(|(_, t)| !t.is_finished());
        match listener.accept() {
            Ok((stream, _)) => {
                // Never wait for a peer: the oldest makes room.
                while open.len() >= MAX_CONTROL {
                    if let Some((s, _)) = open.pop_front() {
                        let _ = s.shutdown(Shutdown::Both);
                    }
                }
                let Ok(handle) = stream.try_clone() else {
                    continue;
                };
                let shared = Arc::clone(shared);
                let t = thread::spawn(move || {
                    let _ = answer_control(&shared, &stream);
                });
                open.push_back((handle, t));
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
    for (s, _) in &open {
        let _ = s.shutdown(Shutdown::Both);
    }
    for (_, t) in open {
        let _ = t.join();
    }
}

fn answer_control(shared: &Shared, stream: &UnixStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    let line = control::read_line(
        stream,
        Instant::now() + control::DEADLINE,
        control::MAX_REQUEST,
    )?;
    let answer = match control::parse(&line) {
        Ok(r) => handle(shared, r),
        Err(e) => control::error(e),
    };
    let out = serde_json::to_string(&answer).map_err(io::Error::other)?;
    control::write_line(stream, &out, Instant::now() + control::DEADLINE)
}

fn handle(shared: &Shared, request: Request) -> Value {
    let now = match clocks::read() {
        Ok(n) => n,
        Err(e) => return control::error(format!("clocks: {e}")),
    };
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
                        "last_ago_s": (now.boot_s - c.last_s).max(0.0),
                    })
                })
                .collect();
            json!({"ok": true, "clients": clients})
        }
        Request::State => {
            let svc = shared.service();
            let s = svc.state_at(&now);
            let left = svc.offer().map(|o| match o.ended(&now) {
                Some(_) => 0.0,
                None => (o.made.boot_s + o.valid_for_s - now.boot_s).max(0.0),
            });
            let ended = svc.offer().and_then(|o| o.ended(&now));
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
                "offer_ended": ended,
            })
        }
        Request::Offer(_) | Request::Withdraw if shared.client_serves => {
            control::error("the client sets the state served")
        }
        Request::Offer(o) => match o.to_offer() {
            Ok(offer) => match shared.service().set_offer(offer, &now) {
                Ok(()) => json!({"ok": true}),
                Err(e) => control::error(e),
            },
            Err(e) => control::error(e),
        },
        Request::Withdraw => {
            shared.service().withdraw(&now);
            json!({"ok": true})
        }
        Request::Sources => match shared.client() {
            None => control::error("no [client]"),
            Some(c) => {
                let list: Vec<Value> = c
                    .peers
                    .report(now.boot_s)
                    .iter()
                    .map(|r| {
                        let (kind, name) = match &r.origin {
                            anyway_ntp::peers::Origin::Server(a) => ("server", a.to_string()),
                            anyway_ntp::peers::Origin::Pool(_, a) => ("pool", a.to_string()),
                            anyway_ntp::peers::Origin::Refclock(id) => ("refclock", id.to_string()),
                        };
                        json!({
                            "id": r.id,
                            "kind": kind,
                            "name": name,
                            "reach": r.reach,
                            "poll": r.poll,
                            "offset_s": r.offset_s,
                            "jitter_s": r.jitter_s,
                            "root_distance_s": r.root_distance_s,
                            "unfit": r.unfit.map(|u| format!("{u:?}")),
                            "role": format!("{:?}", r.role),
                        })
                    })
                    .collect();
                json!({"ok": true, "sources": list})
            }
        },
        Request::Tracking => match shared.client() {
            None => control::error("no [client]"),
            Some(c) => {
                let d = c.discipline(now.boot_s);
                let max_s = c.root_distance_s(now.boot_s);
                let estimated_s = d
                    .estimated_error_ns
                    .map(|ns| (ns * 1e-9).min(max_s.unwrap_or(f64::INFINITY)));
                let last = c.last.as_ref().map(|(u, at, a)| {
                    json!({
                        "ago_s": now.boot_s - at,
                        "offset_s": u.offset_s,
                        "steer_offset_s": u.steer_offset_s,
                        "jitter_s": u.jitter_s,
                        "stratum": u.stratum,
                        "root_delay_s": u.root_delay_s,
                        "root_dispersion_s": u.root_dispersion_s,
                        "reference_id": u.reference_id.to_string(),
                        "leap": control::leap_name(u.leap),
                        "system_peer": u.system_peer,
                        "survivors": u.survivors,
                        "falsetickers": u.falsetickers,
                        "step_ns": a.step_ns,
                        "freq_ppb": a.freq_ppb,
                    })
                });
                json!({
                    "ok": true,
                    "steer": format!("{:?}", c.steer()).to_lowercase(),
                    // The steered clock less the system clock: 0 when the
                    // system clock is the one steered.
                    "clock_minus_system_s": c.clock_now().since(Timestamp::now()).to_seconds(),
                    "state": d.state.name(),
                    // The word is never to be shown alone.
                    "summary": in_words(d.state, c.lock_window_s(), estimated_s, max_s)
                        + &contradicted_in_words(c.contradiction_s()),
                    // The reference clock it follows, by the others' word.
                    "contradicted_by_s": c.contradiction_s(),
                    "estimated_error_s": estimated_s,
                    "max_error_s": max_s,
                    "readings_within_s": c.lock_window_s(),
                    "freq_ppb": d.freq_ppb,
                    "updates": c.stats.updates,
                    "steps": c.stats.steps,
                    "refused_steps": c.stats.refused_steps,
                    "sent": c.stats.sent,
                    "timeouts": c.stats.timeouts,
                    "last": last,
                    // Missing, expired, or soon to be; null while it is good.
                    "leap_table_warning": c.leap_note(),
                    "last_miss": c.last_miss.map(|m| format!("{m:?}")),
                })
            }
        },
        Request::Refclock(r)
            if shared
                .read_here
                .iter()
                .any(|id| Some(*id) == ReferenceId::from_ascii(&r.reference_id)) =>
        {
            control::error(format!(
                "refclock {:?} is read here, from its device",
                r.reference_id
            ))
        }
        Request::Refclock(r) => {
            let parsed = anyway_ntp::packet::ReferenceId::from_ascii(&r.reference_id)
                .ok_or_else(|| format!("reference_id {:?}", r.reference_id))
                .and_then(|id| control::parse_leap(&r.leap).map(|l| (id, l)));
            let offer = match (parsed, shared.client()) {
                (_, None) => return control::error("no [client]"),
                (Err(e), _) => return control::error(e),
                (Ok((id, leap)), Some(mut c)) => {
                    match c.refclock_sample(id, r.offset_s, r.error_s, leap, r.made.into(), now) {
                        Ok(o) => o,
                        Err(e) => return control::error(e),
                    }
                }
            };
            apply_offer(shared, offer);
            json!({"ok": true})
        }
        Request::Grant(g) => {
            let Some(id) = anyway_ntp::packet::ReferenceId::from_ascii(&g.reference_id) else {
                return control::error(format!("reference_id {:?}", g.reference_id));
            };
            match shared.client() {
                None => control::error("no [client]"),
                Some(mut c) => match c.grant(id, g.for_s, g.made.into(), now) {
                    Ok(said) => {
                        drop(c);
                        apply_offer(shared, said);
                        json!({"ok": true})
                    }
                    Err(e) => control::error(e),
                },
            }
        }
    }
}
