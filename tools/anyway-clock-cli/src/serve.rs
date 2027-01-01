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
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyway_clock_core::files::write_atomic;
use anyway_clock_core::lock::Hold;
use anyway_clock_core::metrics::{self, Context};
use anyway_clock_core::pin::{self, Action, Role};
use anyway_clock_core::pmc::{GrandmasterSettings, Management, Pmc};
use anyway_clock_core::quality::State;
use anyway_clock_core::sanity::{self, Tracker};
use anyway_clock_core::settings::Settings;
use anyway_clock_core::sm::LeapTable;
use anyway_clock_core::status::{self, Report};
use anyway_clock_core::ts2phc;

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
    /// Run without the fail-safe timer (`--without-failsafe`): for a
    /// bench with no systemd. Nothing then takes a class back when
    /// `serve` dies.
    pub without_failsafe: bool,
    /// The folder of the rendered configs (the settings file's).
    pub rendered: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            metrics: None,
            apply_quality: false,
            identities: false,
            interval: Duration::from_secs(1),
            without_failsafe: false,
            rendered: None,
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
    /// The grandmaster settings last sent and answered.
    pub sent: Option<GrandmasterSettings>,
    /// After the last pass ptp4l answered and announces no more than the
    /// clock can show: the heartbeat may be written.
    pub claim_in_hand: bool,
    /// Why nothing above what ptp4l starts with may be announced (the
    /// fail-safe guard is not there to take it back); None: it may.
    pub withhold: Option<String>,
}

/// How often the NTP gate is sent again unchanged: chronyd, restarted,
/// reads its config's `noselect` back.
pub const NTP_GATE_REFRESH: Duration = Duration::from_secs(60);

/// Serving NTP on a GNSS clock: lets chrony select the card's clock only
/// while the clock says it is locked (class 6), so chrony answers at
/// stratum 1 only then, and NTP's stratum goes by the same rule as the
/// class ([`anyway_clock_core::lock`]). chrony cannot see the lock itself: to it a free-running card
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

/// The UTC part of what is announced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Utc {
    /// currentUtcOffset (TAI less UTC), seconds.
    pub offset: i16,
    /// currentUtcOffsetValid: the offset and the leap flags are known to
    /// be right (IEEE 1588-2019 8.2.4.3).
    pub valid: bool,
    /// leap61
    pub leap61: bool,
    /// leap59
    pub leap59: bool,
}

/// The UTC offset and leap flags for ptp4l at `unix_now`, from the
/// leap-seconds table (the file ts2phc converts the receiver's UTC with).
/// Valid only when the table covers now, has not passed its `#@` expiry,
/// and `date_trusted`: the date that picks the table's entry is the
/// system clock's, which is trusted only while chrony is synchronised.
/// Otherwise the offset is the table's best (37 without one), sent as not
/// valid, and no leap second is announced.
pub fn utc(leaps: &LeapTable, unix_now: i64, date_trusted: bool) -> Utc {
    let p = leaps.utc_properties(unix_now);
    match p.offset {
        Some(offset) if date_trusted => Utc {
            offset,
            valid: true,
            leap61: p.leap61,
            leap59: p.leap59,
        },
        _ => Utc {
            offset: leaps.offset_at(unix_now).unwrap_or(37),
            valid: false,
            leap61: false,
            leap59: false,
        },
    }
}

/// Everything ptp4l should announce as a grandmaster now.
///
/// A clock that has not been locked (free-running, or doubted with no
/// lock before) has a card clock nobody set: its timescale is arbitrary,
/// so ptpTimescale, the UTC offset's validity and the leap flags are all
/// false (IEEE 1588-2019 9.4), which is also what ptp4l starts with.
pub fn wanted(report: &Report, utc: &Utc) -> GrandmasterSettings {
    let h = report.honest;
    let set = !matches!(report.state, State::FreeRunning | State::Doubted(None));
    GrandmasterSettings {
        quality: h.quality,
        utc_offset: utc.offset,
        leap61: set && utc.leap61,
        leap59: set && utc.leap59,
        utc_offset_valid: set && utc.valid,
        ptp_timescale: set,
        time_traceable: h.time_traceable,
        frequency_traceable: h.time_traceable,
        time_source: h.time_source,
    }
}

/// True when `a` claims more than `b` in any field: a better quality, a
/// traceability, a timescale or a UTC validity that `b` does not have.
pub fn claims_more(a: &GrandmasterSettings, b: &GrandmasterSettings) -> bool {
    status::overstates(a.quality, b.quality)
        || (a.time_traceable && !b.time_traceable)
        || (a.frequency_traceable && !b.frequency_traceable)
        || (a.ptp_timescale && !b.ptp_timescale)
        || (a.utc_offset_valid && !b.utc_offset_valid)
}

/// How long a heartbeat stands beyond the pass interval: a pass may take
/// about 20 s when every program it runs reaches its time limit.
pub const HEARTBEAT_MARGIN: Duration = Duration::from_secs(30);

/// The heartbeat file's text: the time since boot it was written at, and
/// for how many seconds it stands: the time to the next one (`interval`,
/// or [`WATCHDOG_STEP`] of a longer wait) plus [`HEARTBEAT_MARGIN`].
pub fn heartbeat_text(uptime_s: f64, interval: Duration) -> String {
    format!(
        "{} {}\n",
        uptime_s as u64,
        (interval.min(WATCHDOG_STEP) + HEARTBEAT_MARGIN).as_secs()
    )
}

/// What `serve` asks of chrony, for the root helper to apply
/// (`anyway-clock-failsafe ntp`): the word "open" (the card's clock may
/// be selected) or "closed". `serve` is not root and chronyd takes
/// `selectopts` from root or its own user only. The helper gives "open"
/// only with a fresh heartbeat beside it. When "closed" cannot be written
/// the file is removed: no file is closed too.
pub fn write_gate(path: &Path, open: bool) -> Result<(), String> {
    let text = if open { "open\n" } else { "closed\n" };
    match write_atomic(path, text, false) {
        Ok(()) => Ok(()),
        Err(e) if !open => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(r) if r.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(format!("{}: {e}", path.display())),
        },
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The management socket in a rendered `ptp4l.conf`, when it is not the
/// one the settings give: the config (and the ptp4l running from it) was
/// rendered by another version of this program.
pub fn stale_socket(rendered: &str, uds: &str) -> Option<String> {
    rendered
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            (w.next() == Some("uds_address")).then(|| w.next())?
        })
        .find(|v| v.starts_with('/'))
        .filter(|v| *v != uds)
        .map(str::to_string)
}

/// Writes the heartbeat: "serve is running and ptp4l announces no more
/// than the clock can show". `anyway-clock-failsafe check` (a systemd
/// timer) returns ptp4l to class 248 when it is missing or too old, so a
/// `serve` that died, hung or lost its hold on ptp4l cannot leave a good
/// class standing. Time since boot, not the wall clock: a step of the
/// system clock does not age or freshen it.
pub fn write_heartbeat(path: &Path, interval: Duration) -> Result<(), String> {
    let text = heartbeat_text(ts2phc::uptime()?, interval);
    write_atomic(path, &text, false).map_err(|e| format!("{}: {e}", path.display()))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One pass's decisions, given what was read. Returns the lines to say,
/// and leaves in `memory.claim_in_hand` whether ptp4l now announces no
/// more than the clock can show.
///
/// `before_raise` runs before any SET that does not lower what ptp4l
/// announces. It tells the fail-safe guard (the heartbeat,
/// which is true at that moment: ptp4l announces no more than can be
/// shown; and the guard's mark removed); when that fails nothing is
/// raised, since the guard would take it back at the end of every lease.
pub fn pass_gated(
    management: &dyn Management,
    report: &Report,
    apply_quality: bool,
    utc: &Utc,
    memory: &mut Memory,
    before_raise: &mut dyn FnMut() -> Result<(), String>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if report.believed {
        // When the sample was taken, not when it was read.
        let age = match &report.readings.ts2phc {
            Some(Ok(Some(s))) => Duration::from_millis(s.age_ms),
            _ => Duration::ZERO,
        };
        let now = Instant::now();
        memory.last_lock = Some(now.checked_sub(age).unwrap_or(now));
    }
    if matches!(report.state, State::Doubted(_)) {
        // The lock before the doubt is no ground for holdover (the lock's
        // rule forgets that it had settled); also forget it on disk, so `status` and a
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
    // A journal that cannot be read shows no pulse: the honest figure is
    // then the one for "not locked now" (holdover from the last believed
    // lock, then degraded), as the NTP gate takes it in the same pass. A
    // class kept because nothing could be seen would be a claim with
    // nothing behind it.
    let mut want = wanted(report, utc);
    if let Some(why) = &memory.withhold {
        // Nothing would take a claim back: none is made.
        let honest = want;
        want = GrandmasterSettings {
            utc_offset: honest.utc_offset,
            ..GrandmasterSettings::startup(honest.quality.variance)
        };
        if honest != want {
            lines.push(format!(
                "quality: {} withheld, class 248 announced: {why}",
                status::quality_text(honest.quality)
            ));
        }
    }
    let current = report.readings.pmc.grandmaster.as_ref().ok().copied();
    memory.claim_in_hand = match (report.announced(), current) {
        // ptp4l does not answer: what it announces is not known.
        (None, _) => false,
        (Some(_), Some(c)) => !claims_more(&c, &want),
        // The quality is known, the rest is not: in hand only once a SET
        // of exactly this has been answered.
        (Some(a), None) => !status::overstates(a, want.quality) && memory.sent == Some(want),
    };
    if apply_quality {
        if let Some(announced) = report.announced() {
            // Every field is compared, every pass: the UTC offset, its
            // validity and the leap flags change while the class stands.
            let differs = match current {
                Some(c) => c != want,
                None => announced != want.quality || memory.sent != Some(want),
            };
            // A SET that takes nothing back gives something: the guard
            // is told first.
            let lowers = match current {
                Some(c) => claims_more(&c, &want),
                None => status::overstates(announced, want.quality),
            };
            let told = if differs && !lowers {
                before_raise()
            } else {
                Ok(())
            };
            if let Err(e) = &told {
                lines.push(format!(
                    "quality: {} not raised to {}: the fail-safe guard could not be told ({e})",
                    status::quality_text(announced),
                    status::quality_text(want.quality)
                ));
            }
            if differs && told.is_ok() {
                match management.set_grandmaster_settings(&want) {
                    Ok(()) => {
                        memory.sent = Some(want);
                        memory.claim_in_hand = true;
                        if announced != want.quality {
                            lines.push(format!(
                                "quality: {} -> {} ({})",
                                status::quality_text(announced),
                                status::quality_text(want.quality),
                                report.state
                            ));
                        } else {
                            lines.push(format!(
                                "time properties: currentUtcOffset {}{}{}{}, {} timescale, {}",
                                want.utc_offset,
                                if want.utc_offset_valid {
                                    ""
                                } else {
                                    " (not valid)"
                                },
                                if want.leap61 { ", leap61" } else { "" },
                                if want.leap59 { ", leap59" } else { "" },
                                if want.ptp_timescale {
                                    "PTP"
                                } else {
                                    "arbitrary"
                                },
                                if want.time_traceable {
                                    "traceable"
                                } else {
                                    "not traceable"
                                },
                            ));
                        }
                    }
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
/// once, WATCHDOG after each pass that ran to its end, so a hung `serve`
/// is killed and restarted by the unit's `WatchdogSec` (and its
/// `ExecStopPost` returns ptp4l to class 248 and puts chrony's noselect
/// back). Not under systemd: does nothing.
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

/// The role for this pass from a read of the role file. A file that
/// cannot be read or is not a role does not unpin the clock: the last
/// role read is kept (auto when there has been none), and the error is
/// said once.
pub fn kept_role(
    read: Result<Role, String>,
    last: &mut Option<Role>,
    said: &mut Option<String>,
) -> Role {
    match read {
        Ok(r) => {
            *said = None;
            *last = Some(r);
            r
        }
        Err(e) => {
            let role = last.unwrap_or(Role::Auto);
            if said.as_ref() != Some(&e) {
                eprintln!("anyway-clock: {e}; the role stays {role}");
                *said = Some(e);
            }
            role
        }
    }
}

/// The longest sleep between watchdog messages (and heartbeats).
pub const WATCHDOG_STEP: Duration = Duration::from_secs(5);

/// The timer that runs the fail-safe guard.
const GUARD_TIMER: &str = "anyway-clock-failsafe.timer";
/// How often its presence is checked.
const GUARD_CHECK: Duration = Duration::from_secs(30);

/// The oneshot the timer runs.
const GUARD_CHECK_UNIT: &str = "anyway-clock-failsafe.service";

/// What is known of the fail-safe guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Guard {
    /// Its timer is active and its last check did not fail.
    Active,
    /// A definite no, with the reason and what to do.
    Missing(String),
    /// systemd gave no answer (in time): not known.
    Unknown(String),
}

/// Whether the fail-safe guard is there: its timer active (`systemctl
/// is-active`) and its last check not failed (`is-failed`: a script that
/// is not installed fails every run). Without it a class given to ptp4l
/// would stand when `serve` is gone. A systemctl that does not answer in
/// `timeout`, cannot be run, or complains (no bus) is "not known", not
/// "no".
pub fn guard_state(systemctl: &str, timeout: Duration) -> Guard {
    // `--quiet`: an honest "no" is an exit status with nothing said.
    let ask = |verb: &str, unit: &str| -> Result<bool, String> {
        let args = [verb, "--quiet", unit].map(String::from);
        match anyway_clock_core::run::Command::new(systemctl, &args, timeout).output() {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::Other && e.to_string().ends_with(": ") => {
                Ok(false)
            }
            Err(e) => Err(e.to_string()),
        }
    };
    let fix =
        "install and start it (docs/getting-started.md step 5), or run with --without-failsafe";
    match ask("is-active", GUARD_TIMER) {
        Ok(true) => {}
        Ok(false) => {
            return Guard::Missing(format!(
                "the fail-safe timer ({GUARD_TIMER}) is not active: {fix}"
            ));
        }
        Err(e) => return Guard::Unknown(format!("whether the fail-safe timer is active: {e}")),
    }
    // is-failed succeeds when the unit HAS failed.
    match ask("is-failed", GUARD_CHECK_UNIT) {
        Ok(true) => Guard::Missing(format!(
            "the fail-safe check ({GUARD_CHECK_UNIT}) fails: see its journal; {fix}"
        )),
        Ok(false) => Guard::Active,
        Err(e) => Guard::Unknown(format!("whether the fail-safe check works: {e}")),
    }
}

/// How many answers of "not known" in a row withhold the class.
const GUARD_UNKNOWN_LIMIT: u32 = 3;

/// Turns what is known of the guard, look after look, into "withhold or
/// not": a definite no at once, "not known" only after
/// [`GUARD_UNKNOWN_LIMIT`] in a row (one slow systemctl must not take a
/// healthy clock to class 248 and back).
#[derive(Debug, Default)]
pub struct GuardWatch {
    unknown: u32,
    /// The guard has been seen active at least once.
    seen: bool,
}

impl GuardWatch {
    /// Takes one look's result into `withhold`. True: look again on the
    /// next pass, not in [`GUARD_CHECK`].
    pub fn take(&mut self, guard: Guard, withhold: &mut Option<String>) -> bool {
        match guard {
            Guard::Active => {
                self.unknown = 0;
                self.seen = true;
                *withhold = None;
                false
            }
            Guard::Missing(why) => {
                self.unknown = 0;
                *withhold = Some(why);
                false
            }
            Guard::Unknown(why) => {
                self.unknown += 1;
                // Never yet seen: nothing is given on "not known".
                if (!self.seen || self.unknown >= GUARD_UNKNOWN_LIMIT) && withhold.is_none() {
                    *withhold = Some(format!(
                        "the fail-safe guard could not be asked after {} times ({why})",
                        self.unknown
                    ));
                }
                true
            }
        }
    }
}

/// linuxptp's default management socket, where an install from before
/// this program's own socket folder has its ptp4l.
const LEGACY_SOCKET: &str = "/var/run/ptp4l";

/// The old default socket, when it exists and is not the one the settings
/// name: a ptp4l from old units may still run there, out of reach, with
/// the class it was last given.
pub fn legacy_socket(uds: &str, exists: &dyn Fn(&str) -> bool) -> Option<&'static str> {
    let plain = |p: &str| p.replace("/var/run/", "/run/");
    (plain(uds) != plain(LEGACY_SOCKET) && exists(LEGACY_SOCKET)).then_some(LEGACY_SOCKET)
}

/// Sets the ptp4l on `socket` back to what ptp4l starts with, and says
/// what was found.
fn set_back(settings: &Settings, socket: &str) -> String {
    let pmc = Pmc {
        program: settings.linuxptp.pmc.clone(),
        uds_ro: socket.to_string(),
        uds: socket.to_string(),
        domain: settings.domain,
        timeout: Duration::from_secs(3),
    };
    match pmc.snapshot().grandmaster {
        Ok(g) => {
            let start = GrandmasterSettings {
                utc_offset: g.utc_offset,
                ..GrandmasterSettings::startup(g.quality.variance)
            };
            if g == start {
                "ptp4l there announces class 248".to_string()
            } else {
                match pmc.set_grandmaster_settings(&start) {
                    Ok(()) => format!(
                        "ptp4l there was set back from class {} to class 248",
                        g.quality.class
                    ),
                    Err(e) => format!(
                        "ptp4l there announces class {} and could NOT be set back ({e}): stop it",
                        g.quality.class
                    ),
                }
            }
        }
        Err(e) => format!("no ptp4l answers there ({e})"),
    }
}

/// The lock is remembered as an `Instant`, which stops while the machine
/// sleeps: after a sleep the time since the lock is not known, so the
/// lock is forgotten (no holdover is claimed from it). `asleep` is the
/// time spent asleep since boot (CLOCK_BOOTTIME less CLOCK_MONOTONIC).
/// True when a sleep was seen.
pub fn forget_lock_after_sleep(seen: &mut Option<f64>, asleep: f64, memory: &mut Memory) -> bool {
    let slept = seen.is_some_and(|before| asleep - before > 0.5);
    *seen = Some(asleep);
    if slept {
        memory.last_lock = None;
        memory.last_lock_written = None;
        memory.tracker.lock = Hold::default();
        memory.forget_lock = true;
    }
    slept
}

/// The program was replaced and the configs were not rendered again: the
/// running ptp4l listens where the old version put its socket, out of
/// this version's reach, with whatever class it was last given and (the
/// old units) nothing to take it back. Sets that ptp4l back to what it
/// starts with, and says what to do. `Some`: serve must not go on.
fn refuse_stale_install(settings: &Settings, options: &Options) -> Option<String> {
    let conf = options.rendered.as_ref()?.join("ptp4l.conf");
    let old = stale_socket(
        &std::fs::read_to_string(&conf).ok()?,
        &settings.linuxptp.uds,
    )?;
    let done = set_back(settings, &old);
    Some(format!(
        "{} is from another version of anyway-clock: its management socket is {old}, this version's is {}. {done}. Render the configs again and install this version's units (run provisioning again, or docs/getting-started.md steps 4 and 5)",
        conf.display(),
        settings.linuxptp.uds
    ))
}

/// Runs until killed.
pub fn run(
    settings: &Settings,
    options: &Options,
    role_path: &Path,
    last_lock_path: &Path,
    version: &str,
) -> Result<ExitCode, String> {
    if let Some(why) = refuse_stale_install(settings, options) {
        return Err(why);
    }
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
    let programs = crate::clock::programs();
    let mut memory_restore = None;
    let mut leaps = LeapCache::new(status::leapfile_path(settings));
    let held_path = last_lock_path.with_file_name("sanity-held");
    let mut held_written = String::new();
    let hold_path = last_lock_path.with_file_name("lock-state");
    let mut hold_written = String::new();
    let hold_left = std::fs::read_to_string(&hold_path).unwrap_or_default();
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
    // A loss that began before a restart is not over with the restart.
    memory.tracker.lock = Hold::restored(&hold_left);
    if let Some(left) = memory_restore {
        memory.tracker.restore(started.elapsed(), left);
        if left.iter().any(Option::is_some) {
            eprintln!("anyway-clock: GNSS sanity alarms held from before the restart");
        }
    }
    let mut last_role_error = None;
    let mut last_role = None;
    let heartbeat_path = last_lock_path.with_file_name("heartbeat");
    let raised_path = last_lock_path.with_file_name("raised");
    let gate_path = last_lock_path.with_file_name("ntp-gate");
    let mut heartbeat_said = None;
    let mut guard_checked: Option<Instant> = None;
    let mut guard_watch = GuardWatch::default();
    let mut guard_again = false;
    let mut asleep_seen = None;
    let mut legacy_checked: Option<Instant> = None;
    let mut legacy_said = String::new();
    let notifier = Notifier::from_env();
    notifier.send("READY=1");
    loop {
        let pass_start = Instant::now();
        let role = kept_role(
            pin::read_role(role_path),
            &mut last_role,
            &mut last_role_error,
        );
        let mut readings = status::read(settings, &pmc, &programs);
        let table = leaps.get().clone();
        readings.leaps = Some(table.clone());
        readings.leaps_refused = leaps.refused.clone();
        // A sleep since the last pass: how long ago the lock was is not
        // known any more, so no holdover may count from it.
        if let Ok(asleep) = crate::clock::asleep() {
            if forget_lock_after_sleep(&mut asleep_seen, asleep, &mut memory) {
                eprintln!("anyway-clock: the machine slept: the last lock is forgotten (no holdover from it)");
            }
        }
        let since = memory.last_lock.map(|t| t.elapsed());
        let report = status::assess_with(
            settings,
            readings,
            role,
            since,
            &mut memory.tracker,
            started.elapsed(),
        );
        // Is the guard there to take a class back? Asked at the start
        // and every 30 s.
        if !options.without_failsafe
            && (guard_again || guard_checked.is_none_or(|t| t.elapsed() >= GUARD_CHECK))
        {
            let guard = guard_state("systemctl", Duration::from_secs(3));
            guard_again = guard_watch.take(guard, &mut memory.withhold);
            guard_checked = Some(Instant::now());
        }
        // Our socket silent and linuxptp's default one there: a ptp4l
        // from old units, which nothing else would take a class from.
        if report.announced().is_none() && legacy_checked.is_none_or(|t| t.elapsed() >= GUARD_CHECK)
        {
            legacy_checked = Some(Instant::now());
            if let Some(old) = legacy_socket(&settings.linuxptp.uds, &|p| Path::new(p).exists()) {
                let line = format!(
                    "ptp4l does not answer on {}, and {old} exists (units from another version?): {}. Install this version's units (docs/getting-started.md step 5)",
                    settings.linuxptp.uds,
                    set_back(settings, old)
                );
                if line != legacy_said {
                    eprintln!("anyway-clock: {line}");
                    legacy_said = line;
                }
            }
        }
        // The NTP gate: serve writes what it asks for, and the root
        // helper (anyway-clock-ntp-gate.path) tells chronyd. Closing
        // comes first: the pmc SETs below may each wait for their time
        // limit, and a lost lock must reach chrony at once. Opening
        // comes after the heartbeat, without which the helper gives
        // nothing.
        let mut set = |open: bool| write_gate(&gate_path, open);
        let open = report.state == State::Locked && memory.withhold.is_none();
        let mut gate_line = None;
        if !open {
            let mut closed = report.clone();
            if closed.state == State::Locked {
                closed.state = State::FreeRunning;
            }
            gate_line = ntp_gate(settings, &closed, Instant::now(), &mut memory, &mut set);
        }
        let now = unix_now() as i64;
        let leaps = table.unwrap_or_default();
        let date_trusted = report
            .readings
            .chrony
            .as_ref()
            .is_ok_and(|t| t.synchronised());
        let utc = utc(&leaps, now, date_trusted);
        // Before anything is raised: the heartbeat (true now, ptp4l
        // announces no more than can be shown), and a note for the
        // guard, whose mark "this ptp4l has been given nothing" does not
        // stand beside it.
        let mut before_raise = || {
            write_heartbeat(&heartbeat_path, options.interval)?;
            write_atomic(&raised_path, &format!("{}\n", unix_now()), false)
                .map_err(|e| format!("{}: {e}", raised_path.display()))
        };
        let mut lines = pass_gated(
            &pmc,
            &report,
            options.apply_quality,
            &utc,
            &mut memory,
            &mut before_raise,
        );
        // The heartbeat the fail-safe guard reads: only after a pass that
        // left ptp4l announcing no more than can be shown.
        let mut beating = false;
        if memory.claim_in_hand {
            let written = write_heartbeat(&heartbeat_path, options.interval).err();
            beating = written.is_none();
            if written != heartbeat_said {
                if let Some(e) = &written {
                    eprintln!("anyway-clock: heartbeat not written ({e}): the fail-safe guard returns ptp4l to class 248, and nothing is raised until it can be");
                }
                heartbeat_said = written;
            }
        }
        if open && beating {
            gate_line = ntp_gate(settings, &report, Instant::now(), &mut memory, &mut set);
        }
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
        if held != held_written && write_atomic(&held_path, &held, false).is_ok() {
            held_written = held;
        }
        // What the clock says about its lock, for `status`.
        let hold = memory.tracker.lock.encode();
        if hold != hold_written && write_atomic(&hold_path, &hold, false).is_ok() {
            hold_written = hold;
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
        if report.believed
            && memory
                .last_lock_written
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
            && write_atomic(last_lock_path, &format!("{}\n", unix_now()), false).is_ok()
        {
            memory.last_lock_written = Some(Instant::now());
        }
        let cx = Context {
            version,
            uptime_s: started.elapsed().as_secs_f64(),
            start_time_s: start_time,
            priority1_changes: memory.priority1_changes,
            set_failures: memory.set_failures,
            identities: options.identities,
            sm_tlv: smtx::wanted(settings).then_some((memory.sm_sent, memory.sm_failures)),
            withheld: Some(memory.withhold.is_some()),
        };
        let rendered = metrics::format(settings, &report, &cx);
        if let Ok(mut t) = text.lock() {
            *t = rendered;
        }
        // The pass ran to its end: tell the watchdog. (A pass that hangs
        // sends nothing, and the unit's WatchdogSec has it killed.)
        notifier.send("WATCHDOG=1");
        // Sleep in steps, so a long --interval stays inside WatchdogSec.
        while let Some(rest) = options.interval.checked_sub(pass_start.elapsed()) {
            if rest.is_zero() {
                break;
            }
            std::thread::sleep(rest.min(WATCHDOG_STEP));
            notifier.send("WATCHDOG=1");
            // The heartbeat at least every 5 s, so that it stands no
            // longer at a long --interval than at a short one.
            if beating {
                beating = write_heartbeat(&heartbeat_path, options.interval).is_ok();
            }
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

    /// A pass with a guard that can always be told.
    fn pass(
        management: &dyn Management,
        report: &Report,
        apply_quality: bool,
        utc: &Utc,
        memory: &mut Memory,
    ) -> Vec<String> {
        pass_gated(management, report, apply_quality, utc, memory, &mut || {
            Ok(())
        })
    }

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
            if self.refuse {
                return Err(Error::Refused("GRANDMASTER_SETTINGS_NP".into()));
            }
            self.sets.borrow_mut().push(s.command());
            let mut snap = self.snapshot.borrow_mut();
            if let Ok(d) = snap.default.as_mut() {
                d.quality = s.quality;
            }
            if snap.grandmaster.is_ok() {
                snap.grandmaster = Ok(*s);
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

    /// The UTC offset known and valid, no leap second near.
    const UTC37: Utc = Utc {
        offset: 37,
        valid: true,
        leap61: false,
        leap59: false,
    };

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
            chrony_leap: None,
            ts2phc_recent: None,
            igc_patched: None,
            leaps_refused: None,
            unix_now: 1_798_761_600,
            ntp: None,
            uptime: None,
        };
        let report = status::assess(&s, readings, role, memory.last_lock.map(|t| t.elapsed()));
        pass(f, &report, apply, &UTC37, memory)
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
            chrony_leap: None,
            ts2phc_recent: None,
            igc_patched: None,
            leaps_refused: None,
            unix_now: 1_798_761_600,
            ntp: None,
            uptime: None,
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
    fn seconds_missing_for_minutes_flap_neither_ptp_nor_ntp() {
        // The real board's journal (the fixtures' README): up to 40 % of
        // a minute's seconds missing, for minutes. What ptp4l is given and
        // what chrony is asked, pass by pass.
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\ndomain = 110\n[ntp]\nserve = true\nallow = [\"192.0.2.0/24\"]\n",
        )
        .unwrap();
        let text = fixture("ts2phc-journal-late-rmc.txt");
        let f = fake("pmc-leading.txt", false);
        let base = report_for(&s, "ts2phc-journal.txt").readings;
        let mut m = Memory::default();
        let t0 = Instant::now();
        let mut gate = Vec::new();
        for second in 1001..1820u32 {
            let now = f64::from(second);
            let readings = Readings {
                pmc: f.snapshot(),
                ts2phc: Some(ts2phc::from_journal(&text, now, Duration::from_secs(20))),
                ts2phc_recent: ts2phc::Recent::from_journal(&text, now, 100),
                ..base.clone()
            };
            // The passes run at once here: the journal's last good sample
            // says how long ago the lock was, memory only that there was one.
            let since = m.last_lock.map(|_| Duration::from_secs(20));
            let at = Duration::from_secs(u64::from(second));
            let r = status::assess_with(&s, readings, Role::Auto, since, &mut m.tracker, at);
            pass(&f, &r, true, &UTC37, &mut m);
            let mut set = |open: bool| {
                if gate.last() != Some(&open) {
                    gate.push(open);
                }
                Ok(())
            };
            ntp_gate(&s, &r, t0 + at, &mut m, &mut set);
        }
        let classes: Vec<String> = f
            .sets
            .borrow()
            .iter()
            .filter_map(|c| {
                let mut w = c.split_whitespace();
                w.find(|x| *x == "clockClass")?;
                w.next().map(str::to_string)
            })
            .collect();
        assert_eq!(classes, ["6", "7", "6"]);
        assert_eq!(gate, [true, false, true]);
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

    /// A pass on given ts2phc and settings, with a short time since the
    /// last lock when one is remembered.
    fn pass_with(
        f: &Fake,
        s: &Settings,
        ts: Option<Result<Option<ts2phc::Sample>, String>>,
        memory: &mut Memory,
    ) -> (Report, Vec<String>) {
        let readings = Readings {
            pmc: f.snapshot(),
            ts2phc: ts,
            gpsd: Ok(gpsd::parse(&fixture("gpsd-no-device.jsonl"))),
            chrony: Ok(chrony::parse_tracking(&fixture("chronyc-tracking-phc.csv")).unwrap()),
            chrony_sources: Ok(chrony::parse_sources(&fixture("chronyc-sources.csv")).unwrap()),
            leaps: None,
            chrony_leap: None,
            ts2phc_recent: None,
            igc_patched: None,
            leaps_refused: None,
            unix_now: 1_798_761_600,
            ntp: None,
            uptime: None,
        };
        let since = memory.last_lock.map(|t| t.elapsed());
        let report = status::assess(s, readings, Role::Auto, since);
        let lines = pass(f, &report, true, &UTC37, memory);
        (report, lines)
    }

    fn locked_sample() -> Option<Result<Option<ts2phc::Sample>, String>> {
        Some(Ok(ts2phc::last_sample(&fixture("ts2phc-journal.txt"))))
    }

    #[test]
    fn an_unreadable_journal_takes_class_6_down() {
        // I1: locked and announcing class 6, then ts2phc's journal cannot
        // be read (journalctl timed out, or said nothing). Nothing shows a
        // pulse, so the class is the one for "not locked now": holdover
        // with a stated drift budget, else degraded. It is not kept.
        for (extra, class) in [
            ("", 187u8),
            ("[oscillator]\nholdover_drift_ppb = 10.0\n", 7u8),
        ] {
            let s = Settings::parse(&format!(
                "profile = \"timehat\"\ninterface = \"eth1\"\ndomain = 110\n{extra}"
            ))
            .unwrap();
            let f = fake("pmc-leading.txt", false);
            let mut m = Memory::default();
            let (r, _) = pass_with(&f, &s, locked_sample(), &mut m);
            assert_eq!(r.state, State::Locked);
            assert_eq!(f.snapshot().default.unwrap().quality.class, 6);
            let unreadable = Some(Err("journalctl did not finish in 3s".to_string()));
            let (r, lines) = pass_with(&f, &s, unreadable, &mut m);
            assert_eq!(r.gnss, anyway_clock_core::quality::Gnss::Unknown);
            assert_eq!(
                f.snapshot().default.unwrap().quality.class,
                class,
                "{lines:?}"
            );
            let set = f.sets.borrow().last().unwrap().clone();
            assert!(set.contains(&format!("clockClass {class} ")), "{set}");
            if class == 187 {
                assert!(set.contains("timeTraceable 0"), "{set}");
            }
        }
        // Never locked and unreadable: 248 stays, nothing is sent.
        let f = fake("pmc-leading.txt", false);
        let unreadable = Some(Err("no permission".to_string()));
        pass_with(&f, &settings(), unreadable, &mut Memory::default());
        assert!(f.sets.borrow().is_empty(), "{:?}", f.sets.borrow());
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
            chrony_leap: None,
            ts2phc_recent: None,
            igc_patched: None,
            leaps_refused: None,
            unix_now: 1_798_761_600,
            ntp: None,
            uptime: None,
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
        let lines = pass(&f, &report, true, &UTC37, &mut m);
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
        assert_eq!(utc(&fresh, now, true), UTC37);
        let not_valid = Utc {
            valid: false,
            ..UTC37
        };
        assert_eq!(utc(&expired, now, true), not_valid);
        assert_eq!(utc(&LeapTable::default(), now, true), not_valid);
        // The date that picks the table's entry is the system clock's: not
        // synchronised, the offset is a guess and is sent as not valid.
        assert_eq!(utc(&fresh, now, false), not_valid);
        // Sent to ptp4l as not valid.
        let f = fake("pmc-leading.txt", false);
        let mut m = Memory::default();
        pass_utc(&f, &utc(&expired, now, true), &mut m);
        let set = f.sets.borrow()[0].clone();
        assert!(set.contains("clockClass 6 "), "{set}");
        assert!(set.contains("currentUtcOffsetValid 0"), "{set}");
    }

    /// A locked pass with the given UTC properties.
    fn pass_utc(f: &Fake, utc: &Utc, memory: &mut Memory) -> Vec<String> {
        let readings = Readings {
            pmc: f.snapshot(),
            ts2phc: locked_sample(),
            gpsd: Ok(gpsd::parse(&fixture("gpsd-no-device.jsonl"))),
            chrony: Ok(chrony::parse_tracking(&fixture("chronyc-tracking-phc.csv")).unwrap()),
            chrony_sources: Ok(chrony::parse_sources(&fixture("chronyc-sources.csv")).unwrap()),
            leaps: None,
            chrony_leap: None,
            ts2phc_recent: None,
            igc_patched: None,
            leaps_refused: None,
            unix_now: 1_798_761_600,
            ntp: None,
            uptime: None,
        };
        let report = status::assess(&settings(), readings, Role::Auto, None);
        assert_eq!(report.state, State::Locked);
        pass(f, &report, true, utc, memory)
    }

    #[test]
    fn the_utc_offset_and_leap_flags_follow_the_table_while_the_class_stands() {
        // I4: the class does not change, the rest of what is announced
        // does. Every field is compared every pass.
        let f = fake("pmc-leading.txt", false);
        let mut m = Memory::default();
        pass_utc(&f, &UTC37, &mut m);
        assert_eq!(f.sets.borrow().len(), 1);
        assert!(f.sets.borrow()[0].contains(
            "currentUtcOffset 37 leap61 0 leap59 0 currentUtcOffsetValid 1 ptpTimescale 1 "
        ));
        // Nothing changed: nothing sent.
        assert!(pass_utc(&f, &UTC37, &mut m).is_empty());
        assert_eq!(f.sets.borrow().len(), 1);
        // The leap file expires while locked: the offset is no longer
        // known to be right, and that is announced.
        let expired = Utc {
            valid: false,
            ..UTC37
        };
        let lines = pass_utc(&f, &expired, &mut m);
        assert_eq!(f.sets.borrow().len(), 2);
        assert!(f.sets.borrow()[1].contains("clockClass 6 "));
        assert!(f.sets.borrow()[1].contains("currentUtcOffsetValid 0"));
        assert!(lines[0].starts_with("time properties:"), "{lines:?}");
        // A new file: valid again.
        pass_utc(&f, &UTC37, &mut m);
        assert!(f.sets.borrow()[2].contains("currentUtcOffsetValid 1"));
        // The last 12 hours before a leap second: leap61 is announced.
        let leap = Utc {
            leap61: true,
            ..UTC37
        };
        pass_utc(&f, &leap, &mut m);
        assert!(f.sets.borrow()[3].contains("currentUtcOffset 37 leap61 1 leap59 0 "));
        // After it: the new offset, the flag down.
        let after = Utc {
            offset: 38,
            ..UTC37
        };
        pass_utc(&f, &after, &mut m);
        assert!(f.sets.borrow()[4].contains("currentUtcOffset 38 leap61 0 leap59 0 "));
        // An offset looked up from a wrong date at first lock does not
        // stay: the date corrected, the next pass sends the right one.
        let g = fake("pmc-leading.txt", false);
        let mut m = Memory::default();
        pass_utc(
            &g,
            &Utc {
                offset: 36,
                ..UTC37
            },
            &mut m,
        );
        pass_utc(&g, &UTC37, &mut m);
        assert!(g.sets.borrow()[0].contains("currentUtcOffset 36 "));
        assert!(g.sets.borrow()[1].contains("currentUtcOffset 37 "));
        assert_eq!(m.set_failures, 0);
    }

    #[test]
    fn the_leap_flags_come_from_the_table() {
        let leap = 1_814_400_000i64; // 2027-07-01 00:00:00 UTC
        let t = LeapTable::parse(&format!(
            "#@\t4102444800\n3692217600\t37\n{}\t38\n",
            leap + 2_208_988_800
        ));
        assert_eq!(utc(&t, leap - 86_400, true), UTC37);
        assert_eq!(
            utc(&t, leap - 3600, true),
            Utc {
                leap61: true,
                ..UTC37
            }
        );
        assert_eq!(
            utc(&t, leap, true),
            Utc {
                offset: 38,
                ..UTC37
            }
        );
        // With a date that is not trusted no leap second is announced.
        assert!(!utc(&t, leap - 3600, false).leap61);
    }

    #[test]
    fn a_clock_that_never_locked_announces_what_ptp4l_started_with() {
        // Nothing to say at 248: no SET, and nothing claimed about the
        // timescale or the UTC offset of a card clock nobody has set.
        let f = fake("pmc-leading.txt", false);
        let mut m = Memory::default();
        let (r, lines) = pass_with(
            &f,
            &settings(),
            Some(Ok(ts2phc::last_sample(&fixture(
                "ts2phc-journal-unlocked.txt",
            )))),
            &mut m,
        );
        assert_eq!(r.state, State::FreeRunning);
        assert!(f.sets.borrow().is_empty(), "{:?}", f.sets.borrow());
        assert!(lines.is_empty(), "{lines:?}");
        assert!(m.claim_in_hand);
        let w = wanted(&r, &UTC37);
        assert!(!w.ptp_timescale && !w.utc_offset_valid && !w.time_traceable);
        // Degraded after a lock: still the PTP timescale, not traceable.
        let (r, _) = pass_with(&f, &settings(), locked_sample(), &mut m);
        assert!(wanted(&r, &UTC37).ptp_timescale);
        let (r, _) = pass_with(&f, &settings(), Some(Ok(None)), &mut m);
        let w = wanted(&r, &UTC37);
        assert_eq!(w.quality.class, 187);
        assert!(w.ptp_timescale && w.utc_offset_valid && !w.time_traceable);
    }

    #[test]
    fn the_claim_is_in_hand_only_when_ptp4l_does_not_overstate() {
        // C1, M2: the heartbeat that keeps the fail-safe guard quiet is
        // written only after a pass that left ptp4l announcing no more
        // than can be shown.
        let s = settings();
        // Announced as shown: in hand.
        let f = fake("pmc-leading.txt", false);
        let mut m = Memory::default();
        pass_with(&f, &s, locked_sample(), &mut m);
        assert!(m.claim_in_hand);
        // Class 6 stands, the pulse stops, and the SET is refused: ptp4l
        // overstates, and serve cannot change it. Not in hand.
        let stuck = Fake {
            snapshot: RefCell::new(f.snapshot()),
            sets: RefCell::new(Vec::new()),
            refuse: true,
        };
        let (r, lines) = pass_with(&stuck, &s, Some(Ok(None)), &mut m);
        assert_ne!(r.state, State::Locked);
        assert!(!m.claim_in_hand, "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("could not announce")),
            "{lines:?}"
        );
        // A refused SET that would only have raised the claim leaves it
        // in hand: 248 announced while locked overstates nothing.
        let low = fake("pmc-leading.txt", true);
        let mut m = Memory::default();
        pass_with(&low, &s, locked_sample(), &mut m);
        assert!(m.claim_in_hand);
        assert_eq!(m.set_failures, 1);
        // ptp4l does not answer: nothing is known of what it announces.
        let none = fake("pmc-no-answer.txt", false);
        let mut m = Memory::default();
        pass_with(&none, &s, locked_sample(), &mut m);
        assert!(!m.claim_in_hand);
        // Not asked to announce (no --apply-quality) and ptp4l overstates
        // by a person's hand: not in hand either.
        let by_hand = fake("pmc-leading-gnss.txt", false);
        let mut m = Memory::default();
        let readings = Readings {
            ts2phc: Some(Ok(None)),
            ..report_for(&s, "ts2phc-journal.txt").readings
        };
        let readings = Readings {
            pmc: by_hand.snapshot(),
            ..readings
        };
        let report = status::assess(&s, readings, Role::Auto, None);
        pass(&by_hand, &report, false, &UTC37, &mut m);
        assert!(!m.claim_in_hand);
        assert!(by_hand.sets.borrow().is_empty());
    }

    /// A just-started ptp4l on a GNSS clock: priority1 255 from its config.
    fn just_started() -> Fake {
        let f = fake("pmc-leading.txt", false);
        {
            let mut snap = f.snapshot.borrow_mut();
            snap.default.as_mut().unwrap().priority1 = 255;
            snap.parent.as_mut().unwrap().gm_priority1 = 255;
        }
        f
    }

    fn pass_at(f: &Fake, role: Role, ts: &str, uptime_s: u64, memory: &mut Memory) -> Vec<String> {
        let readings = Readings {
            pmc: f.snapshot(),
            ts2phc: Some(Ok(ts2phc::last_sample(&fixture(ts)))),
            uptime: Some(Duration::from_secs(uptime_s)),
            ..report_for(&settings(), ts).readings
        };
        let since = memory.last_lock.map(|t| t.elapsed());
        let report = status::assess(&settings(), readings, role, since);
        pass(f, &report, true, &UTC37, memory)
    }

    #[test]
    fn after_a_reboot_it_stays_last_in_rank_until_gnss_has_locked() {
        // I3: 20 s after boot, ts2phc still stepping. priority1 stays 255.
        let f = just_started();
        let mut m = Memory::default();
        let lines = pass_at(&f, Role::Auto, "ts2phc-journal-unlocked.txt", 20, &mut m);
        assert!(f.sets.borrow().is_empty(), "{:?}", f.sets.borrow());
        assert_eq!(
            lines,
            ["role auto: waiting to take priority1 128 until locked (no GNSS lock yet in this boot; priority1 stays 255 until one, or 300 s after boot)"]
        );
        // The same a minute on: nothing new to say or do.
        assert_eq!(
            pass_at(&f, Role::Auto, "ts2phc-journal-unlocked.txt", 80, &mut m),
            lines
        );
        assert!(f.sets.borrow().is_empty());
        // GNSS locks: the rank and the class, in one pass.
        pass_at(&f, Role::Auto, "ts2phc-journal.txt", 95, &mut m);
        assert_eq!(f.sets.borrow()[0], "priority1 128");
        assert!(f.sets.borrow()[1].contains("clockClass 6 "));
        // A pinned primary takes 1 the same way, not before.
        let f = just_started();
        let mut m = Memory::default();
        pass_at(&f, Role::Primary, "ts2phc-journal-unlocked.txt", 20, &mut m);
        assert!(f.sets.borrow().is_empty());
        pass_at(&f, Role::Primary, "ts2phc-journal.txt", 30, &mut m);
        assert_eq!(f.sets.borrow()[0], "priority1 1");
        // No antenna: after the stated wait it takes its rank at 248.
        let f = just_started();
        let mut m = Memory::default();
        pass_at(&f, Role::Auto, "ts2phc-journal-unlocked.txt", 299, &mut m);
        assert!(f.sets.borrow().is_empty());
        pass_at(&f, Role::Auto, "ts2phc-journal-unlocked.txt", 300, &mut m);
        assert_eq!(*f.sets.borrow(), ["priority1 128"]);
    }

    #[test]
    fn a_role_file_that_cannot_be_read_does_not_unpin() {
        // M1: the last role read is kept; auto only when none ever was.
        let (mut last, mut said) = (None, None);
        assert_eq!(
            kept_role(Err("role: gone".into()), &mut last, &mut said),
            Role::Auto
        );
        assert_eq!(
            kept_role(Ok(Role::Primary), &mut last, &mut said),
            Role::Primary
        );
        assert!(said.is_none());
        assert_eq!(
            kept_role(
                Err("role: not auto, primary or backup".into()),
                &mut last,
                &mut said
            ),
            Role::Primary
        );
        assert!(said.is_some());
        assert_eq!(kept_role(Ok(Role::Auto), &mut last, &mut said), Role::Auto);
        assert_eq!(kept_role(Err("x".into()), &mut last, &mut said), Role::Auto);
    }

    /// A locked report against a ptp4l that announces `pmc`.
    fn locked_report(f: &Fake) -> Report {
        let readings = Readings {
            pmc: f.snapshot(),
            ts2phc: locked_sample(),
            gpsd: Ok(gpsd::parse(&fixture("gpsd-no-device.jsonl"))),
            chrony: Ok(chrony::parse_tracking(&fixture("chronyc-tracking-phc.csv")).unwrap()),
            chrony_sources: Ok(chrony::parse_sources(&fixture("chronyc-sources.csv")).unwrap()),
            leaps: None,
            chrony_leap: None,
            ts2phc_recent: None,
            igc_patched: None,
            leaps_refused: None,
            unix_now: 1_798_761_600,
            ntp: None,
            uptime: None,
        };
        status::assess(&settings(), readings, Role::Auto, None)
    }

    #[test]
    fn nothing_is_raised_unless_the_guard_can_be_told_first() {
        // The heartbeat (and the guard's mark) come before a raise: when
        // they cannot be written the class is left, not raised and then
        // taken back by the guard every lease.
        let f = fake("pmc-leading.txt", false);
        let mut m = Memory::default();
        let r = locked_report(&f);
        let lines = pass_gated(&f, &r, true, &UTC37, &mut m, &mut || {
            Err("heartbeat: No space left on device".into())
        });
        assert!(f.sets.borrow().is_empty(), "{:?}", f.sets.borrow());
        assert!(
            lines
                .iter()
                .any(|l| l.contains("not raised") && l.contains("No space left")),
            "{lines:?}"
        );
        // Told first, then raised: the gate runs before the SET.
        let seen = RefCell::new(None);
        let lines = pass_gated(&f, &r, true, &UTC37, &mut m, &mut || {
            *seen.borrow_mut() = Some(f.sets.borrow().len());
            Ok(())
        });
        assert_eq!(*seen.borrow(), Some(0));
        assert_eq!(f.sets.borrow().len(), 1, "{lines:?}");
        assert_eq!(f.snapshot().default.unwrap().quality.class, 6);
        // Lowering never asks: class 6 announced, the pulse gone.
        let readings = Readings {
            pmc: f.snapshot(),
            ts2phc: Some(Ok(None)),
            gpsd: Ok(gpsd::parse(&fixture("gpsd-no-device.jsonl"))),
            chrony: Ok(chrony::parse_tracking(&fixture("chronyc-tracking-phc.csv")).unwrap()),
            chrony_sources: Ok(chrony::parse_sources(&fixture("chronyc-sources.csv")).unwrap()),
            leaps: None,
            chrony_leap: None,
            ts2phc_recent: None,
            igc_patched: None,
            leaps_refused: None,
            unix_now: 1_798_761_600,
            ntp: None,
            uptime: None,
        };
        let r = status::assess(&settings(), readings, Role::Auto, None);
        pass_gated(&f, &r, true, &UTC37, &mut m, &mut || {
            panic!("a lowering SET must not wait for the gate")
        });
        assert_ne!(f.snapshot().default.unwrap().quality.class, 6);
    }

    #[test]
    fn without_the_guard_the_clock_stays_at_what_ptp4l_starts_with() {
        // No fail-safe timer (an old install with a new program): nothing
        // would take a class back if serve died, so none is given, and
        // one that stands is taken back.
        let f = fake("pmc-leading.txt", false);
        let mut m = Memory {
            withhold: Some("the fail-safe timer is not active".into()),
            ..Memory::default()
        };
        let r = locked_report(&f);
        let lines = pass(&f, &r, true, &UTC37, &mut m);
        assert!(f.sets.borrow().is_empty(), "{:?}", f.sets.borrow());
        assert!(
            lines
                .iter()
                .any(|l| l.contains("withheld") && l.contains("fail-safe timer")),
            "{lines:?}"
        );
        let g = fake("pmc-leading-gnss.txt", false);
        let r = locked_report(&g);
        pass(&g, &r, true, &UTC37, &mut m);
        let q = g.snapshot().grandmaster.unwrap();
        assert_eq!(q.quality.class, 248);
        assert!(!q.time_traceable && !q.ptp_timescale && !q.utc_offset_valid);
    }

    /// A stand-in systemctl: the timer's state and the check's, each
    /// "yes", "no", "slow" (does not answer in time) or "bus" (an error).
    fn fake_systemctl(dir: &Path, timer: &str, check: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join(format!("systemctl-{timer}-{check}"));
        let arm = |v: &str| match v {
            "yes" => "exit 0",
            "no" => "exit 3",
            "slow" => "sleep 30",
            _ => "echo 'Failed to connect to bus' >&2; exit 1",
        };
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\ncase \"$1 $3\" in\n\"is-active anyway-clock-failsafe.timer\") {} ;;\n\"is-failed anyway-clock-failsafe.service\") {} ;;\n*) exit 9 ;;\nesac\n",
                arm(timer),
                arm(check)
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_str().unwrap().to_string()
    }

    #[test]
    fn the_guard_must_be_there_and_working() {
        let dir = std::env::temp_dir().join(format!("anyway-clock-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let t = Duration::from_millis(300);
        assert_eq!(
            guard_state(&fake_systemctl(&dir, "yes", "no"), t),
            Guard::Active
        );
        let Guard::Missing(e) = guard_state(&fake_systemctl(&dir, "no", "no"), t) else {
            panic!("an inactive timer is a definite no");
        };
        assert!(
            e.contains("anyway-clock-failsafe.timer") && e.contains("--without-failsafe"),
            "{e}"
        );
        // The timer runs, but its check fails every time (the script is
        // not installed, say): no guard.
        let Guard::Missing(e) = guard_state(&fake_systemctl(&dir, "yes", "yes"), t) else {
            panic!("a failing check is a definite no");
        };
        assert!(
            e.contains("anyway-clock-failsafe.service") && e.contains("fails"),
            "{e}"
        );
        // No answer in time, or an error that is not an answer: not known.
        for (timer, check) in [("slow", "no"), ("bus", "no"), ("yes", "slow")] {
            assert!(
                matches!(
                    guard_state(&fake_systemctl(&dir, timer, check), t),
                    Guard::Unknown(_)
                ),
                "{timer} {check}"
            );
        }
        assert!(matches!(
            guard_state("/nonexistent/systemctl", t),
            Guard::Unknown(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_slow_answer_about_the_guard_withholds_nothing() {
        // A healthy clock must not go 6, 248, 6 because systemctl was
        // slow once: "not known" is asked again on the next pass, and
        // only three in a row withhold. A definite "no" withholds at once.
        let unknown = || Guard::Unknown("systemctl did not finish in 3s".into());
        // At the start, before the guard was ever seen, "not known"
        // gives nothing.
        let mut w = GuardWatch::default();
        let mut withhold = None;
        assert!(w.take(unknown(), &mut withhold));
        assert!(withhold.is_some());
        assert!(!w.take(Guard::Active, &mut withhold));
        assert_eq!(withhold, None);
        assert!(
            w.take(unknown(), &mut withhold),
            "asked again on the next pass"
        );
        assert_eq!(withhold, None);
        assert!(w.take(unknown(), &mut withhold));
        assert_eq!(withhold, None);
        assert!(w.take(unknown(), &mut withhold));
        assert!(
            withhold.as_deref().is_some_and(|e| e.contains("3 times")),
            "{withhold:?}"
        );
        // An answer ends it.
        assert!(!w.take(Guard::Active, &mut withhold));
        assert_eq!(withhold, None);
        // One unknown between good answers does not add up.
        w.take(unknown(), &mut withhold);
        w.take(Guard::Active, &mut withhold);
        w.take(unknown(), &mut withhold);
        w.take(unknown(), &mut withhold);
        assert_eq!(withhold, None);
        assert!(!w.take(
            Guard::Missing("the timer is not active".into()),
            &mut withhold
        ));
        assert_eq!(withhold.as_deref(), Some("the timer is not active"));
        // Not known after a definite no: still withheld.
        w.take(unknown(), &mut withhold);
        assert!(withhold.is_some());
    }

    #[test]
    fn the_old_default_socket_is_tried_when_ours_is_silent() {
        // Configs rendered again, old units, old ptp4l still running: it
        // listens on linuxptp's default socket.
        assert_eq!(
            legacy_socket("/run/anyway-ptp4l/ptp4l", &|p| p == "/var/run/ptp4l"),
            Some("/var/run/ptp4l")
        );
        assert_eq!(legacy_socket("/run/anyway-ptp4l/ptp4l", &|_| false), None);
        // The settings name that socket themselves: it is not "old".
        assert_eq!(legacy_socket("/var/run/ptp4l", &|_| true), None);
        assert_eq!(legacy_socket("/run/ptp4l", &|_| true), None);
    }

    #[test]
    fn a_sleep_forgets_the_last_lock() {
        // The lock is remembered on a clock that stops in sleep: an hour
        // asleep would read as a second, and holdover (class 7) be
        // claimed on a card nobody steered for an hour.
        let mut m = Memory {
            last_lock: Some(Instant::now()),
            last_lock_written: Some(Instant::now()),
            ..Memory::default()
        };
        let mut seen = None;
        assert!(!forget_lock_after_sleep(&mut seen, 120.0, &mut m));
        assert!(!forget_lock_after_sleep(&mut seen, 120.2, &mut m));
        assert!(m.last_lock.is_some());
        assert!(forget_lock_after_sleep(&mut seen, 3720.0, &mut m));
        assert!(m.last_lock.is_none() && m.last_lock_written.is_none() && m.forget_lock);
    }

    #[test]
    fn the_ntp_gate_file_is_one_word() {
        let dir = std::env::temp_dir().join(format!("anyway-clock-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("ntp-gate");
        write_gate(&p, true).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "open\n");
        write_gate(&p, false).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "closed\n");
        // Closing where nothing can be written: the file is removed, and
        // no file is closed to the guard.
        write_gate(&p, true).unwrap();
        let blocked = dir.join("ntp-gate.tmp");
        std::fs::create_dir_all(blocked.join("x")).unwrap();
        let r = write_gate(&p, false);
        assert!(r.is_ok() || !p.exists(), "{r:?}");
        assert!(!p.exists() || std::fs::read_to_string(&p).unwrap() == "closed\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_ptp4l_config_from_before_this_program_is_seen() {
        // The program was replaced and nothing else: the rendered config
        // (and the running ptp4l) still have the old socket.
        let old = "[global]\ndomainNumber 110\nuds_address /var/run/ptp4l\nuds_ro_address /var/run/ptp4lro\n";
        assert_eq!(
            stale_socket(old, "/run/anyway-ptp4l/ptp4l").as_deref(),
            Some("/var/run/ptp4l")
        );
        let new = "[global]\nuds_address               /run/anyway-ptp4l/ptp4l\n";
        assert_eq!(stale_socket(new, "/run/anyway-ptp4l/ptp4l"), None);
        // No such line, or no config: nothing to say.
        assert_eq!(stale_socket("[global]\n", "/run/anyway-ptp4l/ptp4l"), None);
        assert_eq!(stale_socket("uds_address relative\n", "/run/x"), None);
    }

    #[test]
    fn the_heartbeat_file_says_when_and_for_how_long() {
        assert_eq!(heartbeat_text(1234.9, Duration::from_secs(1)), "1234 31\n");
        // A long interval: it is written every 5 s of the wait, so it
        // stands no longer than at a short one.
        assert_eq!(heartbeat_text(10.0, Duration::from_secs(60)), "10 35\n");
        let dir = std::env::temp_dir().join(format!("anyway-clock-hb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("heartbeat");
        write_heartbeat(&p, Duration::from_secs(1)).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        let mut w = text.split_whitespace();
        let at: u64 = w.next().unwrap().parse().unwrap();
        let up = ts2phc::uptime().unwrap() as u64;
        assert!(at <= up && up - at <= 2, "{text} against {up}");
        assert_eq!(w.next(), Some("31"));
        let _ = std::fs::remove_dir_all(&dir);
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
