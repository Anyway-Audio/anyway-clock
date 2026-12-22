// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway-clock serve`: a pass every interval. Each pass reads every
//! source, runs the GNSS sanity checks with their history, applies the
//! kept role by the retake-once-locked rule, announces the honest quality
//! when asked to, remembers the last believed GNSS lock, sends the ST
//! 2059-2 SM TLV when the timing asks for it, and renders the metrics
//! text. A line goes to standard error (the journal under systemd) only
//! when something changes.

use std::net::SocketAddr;
use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyway_clock_core::chrony;
use anyway_clock_core::metrics::{self, Context};
use anyway_clock_core::pin::{self, Action, Role};
use anyway_clock_core::pmc::{GrandmasterSettings, Management, Pmc};
use anyway_clock_core::quality::{Gnss, State};
use anyway_clock_core::render::GNSS_REFID;
use anyway_clock_core::sanity::{self, Tracker};
use anyway_clock_core::settings::Settings;
use anyway_clock_core::sm::LeapTable;
use anyway_clock_core::status::{self, Programs, Report};

use crate::{http, smtx};

/// serve's options.
#[derive(Debug, Clone)]
pub struct Options {
    /// Where to serve metrics; None: no listener.
    pub metrics: Option<SocketAddr>,
    /// Announce the honest quality with SET GRANDMASTER_SETTINGS_NP.
    pub apply_quality: bool,
    /// Add the leader's identity to the metrics.
    pub identities: bool,
    /// Time between passes.
    pub interval: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            metrics: None,
            apply_quality: false,
            identities: false,
            interval: Duration::from_secs(1),
        }
    }
}

/// What a pass carries to the next.
#[derive(Debug, Default)]
pub struct Memory {
    /// When GNSS was last seen locked.
    pub last_lock: Option<Instant>,
    /// When the last-lock file was last written.
    pub last_lock_written: Option<Instant>,
    /// priority1 changes made.
    pub priority1_changes: u64,
    /// Failed SETs.
    pub set_failures: u64,
    /// The last line said, so a line repeats only on a change.
    pub said: Vec<String>,
    /// The GNSS sanity checks' history.
    pub tracker: Tracker,
    /// The next SM TLV sequenceId.
    pub sm_sequence: u16,
    /// SM TLV messages sent.
    pub sm_sent: u64,
    /// SM TLV messages that could not be sent.
    pub sm_failures: u64,
    /// GNSS was doubted: the last-lock file is to be removed.
    pub forget_lock: bool,
    /// Serving NTP: whether chrony was last told the card's clock is
    /// selectable, and when.
    pub ntp_selectable: Option<(bool, Instant)>,
    /// `chronyc selectopts` runs that failed.
    pub ntp_gate_failures: u64,
}

/// How often the NTP gate is sent again unchanged: chronyd, restarted,
/// reads its config's `noselect` back.
pub const NTP_GATE_REFRESH: Duration = Duration::from_secs(60);

/// Serving NTP on a GNSS clock: lets chrony select the card's clock only
/// while GNSS is believed locked (class 6), so chrony answers at stratum 1
/// only then. chrony cannot see the lock itself: to it a free-running card
/// looks as good as a locked one. `set(true)` lifts noselect, `set(false)`
/// puts it back. Sent on a change and every [`NTP_GATE_REFRESH`]; a line
/// is returned on a change or a failure.
pub fn ntp_gate(
    settings: &Settings,
    report: &Report,
    now: Instant,
    memory: &mut Memory,
    set: &mut dyn FnMut(bool) -> Result<(), String>,
) -> Option<String> {
    if !settings.ntp.serve || settings.gnss.is_none() {
        return None;
    }
    let want = report.state == State::Locked;
    let changed = memory.ntp_selectable.map(|(v, _)| v) != Some(want);
    let due = memory
        .ntp_selectable
        .is_none_or(|(_, at)| now.duration_since(at) >= NTP_GATE_REFRESH);
    if !changed && !due {
        return None;
    }
    match set(want) {
        Ok(()) => {
            memory.ntp_selectable = Some((want, now));
            changed.then(|| {
                if want {
                    format!("ntp: the card's clock is selectable ({}): chrony may serve stratum 1", report.state)
                } else {
                    format!("ntp: the card's clock is noselect ({}): chrony serves from its NTP sources, or says it is not synchronised", report.state)
                }
            })
        }
        Err(e) => {
            memory.ntp_gate_failures += 1;
            memory.ntp_selectable = None;
            Some(format!("ntp: could not tell chrony (selectopts): {e}"))
        }
    }
}

/// currentUtcOffset for ptp4l: TAI-UTC at `unix_now`, None (sent as not
/// valid) without a table that covers now or past its `#@` expiry.
pub fn utc_offset(leaps: &LeapTable, unix_now: i64) -> Option<i16> {
    if leaps.expired(unix_now) {
        return None;
    }
    leaps.offset_at(unix_now)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One pass's decisions, given what was read. Returns the lines to say.
pub fn pass(
    management: &dyn Management,
    report: &Report,
    apply_quality: bool,
    utc_offset: Option<i16>,
    memory: &mut Memory,
) -> Vec<String> {
    let mut lines = Vec::new();
    if report.state == State::Locked {
        memory.last_lock = Some(Instant::now());
    }
    if matches!(report.state, State::Doubted(_)) {
        // The lock before the doubt is no ground for holdover (the status
        // tracker degrades it); also forget it on disk, so `status` and a
        // restart do not measure holdover from it.
        memory.forget_lock = true;
        memory.last_lock_written = None;
    }
    let alarms = report.sanity.alarms();
    if !alarms.is_empty() {
        lines.push(format!(
            "gnss sanity alarm ({}): GNSS lock doubted, class 6 withheld",
            alarms
                .iter()
                .map(|c| c.label())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    match &report.action {
        Some(Action::Set(v)) => match management.set_priority1(*v) {
            Ok(()) => {
                memory.priority1_changes += 1;
                lines.push(format!(
                    "role {}: priority1 set to {v} ({})",
                    report.role, report.lock.reason
                ));
            }
            Err(e) => {
                memory.set_failures += 1;
                lines.push(format!(
                    "role {}: could not set priority1 {v}: {e}",
                    report.role
                ));
            }
        },
        Some(Action::Wait { want, reason }) => lines.push(format!(
            "role {}: waiting to take priority1 {want} until locked ({reason})",
            report.role
        )),
        _ => {}
    }
    // Without ts2phc's journal the honest figure is not known: keep what
    // ptp4l announces rather than flap it.
    if apply_quality && report.gnss != Gnss::Unknown {
        if let Some(announced) = report.announced() {
            let h = report.honest;
            if announced != h.quality {
                let gm = GrandmasterSettings {
                    quality: h.quality,
                    utc_offset: utc_offset.unwrap_or(37),
                    utc_offset_valid: utc_offset.is_some(),
                    time_traceable: h.time_traceable,
                    frequency_traceable: h.time_traceable,
                    time_source: h.time_source,
                };
                match management.set_grandmaster_settings(&gm) {
                    Ok(()) => lines.push(format!(
                        "quality: {} -> {} ({})",
                        status::quality_text(announced),
                        status::quality_text(h.quality),
                        report.state
                    )),
                    Err(e) => {
                        memory.set_failures += 1;
                        lines.push(format!("quality: could not announce it: {e}"));
                    }
                }
            }
        }
    }
    lines
}

/// The leap-seconds file, re-read when its modification time changes
/// (checked once a minute) and at least once an hour.
struct LeapCache {
    path: String,
    table: Result<LeapTable, String>,
    mtime: Option<SystemTime>,
    loaded: Instant,
    checked: Instant,
    check_every: Duration,
    /// Why the last re-read was refused and the table kept.
    refused: Option<String>,
}

impl LeapCache {
    fn new(path: String) -> LeapCache {
        let now = Instant::now();
        LeapCache {
            table: status::read_leaps(&path),
            mtime: std::fs::metadata(&path).and_then(|m| m.modified()).ok(),
            path,
            loaded: now,
            checked: now,
            check_every: Duration::from_secs(60),
            refused: None,
        }
    }

    fn get(&mut self) -> &Result<LeapTable, String> {
        if self.checked.elapsed() >= self.check_every {
            self.checked = Instant::now();
            let mtime = std::fs::metadata(&self.path)
                .and_then(|m| m.modified())
                .ok();
            if mtime != self.mtime || self.loaded.elapsed() >= Duration::from_secs(3600) {
                let table = status::read_leaps(&self.path);
                // A file that fails, or lists fewer entries than the table
                // held (half written, truncated), does not replace it.
                let refusal = match (&table, &self.table) {
                    (Err(e), Ok(_)) => Some(format!("{e}; the table read before is kept")),
                    (Ok(new), Ok(old)) if new.entries.len() < old.entries.len() => Some(format!(
                        "{}: {} entries, fewer than the {} held; the table read before is kept",
                        self.path,
                        new.entries.len(),
                        old.entries.len()
                    )),
                    _ => None,
                };
                if let Some(r) = refusal {
                    if self.refused.as_ref() != Some(&r) {
                        eprintln!("anyway-clock: leap-seconds file refused: {r}");
                    }
                    self.refused = Some(r);
                } else {
                    if table != self.table {
                        eprintln!("anyway-clock: leap-seconds file {} read again", self.path);
                    }
                    self.table = table;
                    self.refused = None;
                    self.loaded = Instant::now();
                }
                self.mtime = mtime;
            }
        }
        &self.table
    }
}

/// Sends this pass's SM TLV when one is due. Returns a line to say when
/// the sending state changes (said once, not every pass).
fn send_sm(
    settings: &Settings,
    report: &Report,
    leaps: &LeapTable,
    unix_now: i64,
    socket: &mut Option<std::net::UdpSocket>,
    memory: &mut Memory,
) -> Option<String> {
    let m = match smtx::message(settings, report, leaps, unix_now, memory.sm_sequence) {
        Ok(m) => m,
        Err(smtx::Skip::Off) => return None,
        Err(why) => return Some(format!("SM TLV not sent: {why}")),
    };
    if socket.is_none() {
        let Some(via) = smtx::interface_v4(&settings.interface) else {
            memory.sm_failures += 1;
            return Some(format!(
                "SM TLV not sent: {} has no IPv4 address",
                settings.interface
            ));
        };
        match smtx::socket(via, settings.dscp) {
            Ok(s) => *socket = Some(s),
            Err(e) => {
                memory.sm_failures += 1;
                return Some(format!("SM TLV not sent: {e}"));
            }
        }
    }
    let s = socket.as_ref()?;
    match s.send_to(&m, smtx::destination()) {
        Ok(_) => {
            memory.sm_sent += 1;
            memory.sm_sequence = memory.sm_sequence.wrapping_add(1);
            Some(format!(
                "SM TLV sending once a pass, gmLockingStatus {}",
                m[48 + 18]
            ))
        }
        Err(e) => {
            memory.sm_failures += 1;
            // A new socket next pass (the address may have changed).
            *socket = None;
            Some(format!("SM TLV not sent: {e}"))
        }
    }
}

/// systemd's notification socket (`NOTIFY_SOCKET`, sd_notify(3)): READY
/// once, WATCHDOG each pass, so a hung `serve` is killed and restarted by
/// the unit's `WatchdogSec` (and its `ExecStopPost` puts chrony's
/// noselect back). Not under systemd: does nothing.
pub struct Notifier {
    socket: Option<(
        std::os::unix::net::UnixDatagram,
        std::os::unix::net::SocketAddr,
    )>,
}

impl Notifier {
    /// From `NOTIFY_SOCKET`'s value: a path, or `@name` (abstract, Linux).
    pub fn from_socket(value: Option<String>) -> Notifier {
        use std::os::unix::net::{SocketAddr as UnixAddr, UnixDatagram};
        let addr = value.and_then(|v| {
            if let Some(name) = v.strip_prefix('@') {
                #[cfg(target_os = "linux")]
                {
                    use std::os::linux::net::SocketAddrExt;
                    UnixAddr::from_abstract_name(name.as_bytes()).ok()
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = name;
                    None
                }
            } else if v.starts_with('/') {
                UnixAddr::from_pathname(&v).ok()
            } else {
                None
            }
        });
        let socket = addr.and_then(|a| UnixDatagram::unbound().ok().map(|s| (s, a)));
        Notifier { socket }
    }

    /// From the environment.
    pub fn from_env() -> Notifier {
        Notifier::from_socket(std::env::var("NOTIFY_SOCKET").ok())
    }

    /// Sends one message ("READY=1", "WATCHDOG=1"); errors are ignored.
    pub fn send(&self, msg: &str) {
        if let Some((s, a)) = &self.socket {
            let _ = s.send_to_addr(msg.as_bytes(), a);
        }
    }
}

/// The longest sleep between watchdog messages.
const WATCHDOG_STEP: Duration = Duration::from_secs(5);

/// Runs until killed.
pub fn run(
    settings: &Settings,
    options: &Options,
    role_path: &Path,
    last_lock_path: &Path,
    version: &str,
) -> Result<ExitCode, String> {
    let started = Instant::now();
    let start_time = unix_now();
    let text = Arc::new(Mutex::new(String::new()));
    if let Some(addr) = options.metrics {
        let listener = http::bind(addr).map_err(|e| format!("--metrics {addr}: {e}"))?;
        let t = Arc::clone(&text);
        std::thread::spawn(move || http::serve(listener, t));
        eprintln!("anyway-clock: metrics at http://{addr}/metrics (read-only, local subnet)");
    }
    let pmc = Pmc {
        program: settings.linuxptp.pmc.clone(),
        uds_ro: settings.linuxptp.uds_ro.clone(),
        uds: settings.linuxptp.uds.clone(),
        domain: settings.domain,
        timeout: Duration::from_secs(3),
    };
    let programs = Programs::default();
    let mut memory_restore = None;
    let mut leaps = LeapCache::new(status::leapfile_path(settings));
    let held_path = last_lock_path.with_file_name("sanity-held");
    let mut held_written = String::new();
    if let Ok(text) = std::fs::read_to_string(&held_path) {
        let left = sanity::decode_held(&text, unix_now(), settings.sanity.hold);
        memory_restore = Some(left);
    }
    let mut sm_socket = None;
    let mut sm_said = String::new();
    if smtx::wanted(settings) && options.interval != Duration::from_secs(1) {
        eprintln!(
            "anyway-clock: the SM TLV goes out once a pass; ST 2059-2 6.12 asks for once a second, and --interval is {} s",
            options.interval.as_secs()
        );
    }
    let mut memory = Memory::default();
    if let Some(left) = memory_restore {
        memory.tracker.restore(started.elapsed(), left);
        if left.iter().any(Option::is_some) {
            eprintln!("anyway-clock: GNSS sanity alarms held from before the restart");
        }
    }
    let mut last_role_error = None;
    let notifier = Notifier::from_env();
    notifier.send("READY=1");
    loop {
        let pass_start = Instant::now();
        notifier.send("WATCHDOG=1");
        let role = match pin::read_role(role_path) {
            Ok(r) => {
                last_role_error = None;
                r
            }
            Err(e) => {
                if last_role_error.as_ref() != Some(&e) {
                    eprintln!("anyway-clock: {e}; taken as auto");
                    last_role_error = Some(e);
                }
                Role::Auto
            }
        };
        let mut readings = status::read(settings, &pmc, &programs);
        let table = leaps.get().clone();
        readings.leaps = Some(table.clone());
        readings.leaps_refused = leaps.refused.clone();
        let since = memory.last_lock.map(|t| t.elapsed());
        let report = status::assess_with(
            settings,
            readings,
            role,
            since,
            &mut memory.tracker,
            started.elapsed(),
        );
        // The NTP gate first: the pmc SETs below may each wait for their
        // time limit, and a lost lock must reach chrony at once.
        let mut set = |selectable: bool| {
            chrony::set_selectable(&programs.chronyc, GNSS_REFID, selectable, programs.timeout)
        };
        let gate_line = ntp_gate(settings, &report, Instant::now(), &mut memory, &mut set);
        let now = unix_now() as i64;
        let leaps = table.unwrap_or_default();
        let utc_offset = utc_offset(&leaps, now);
        let mut lines = pass(
            &pmc,
            &report,
            options.apply_quality,
            utc_offset,
            &mut memory,
        );
        lines.extend(gate_line);
        if let Some(line) = send_sm(settings, &report, &leaps, now, &mut sm_socket, &mut memory) {
            if line != sm_said {
                eprintln!("anyway-clock: {line}");
                sm_said = line;
            }
        }
        // The held alarms, for a restart (only written when they change).
        let held =
            sanity::encode_held(unix_now(), memory.tracker.held_remaining(started.elapsed()));
        if held != held_written {
            if let Some(dir) = held_path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if std::fs::write(&held_path, &held).is_ok() {
                held_written = held;
            }
        }
        lines.retain(|l| !l.is_empty());
        if lines != memory.said {
            for l in &lines {
                eprintln!("anyway-clock: {l}");
            }
            memory.said = lines;
        }
        if std::mem::take(&mut memory.forget_lock) {
            let _ = std::fs::remove_file(last_lock_path);
        }
        if report.state == State::Locked
            && memory
                .last_lock_written
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
        {
            if let Some(dir) = last_lock_path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if std::fs::write(last_lock_path, format!("{}\n", unix_now())).is_ok() {
                memory.last_lock_written = Some(Instant::now());
            }
        }
        let cx = Context {
            version,
            uptime_s: started.elapsed().as_secs_f64(),
            start_time_s: start_time,
            priority1_changes: memory.priority1_changes,
            set_failures: memory.set_failures,
            identities: options.identities,
            sm_tlv: smtx::wanted(settings).then_some((memory.sm_sent, memory.sm_failures)),
        };
        let rendered = metrics::format(settings, &report, &cx);
        if let Ok(mut t) = text.lock() {
            *t = rendered;
        }
        // Sleep in steps, so a long --interval stays inside WatchdogSec.
        while let Some(rest) = options.interval.checked_sub(pass_start.elapsed()) {
            if rest.is_zero() {
                break;
            }
            std::thread::sleep(rest.min(WATCHDOG_STEP));
            notifier.send("WATCHDOG=1");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_clock_core::pmc::{parse, Error, Snapshot};
    use anyway_clock_core::status::Readings;
    use anyway_clock_core::{chrony, gpsd, ts2phc};
    use std::cell::RefCell;

    /// A recording ptp4l: SETs are kept, and change the next snapshot.
    struct Fake {
        snapshot: RefCell<Snapshot>,
        sets: RefCell<Vec<String>>,
        refuse: bool,
    }

    impl Management for Fake {
        fn snapshot(&self) -> Snapshot {
            self.snapshot.borrow().clone()
        }
        fn set_priority1(&self, value: u8) -> Result<(), Error> {
            if self.refuse {
                return Err(Error::Refused("PRIORITY1".into()));
            }
            self.sets.borrow_mut().push(format!("priority1 {value}"));
            if let Ok(d) = self.snapshot.borrow_mut().default.as_mut() {
                d.priority1 = value;
            }
            Ok(())
        }
        fn set_grandmaster_settings(&self, s: &GrandmasterSettings) -> Result<(), Error> {
            self.sets.borrow_mut().push(s.command());
            if let Ok(d) = self.snapshot.borrow_mut().default.as_mut() {
                d.quality = s.quality;
            }
            Ok(())
        }
    }

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/../../crates/anyway-clock-core/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn fake(pmc: &str, refuse: bool) -> Fake {
        Fake {
            snapshot: RefCell::new(Snapshot::from_reply(&parse(&fixture(pmc)))),
            sets: RefCell::new(Vec::new()),
            refuse,
        }
    }

    fn settings() -> Settings {
        Settings::parse("profile = \"timehat\"\ninterface = \"eth1\"\ndomain = 110\n").unwrap()
    }

    fn one_pass(f: &Fake, role: Role, ts: &str, memory: &mut Memory, apply: bool) -> Vec<String> {
        let s = settings();
        let readings = Readings {
            pmc: f.snapshot(),
            ts2phc: Some(Ok(ts2phc::last_sample(&fixture(ts)))),
            gpsd: Ok(gpsd::parse(&fixture("gpsd-no-device.jsonl"))),
            chrony: Ok(chrony::parse_tracking(&fixture("chronyc-tracking-phc.csv")).unwrap()),
            chrony_sources: Ok(chrony::parse_sources(&fixture("chronyc-sources.csv")).unwrap()),
            leaps: None,
            leaps_refused: None,
            unix_now: 1_798_761_600,
            ntp: None,
        };
        let report = status::assess(&s, readings, role, memory.last_lock.map(|t| t.elapsed()));
        pass(f, &report, apply, Some(37), memory)
    }

    fn report_for(s: &Settings, ts: &str) -> Report {
        let f = fake("pmc-leading.txt", false);
        let readings = Readings {
            pmc: f.snapshot(),
            ts2phc: Some(Ok(ts2phc::last_sample(&fixture(ts)))),
            gpsd: Ok(gpsd::parse(&fixture("gpsd-no-device.jsonl"))),
            chrony: Ok(chrony::parse_tracking(&fixture("chronyc-tracking-phc.csv")).unwrap()),
            chrony_sources: Ok(chrony::parse_sources(&fixture("chronyc-sources.csv")).unwrap()),
            leaps: None,
            leaps_refused: None,
            unix_now: 1_798_761_600,
            ntp: None,
        };
        status::assess(s, readings, Role::Auto, None)
    }

    #[test]
    fn serving_ntp_the_card_is_selectable_only_while_gnss_is_locked() {
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\ndomain = 110\n[ntp]\nserve = true\nallow = [\"192.0.2.0/24\"]\n",
        )
        .unwrap();
        let locked = report_for(&s, "ts2phc-journal.txt");
        let unlocked = report_for(&s, "ts2phc-journal-unlocked.txt");
        assert_eq!(locked.state, State::Locked);
        let mut m = Memory::default();
        let mut calls = Vec::new();
        let t0 = Instant::now();
        let mut ok = |v: bool| -> Result<(), String> {
            calls.push(v);
            Ok(())
        };
        // Unlocked first: noselect is (re)applied at once.
        let line = ntp_gate(&s, &unlocked, t0, &mut m, &mut ok).unwrap();
        assert!(line.contains("noselect"), "{line}");
        // The same again: nothing sent, nothing said.
        assert!(ntp_gate(&s, &unlocked, t0 + Duration::from_secs(1), &mut m, &mut ok).is_none());
        // Locked: selectable.
        let line = ntp_gate(&s, &locked, t0 + Duration::from_secs(2), &mut m, &mut ok).unwrap();
        assert!(line.contains("selectable"), "{line}");
        // Sent again a minute on (chronyd may have restarted with its
        // config's noselect), but not said again.
        assert!(ntp_gate(&s, &locked, t0 + Duration::from_secs(63), &mut m, &mut ok).is_none());
        // Lock lost: noselect at once.
        assert!(ntp_gate(&s, &unlocked, t0 + Duration::from_secs(64), &mut m, &mut ok).is_some());
        assert_eq!(calls, [false, true, true, false]);
    }

    #[test]
    fn holdover_is_not_stratum_1() {
        // Class 7 is honest for PTP, but NTP clients are told stratum 1
        // only while locked: in holdover chrony falls back to its NTP
        // sources.
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\ndomain = 110\n[oscillator]\nholdover_drift_ppb = 10.0\n[ntp]\nserve = true\nallow = [\"192.0.2.0/24\"]\n",
        )
        .unwrap();
        let locked = report_for(&s, "ts2phc-journal.txt");
        let readings = Readings {
            ts2phc: Some(Ok(None)),
            ..locked.readings.clone()
        };
        let holdover = status::assess(&s, readings, Role::Auto, Some(Duration::from_secs(30)));
        assert_eq!(holdover.state, State::Holdover(Duration::from_secs(30)));
        assert_eq!(holdover.honest.quality.class, 7);
        let mut m = Memory::default();
        let mut calls = Vec::new();
        let mut rec = |v: bool| -> Result<(), String> {
            calls.push(v);
            Ok(())
        };
        let t0 = Instant::now();
        ntp_gate(&s, &locked, t0, &mut m, &mut rec);
        let line = ntp_gate(&s, &holdover, t0 + Duration::from_secs(1), &mut m, &mut rec).unwrap();
        assert!(
            line.contains("noselect") && line.contains("holdover"),
            "{line}"
        );
        assert_eq!(calls, [true, false]);
    }

    #[test]
    fn systemd_notify_messages_reach_the_socket() {
        let dir = std::env::temp_dir().join(format!("anyway-clock-notify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notify");
        let rx = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let n = Notifier::from_socket(Some(path.to_str().unwrap().into()));
        n.send("READY=1");
        n.send("WATCHDOG=1");
        let mut buf = [0u8; 64];
        let k = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..k], b"READY=1");
        let k = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..k], b"WATCHDOG=1");
        // Not under systemd: nothing to send to, and no error.
        Notifier::from_socket(None).send("WATCHDOG=1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_gate_is_said_counted_and_tried_again() {
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[ntp]\nserve = true\nallow = [\"192.0.2.0/24\"]\n",
        )
        .unwrap();
        let r = report_for(&s, "ts2phc-journal.txt");
        let mut m = Memory::default();
        let mut tries = 0;
        let mut fail = |_: bool| -> Result<(), String> {
            tries += 1;
            Err("506 Cannot talk to daemon".into())
        };
        let t0 = Instant::now();
        let line = ntp_gate(&s, &r, t0, &mut m, &mut fail).unwrap();
        assert!(line.contains("506"), "{line}");
        ntp_gate(&s, &r, t0 + Duration::from_secs(1), &mut m, &mut fail);
        assert_eq!(tries, 2);
        assert_eq!(m.ntp_gate_failures, 2);
    }

    #[test]
    fn without_ntp_serving_or_gnss_chrony_is_left_alone() {
        let mut never = |_: bool| -> Result<(), String> { panic!("chronyc called") };
        let s = settings();
        let r = report_for(&s, "ts2phc-journal.txt");
        assert!(ntp_gate(&s, &r, Instant::now(), &mut Memory::default(), &mut never).is_none());
        let p = Settings::parse(
            "profile = \"plain-pi\"\ninterface = \"eth0\"\n[ntp]\nserve = true\nallow = [\"192.0.2.0/24\"]\n",
        )
        .unwrap();
        let r = report_for(&p, "ts2phc-journal.txt");
        assert!(ntp_gate(&p, &r, Instant::now(), &mut Memory::default(), &mut never).is_none());
    }

    #[test]
    fn a_returning_primary_waits_then_takes_its_rank_once_locked() {
        // Restarted: uncalibrated, no GNSS lock. It waits.
        let f = fake("pmc-uncalibrated.txt", false);
        let mut m = Memory::default();
        let lines = one_pass(
            &f,
            Role::Primary,
            "ts2phc-journal-unlocked.txt",
            &mut m,
            false,
        );
        assert!(f.sets.borrow().is_empty());
        assert!(
            lines[0].starts_with("role primary: waiting to take priority1 1"),
            "{lines:?}"
        );
        // GNSS locks: it takes priority1 1, once.
        let lines = one_pass(&f, Role::Primary, "ts2phc-journal.txt", &mut m, false);
        assert_eq!(*f.sets.borrow(), vec!["priority1 1".to_string()]);
        assert_eq!(
            lines,
            vec!["role primary: priority1 set to 1 (locked to GNSS)".to_string()]
        );
        let lines = one_pass(&f, Role::Primary, "ts2phc-journal.txt", &mut m, false);
        assert!(lines.is_empty());
        assert_eq!(f.sets.borrow().len(), 1);
        assert_eq!(m.priority1_changes, 1);
        assert!(m.last_lock.is_some());
        // Unpinned: back to 128 at once, locked or not.
        one_pass(&f, Role::Auto, "ts2phc-journal-unlocked.txt", &mut m, false);
        assert_eq!(f.sets.borrow().last().unwrap(), "priority1 128");
    }

    #[test]
    fn the_honest_quality_is_announced_when_asked_and_only_on_a_change() {
        let f = fake("pmc-leading.txt", false);
        let mut m = Memory::default();
        let lines = one_pass(&f, Role::Auto, "ts2phc-journal.txt", &mut m, true);
        assert_eq!(f.sets.borrow().len(), 1);
        assert!(f.sets.borrow()[0].starts_with("SET GRANDMASTER_SETTINGS_NP clockClass 6 clockAccuracy 0xfe offsetScaledLogVariance 0xffff currentUtcOffset 37 "));
        assert!(
            f.sets.borrow()[0].ends_with("timeTraceable 1 frequencyTraceable 1 timeSource 0x20")
        );
        assert!(lines[0].starts_with("quality: class 248"), "{lines:?}");
        one_pass(&f, Role::Auto, "ts2phc-journal.txt", &mut m, true);
        assert_eq!(f.sets.borrow().len(), 1);
        // Not asked: nothing set.
        let g = fake("pmc-leading.txt", false);
        one_pass(
            &g,
            Role::Auto,
            "ts2phc-journal.txt",
            &mut Memory::default(),
            false,
        );
        assert!(g.sets.borrow().is_empty());
    }

    #[test]
    fn a_refused_set_is_counted_and_said() {
        let f = fake("pmc-leading.txt", true);
        let mut m = Memory::default();
        let lines = one_pass(&f, Role::Backup, "ts2phc-journal.txt", &mut m, false);
        assert_eq!(m.set_failures, 1);
        assert!(lines[0].contains("could not set priority1 2"), "{lines:?}");
    }

    #[test]
    fn a_sanity_alarm_is_said_and_class_6_is_not_announced() {
        let f = fake("pmc-leading.txt", false);
        let s = settings();
        let mut sources = chrony::parse_sources(&fixture("chronyc-sources.csv")).unwrap();
        for x in sources.iter_mut().filter(|x| !x.is_refclock()) {
            x.offset_s -= 0.3;
        }
        let readings = Readings {
            pmc: f.snapshot(),
            ts2phc: Some(Ok(ts2phc::last_sample(&fixture("ts2phc-journal.txt")))),
            gpsd: Ok(gpsd::parse(&fixture("gpsd-no-device.jsonl"))),
            chrony: Ok(chrony::parse_tracking(&fixture("chronyc-tracking-phc.csv")).unwrap()),
            chrony_sources: Ok(sources),
            leaps: None,
            leaps_refused: None,
            unix_now: 1_798_761_600,
            ntp: None,
        };
        let mut m = Memory::default();
        let report = status::assess_with(
            &s,
            readings,
            Role::Auto,
            None,
            &mut m.tracker,
            Duration::ZERO,
        );
        let lines = pass(&f, &report, true, Some(37), &mut m);
        assert_eq!(
            lines[0],
            "gnss sanity alarm (ntp): GNSS lock doubted, class 6 withheld"
        );
        // Never believed locked: it stays at 248, and no lock is kept.
        assert!(f.sets.borrow().is_empty(), "{:?}", f.sets.borrow());
        assert!(m.last_lock.is_none());
        // The last-lock file is to be removed.
        assert!(m.forget_lock);
    }

    #[test]
    fn an_expired_leap_file_makes_the_utc_offset_not_valid() {
        let now = 1_798_761_600; // 2027-01-01
        let fresh = LeapTable::parse("#@\t4102444800\n3692217600\t37\n");
        let expired = LeapTable::parse("#@\t3960057600\n3692217600\t37\n");
        assert_eq!(utc_offset(&fresh, now), Some(37));
        assert_eq!(utc_offset(&expired, now), None);
        assert_eq!(utc_offset(&LeapTable::default(), now), None);
        // Sent to ptp4l as not valid.
        let f = fake("pmc-leading.txt", false);
        let readings = Readings {
            pmc: f.snapshot(),
            ts2phc: Some(Ok(ts2phc::last_sample(&fixture("ts2phc-journal.txt")))),
            gpsd: Ok(gpsd::parse(&fixture("gpsd-no-device.jsonl"))),
            chrony: Ok(chrony::parse_tracking(&fixture("chronyc-tracking-phc.csv")).unwrap()),
            chrony_sources: Ok(chrony::parse_sources(&fixture("chronyc-sources.csv")).unwrap()),
            leaps: None,
            leaps_refused: None,
            unix_now: now,
            ntp: None,
        };
        let report = status::assess(&settings(), readings, Role::Auto, None);
        pass(
            &f,
            &report,
            true,
            utc_offset(&expired, now),
            &mut Memory::default(),
        );
        let set = f.sets.borrow()[0].clone();
        assert!(set.contains("currentUtcOffsetValid 0"), "{set}");
    }

    #[test]
    fn the_leap_file_is_read_again_when_it_changes() {
        let dir = std::env::temp_dir().join(format!("anyway-clock-leaps-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("leap-seconds.list");
        std::fs::write(&p, "3692217600\t37\n").unwrap();
        let mut c = LeapCache::new(p.to_str().unwrap().to_string());
        c.check_every = Duration::ZERO;
        assert_eq!(c.get().as_ref().unwrap().entries.len(), 1);
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&p, "#@\t4102444800\n3692217600\t37\n4102444800\t38\n").unwrap();
        // Force a different modification time where the clock is coarse.
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        let t = c.get().as_ref().unwrap();
        assert_eq!(t.entries.len(), 2);
        assert!(t.expires.is_some());
        assert!(c.refused.is_none());
        // Half written (fewer entries): refused, the table kept.
        std::fs::write(&p, "3692217600\t37\n").unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(10))
            .unwrap();
        assert_eq!(c.get().as_ref().unwrap().entries.len(), 2);
        assert!(c
            .refused
            .as_ref()
            .unwrap()
            .contains("fewer than the 2 held"));
        // Gone: refused, the table kept.
        std::fs::remove_file(&p).unwrap();
        c.mtime = Some(SystemTime::UNIX_EPOCH);
        assert_eq!(c.get().as_ref().unwrap().entries.len(), 2);
        assert!(c.refused.as_ref().unwrap().contains("kept"));
        // Whole again: taken.
        std::fs::write(&p, "#@\t4102444800\n3692217600\t37\n4102444800\t38\n").unwrap();
        assert!(c.get().is_ok());
        assert!(c.refused.is_none());
        std::fs::remove_file(&p).unwrap();
        f.set_modified(SystemTime::now()).ok();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
