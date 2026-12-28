// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! One honest clock-quality summary from everything the clock can show:
//! ptp4l (pmc), ts2phc (its journal), gpsd and chrony, with the GNSS
//! sanity checks ([`crate::sanity`]).

use std::fmt::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use crate::chrony::{self, Tracking};
use crate::gpsd;
use crate::lock::{self, Hold};
use crate::pin::{self, Action, Lock, Role};
use crate::pmc::{ClockQuality, Management, Snapshot};
use crate::quality::{self, Gnss, Honest, State};
use crate::sanity::{self, Seen, Tracker, Verdict};
use crate::settings::Settings;
use crate::sm::LeapTable;
use crate::ts2phc::{self, Recent, Sample};

/// What was read, each source on its own.
#[derive(Debug, Clone)]
pub struct Readings {
    /// ptp4l's data sets.
    pub pmc: Snapshot,
    /// ts2phc's last servo sample (None: none in the window). Not read on
    /// the plain profile.
    pub ts2phc: Option<Result<Option<Sample>, String>>,
    /// ts2phc's last minutes, from the same read (None: not read, or no
    /// sample in them).
    pub ts2phc_recent: Option<Recent>,
    /// Whether the igc module of the running kernel is the patched one
    /// (None: not an igc card, or not known; see [`igc_patched`]).
    pub igc_patched: Option<bool>,
    /// gpsd.
    pub gpsd: Result<gpsd::Report, String>,
    /// chrony.
    pub chrony: Result<Tracking, String>,
    /// chrony's sources (for the GNSS-against-NTP check). Not read on
    /// the plain profile.
    pub chrony_sources: Result<Vec<chrony::Source>, String>,
    /// The leap seconds chronyd's installed configuration points at (None:
    /// not read, or no such configuration).
    pub chrony_leap: Option<chrony::LeapInUse>,
    /// The leap-seconds file, when read ([`read_leaps`]; `serve` keeps
    /// its own copy and re-reads it when it changes).
    pub leaps: Option<Result<LeapTable, String>>,
    /// Why `serve` refused its last re-read of the leap-seconds file and
    /// kept the table it had.
    pub leaps_refused: Option<String>,
    /// When this was read, Unix seconds.
    pub unix_now: i64,
    /// chronyd's server counters, when serving NTP (None: not serving).
    pub ntp: Option<NtpReadings>,
    /// How long the machine has been up (None: not known).
    pub uptime: Option<Duration>,
}

/// chronyd as an NTP server: its counters and its clients (root only:
/// chronyd answers these over its socket).
#[derive(Debug, Clone)]
pub struct NtpReadings {
    /// `chronyc serverstats`.
    pub serverstats: Result<chrony::ServerStats, String>,
    /// `chronyc clients`.
    pub clients: Result<Vec<chrony::Client>, String>,
}

/// How long before the leap-seconds file expires `status` starts to say so.
pub const LEAP_EXPIRY_WARNING: i64 = 60 * 86_400;

/// Why chrony does not use the card's clock although its configuration
/// says to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardUnused {
    /// No leap seconds known: `what` is missing (a path), or chrony.conf
    /// names no source of them (None).
    NoLeapSeconds {
        /// The file chrony.conf points at that is not there.
        what: Option<String>,
    },
    /// The source is configured and chrony has had no sample from it (reach 0).
    NotReached,
}

impl std::fmt::Display for CardUnused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CardUnused::NoLeapSeconds { what } => {
                write!(f, "chrony does not use the card's clock ({}): no leap seconds known", crate::render::GNSS_REFID)?;
                match what {
                    Some(w) => write!(f, " ({w} is missing)")?,
                    None => write!(f, " (chrony.conf has no leapseclist or leapsectz)")?,
                }
                write!(f, ". Run `sudo anyway-clock config --out /etc/anyway-clock`, install /etc/anyway-clock/chrony.conf as /etc/chrony/chrony.conf and restart chrony; provisioning does all three.")
            }
            CardUnused::NotReached => write!(
                f,
                "chrony does not use the card's clock ({}): its source has reach 0. Look at `chronyc sources` and the journal of chrony.",
                crate::render::GNSS_REFID
            ),
        }
    }
}

/// Whether chrony, set to use the card's clock, does not (timehat only).
pub fn card_unused(settings: &Settings, readings: &Readings) -> Option<CardUnused> {
    settings.gnss.as_ref()?;
    if let Some(leap) = &readings.chrony_leap {
        if !leap.usable() {
            return Some(CardUnused::NoLeapSeconds {
                what: leap.missing(),
            });
        }
    }
    let src = readings.chrony_sources.as_ref().ok()?;
    match chrony::reference(src, crate::render::GNSS_REFID) {
        Some(g) if g.reach == 0 => Some(CardUnused::NotReached),
        _ => None,
    }
}

/// The window for "recent" NTP clients.
pub const NTP_CLIENT_WINDOW: Duration = Duration::from_secs(3600);

/// The leap-seconds file the settings name (the timehat profile's
/// `gnss.leapfile`), else the system's.
pub fn leapfile_path(settings: &Settings) -> String {
    settings
        .gnss
        .as_ref()
        .map(|g| g.leapfile.clone())
        .unwrap_or_else(|| "/usr/share/zoneinfo/leap-seconds.list".into())
}

/// Reads a leap-seconds file.
pub fn read_leaps(path: &str) -> Result<LeapTable, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let t = LeapTable::parse(&text);
    if t.entries.is_empty() {
        return Err(format!("{path}: no entries"));
    }
    Ok(t)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Where the helper programs are, and how long each may take.
#[derive(Debug, Clone)]
pub struct Programs {
    /// journalctl
    pub journalctl: String,
    /// chronyc
    pub chronyc: String,
    /// chronyd's configuration file.
    pub chrony_conf: String,
    /// The time zone database's folder.
    pub zoneinfo: String,
    /// gpsd's address.
    pub gpsd: SocketAddr,
    /// The time limit of each.
    pub timeout: Duration,
    /// The journal's clock now: CLOCK_MONOTONIC, seconds. ts2phc's sample
    /// ages are measured on it. The default reads `/proc/uptime`, which
    /// agrees on a machine that has not slept ([`ts2phc::uptime`]); the
    /// program gives the clock itself.
    pub monotonic: fn() -> Result<f64, String>,
}

impl Default for Programs {
    fn default() -> Self {
        Programs {
            journalctl: "journalctl".into(),
            chronyc: "chronyc".into(),
            chrony_conf: "/etc/chrony/chrony.conf".into(),
            zoneinfo: "/usr/share/zoneinfo".into(),
            gpsd: SocketAddr::from(([127, 0, 0, 1], 2947)),
            timeout: Duration::from_secs(3),
            monotonic: ts2phc::uptime,
        }
    }
}

/// Whether the card behind `interface` runs on the TimeHAT project's patched
/// igc (built with DKMS, under `updates/dkms`), which stamps rising edges
/// only, or on the stock one, which stamps both. None when the card is not
/// an igc, or the running kernel's modules cannot be looked at (`serve`'s
/// unit hides them; `status` sees them). `root` is `/`.
pub fn igc_patched(root: &Path, interface: &str) -> Option<bool> {
    let driver = std::fs::read_link(
        root.join("sys/class/net")
            .join(interface)
            .join("device/driver"),
    )
    .ok()?;
    if driver.file_name()? != "igc" {
        return None;
    }
    let release = std::fs::read_to_string(root.join("proc/sys/kernel/osrelease")).ok()?;
    let modules = root.join("lib/modules").join(release.trim());
    // It must be there and readable, or its silence says nothing.
    std::fs::metadata(modules.join("modules.dep")).ok()?;
    let patched = std::fs::read_dir(modules.join("updates/dkms")).is_ok_and(|d| {
        d.flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("igc.ko"))
    });
    Some(patched)
}

/// Reads every source.
pub fn read(settings: &Settings, management: &dyn Management, programs: &Programs) -> Readings {
    let journal = settings.gnss.as_ref().map(|_| {
        ts2phc::read_journal(
            &programs.journalctl,
            &settings.linuxptp.ts2phc_unit,
            Duration::from_secs(20),
            settings.policy.lock_limit_ns,
            programs.timeout,
            programs.monotonic,
        )
    });
    Readings {
        pmc: management.snapshot(),
        ts2phc_recent: journal
            .as_ref()
            .and_then(|j| j.as_ref().ok())
            .and_then(|j| j.recent),
        ts2phc: journal.map(|j| j.map(|j| j.sample)),
        igc_patched: settings
            .gnss
            .as_ref()
            .and_then(|_| igc_patched(Path::new("/"), &settings.interface)),
        gpsd: gpsd::read(programs.gpsd, Duration::from_millis(1500)).map_err(|e| e.to_string()),
        chrony: chrony::read_tracking(&programs.chronyc, programs.timeout),
        chrony_sources: if settings.sanity.enabled || settings.ntp.serve || settings.gnss.is_some()
        {
            chrony::read_sources(&programs.chronyc, programs.timeout)
        } else {
            Err("not read".into())
        },
        chrony_leap: settings
            .gnss
            .as_ref()
            .and_then(|_| std::fs::read_to_string(&programs.chrony_conf).ok())
            .map(|t| chrony::leap_in_use(&t, std::path::Path::new(&programs.zoneinfo))),
        leaps: None,
        leaps_refused: None,
        unix_now: unix_now(),
        ntp: None,
        uptime: ts2phc::uptime().ok().map(Duration::from_secs_f64),
    }
}

/// chronyd's server counters and clients, when serving NTP (None: not
/// serving). Two more chronyc runs: `status` reads them, `serve` does
/// not (nothing it decides depends on them).
pub fn read_ntp(settings: &Settings, programs: &Programs) -> Option<NtpReadings> {
    settings.ntp.serve.then(|| NtpReadings {
        serverstats: chrony::read_serverstats(&programs.chronyc, programs.timeout),
        clients: chrony::read_clients(&programs.chronyc, programs.timeout),
    })
}

/// How serious a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Fine.
    Pass,
    /// Degraded, or not as asked.
    Warn,
    /// Not serving, or announcing better than it can show.
    Fail,
}

impl Level {
    fn word(self) -> &'static str {
        match self {
            Level::Pass => "PASS",
            Level::Warn => "WARN",
            Level::Fail => "FAIL",
        }
    }
}

/// One check's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// How serious.
    pub level: Level,
    /// What was checked.
    pub what: &'static str,
    /// What was found.
    pub detail: String,
}

/// The whole assessment.
#[derive(Debug, Clone)]
pub struct Report {
    /// What was read.
    pub readings: Readings,
    /// GNSS as judged from ts2phc.
    pub gnss: Gnss,
    /// The GNSS sanity checks.
    pub sanity: Verdict,
    /// GNSS is locked now and no sanity alarm holds: the card's clock is
    /// being steered. The state may still say holdover or degraded, until
    /// the lock has stood for [`lock::BACK`].
    pub believed: bool,
    /// GNSS is locked again after a loss, for this long, and the state does
    /// not say so yet.
    pub back: Option<Duration>,
    /// The clock's state.
    pub state: State,
    /// What it should announce.
    pub honest: Honest,
    /// The role kept in the role file.
    pub role: Role,
    /// Whether it may take a higher rank now.
    pub lock: Lock,
    /// What the pin rule asks now.
    pub action: Option<Action>,
    /// Every check, in order.
    pub findings: Vec<Finding>,
}

impl Report {
    /// The worst level found.
    pub fn level(&self) -> Level {
        self.findings
            .iter()
            .map(|f| f.level)
            .max()
            .unwrap_or(Level::Pass)
    }

    /// The exit code: 0 pass, 1 warn, 2 fail.
    pub fn exit_code(&self) -> i32 {
        match self.level() {
            Level::Pass => 0,
            Level::Warn => 1,
            Level::Fail => 2,
        }
    }

    /// The quality ptp4l announces now (DEFAULT_DATA_SET), when it answers.
    pub fn announced(&self) -> Option<ClockQuality> {
        self.readings.pmc.default.as_ref().ok().map(|d| d.quality)
    }
}

pub use crate::lock::FRESH;

/// True when gpsd has the receiver and the receiver has no fix: its pulse
/// may be running free.
fn no_fix(gpsd: &Result<gpsd::Report, String>) -> bool {
    matches!(gpsd, Ok(g) if g.devices.unwrap_or(0) > 0 && !g.has_fix())
}

/// True when a fresh sample shows that the card's clock is not holding: the
/// servo is not locked, or the offset is out of the holdover specification.
fn contradicted(ts2phc: &Option<Result<Option<Sample>, String>>) -> bool {
    matches!(ts2phc, Some(Ok(Some(s)))
        if u128::from(s.age_ms) <= FRESH.as_millis()
            && !s.holdover
            && (!s.locked() || s.offset_ns.unsigned_abs() as f64 > quality::AES67_HOLDOVER_NS))
}

/// How many seconds of the last minute ts2phc may miss before `status`
/// warns.
pub const MISSED_LIMIT: u32 = 2;

/// Judges GNSS from ts2phc's last sample and, when gpsd has the receiver,
/// its fix: a receiver without a fix may still send a free-running pulse.
pub fn gnss(
    settings: &Settings,
    ts2phc: &Option<Result<Option<Sample>, String>>,
    gpsd: &Result<gpsd::Report, String>,
) -> Gnss {
    let no_fix = no_fix(gpsd);
    match ts2phc {
        None => Gnss::Absent,
        Some(Err(_)) => Gnss::Unknown,
        Some(Ok(None)) => Gnss::NoPulse,
        Some(Ok(Some(s)))
            if s.locked()
                && !no_fix
                && u128::from(s.age_ms) <= FRESH.as_millis()
                && s.offset_ns.unsigned_abs() <= settings.policy.lock_limit_ns =>
        {
            Gnss::Locked {
                offset_ns: s.offset_ns,
            }
        }
        Some(Ok(Some(_))) => Gnss::Unlocked,
    }
}

/// Compares two qualities field by field: true when `a` claims better than
/// `b` in any field (lower is better in all three).
pub fn overstates(a: ClockQuality, b: ClockQuality) -> bool {
    a.class < b.class || a.accuracy < b.accuracy || a.variance < b.variance
}

/// Assesses what was read, once: the sanity checks have no history, so a
/// fall in satellites is not seen (`serve` keeps one; see
/// [`assess_with`]).
pub fn assess(
    settings: &Settings,
    readings: Readings,
    role: Role,
    since_lock: Option<Duration>,
) -> Report {
    assess_with(
        settings,
        readings,
        role,
        since_lock,
        &mut Tracker::with_lock(Hold::once(since_lock)),
        Duration::ZERO,
    )
}

/// Assesses what was read. `since_lock` is how long ago GNSS was last
/// believed locked (kept by `anyway-clock serve`); `role` the role kept;
/// `tracker` the history (the sanity checks' and the lock's, see
/// [`crate::lock`]) and `now` the monotonic time of
/// this pass.
pub fn assess_with(
    settings: &Settings,
    readings: Readings,
    role: Role,
    since_lock: Option<Duration>,
    tracker: &mut Tracker,
    now: Duration,
) -> Report {
    let gnss = gnss(settings, &readings.ts2phc, &readings.gpsd);
    let sanity = if settings.gnss.is_some() {
        tracker.observe(
            now,
            &settings.sanity,
            &readings.gpsd,
            &readings.chrony_sources,
        )
    } else {
        Verdict::default()
    };
    let doubted = sanity.doubted();
    let believed = matches!(gnss, Gnss::Locked { .. }) && !doubted;
    let recent = readings.ts2phc_recent.as_ref();
    let without_fix = no_fix(&readings.gpsd);
    // The journal knows the last good sample to the millisecond; what the
    // caller remembers is as coarse as its passes, or its file.
    let since_lock = since_lock.map(|d| match recent.and_then(|r| r.last_good) {
        Some(good) if !doubted && !without_fix => good,
        _ => d,
    });
    let state = tracker.lock.step(
        &lock::Seen {
            gnss,
            now,
            doubted,
            unchecked: doubted && sanity.alarms().is_empty(),
            since_lock,
            contradicted: contradicted(&readings.ts2phc),
            no_fix: without_fix,
            recent,
        },
        &settings.oscillator,
        &settings.policy,
    );
    // The accuracy is that of the worst moment since class 6 was left.
    let worst = tracker.lock.worst;
    let honest = Honest {
        state,
        ..quality::honest(
            match state {
                State::Holdover(d) => State::Holdover(d.max(worst)),
                State::Degraded(d) => State::Degraded(d.max(worst)),
                s => s,
            },
            &settings.oscillator,
            &settings.policy,
        )
    };
    // Locked again, and not said yet.
    let back = (believed && state != State::Locked).then_some(tracker.lock.stood);
    let mut lock = pin::lock(&readings.pmc, state, settings.policy.lock_limit_ns);
    if settings.gnss.is_some() {
        // A GNSS clock starts at priority1 255 and rises only once the
        // card's clock has been set from GNSS in this boot, or the wait
        // is over.
        lock = pin::first_lock_gate(
            lock,
            state,
            since_lock.is_some(),
            readings.uptime,
            settings.first_lock_wait,
        );
    }
    let mut f = Vec::new();
    let mut add = |level, what, detail: String| {
        f.push(Finding {
            level,
            what,
            detail,
        })
    };

    // ptp4l
    let pmc = &readings.pmc;
    let mut action = None;
    match (&pmc.port, &pmc.default) {
        (Ok(port), Ok(d)) => {
            use crate::pmc::PortState as P;
            let level = match port.state {
                P::Faulty | P::Disabled => Level::Fail,
                P::Initializing | P::Listening | P::Uncalibrated => Level::Warn,
                _ => Level::Pass,
            };
            add(level, "port", format!("{}", port.state));
            if d.domain != settings.domain {
                add(
                    Level::Warn,
                    "domain",
                    format!(
                        "ptp4l runs in {}, the settings say {}",
                        d.domain, settings.domain
                    ),
                );
            }
            let r = settings.timing.rates();
            if (
                port.log_announce_interval,
                port.log_sync_interval,
                port.announce_receipt_timeout,
            ) != (r.log_announce, r.log_sync, r.announce_receipt_timeout)
            {
                add(
                    Level::Warn,
                    "timing",
                    format!(
                        "announce {} sync {} timeout {}, the settings ({}) say {} {} {}",
                        port.log_announce_interval,
                        port.log_sync_interval,
                        port.announce_receipt_timeout,
                        settings.timing.name(),
                        r.log_announce,
                        r.log_sync,
                        r.announce_receipt_timeout
                    ),
                );
            }
            let a = d.quality;
            let h = honest.quality;
            if gnss == Gnss::Unknown {
                add(
                    Level::Warn,
                    "quality",
                    format!(
                        "announces {}; cannot judge it without ts2phc's journal",
                        quality_text(a)
                    ),
                );
            } else if a == h {
                add(Level::Pass, "quality", "announced as shown".into());
            } else if overstates(a, h) {
                add(
                    Level::Fail,
                    "quality",
                    format!(
                        "announces {}, better than it can show ({})",
                        quality_text(a),
                        quality_text(h)
                    ),
                );
            } else {
                add(
                    Level::Warn,
                    "quality",
                    format!(
                        "announces {}, it can show {} (`anyway-clock serve --apply-quality` announces it)",
                        quality_text(a),
                        quality_text(h)
                    ),
                );
            }
            let act = pin::decide(role, settings.priority1, d.priority1, &lock);
            match &act {
                Action::Keep if d.priority1 == 0 && role.priority1(settings.priority1) != 0 => add(
                    Level::Warn,
                    "role",
                    format!("{role}, but priority1 is 0, set by a person: left alone"),
                ),
                Action::Keep => add(
                    Level::Pass,
                    "role",
                    format!("{role}, priority1 {}", d.priority1),
                ),
                Action::Set(v) => add(
                    Level::Warn,
                    "role",
                    format!(
                        "{role} wants priority1 {v}, ptp4l has {} (`anyway-clock serve` or `pin` sets it)",
                        d.priority1
                    ),
                ),
                Action::Wait { want, reason } => add(
                    Level::Warn,
                    "role",
                    format!(
                        "{role}: priority1 {} until locked, then {want} ({reason})",
                        d.priority1
                    ),
                ),
            }
            action = Some(act);
        }
        (Err(e), _) | (_, Err(e)) => add(Level::Fail, "ptp4l", e.to_string()),
    }

    // GNSS
    match gnss {
        Gnss::Absent => {}
        Gnss::Locked { offset_ns } => add(
            if back.is_some() {
                Level::Warn
            } else {
                Level::Pass
            },
            "gnss",
            format!(
                "locked, ts2phc offset {offset_ns} ns (limit {} ns){}",
                settings.policy.lock_limit_ns,
                back.map_or(String::new(), |b| format!(
                    "; back for {} s after a loss, class 6 again at {} s without a break",
                    b.as_secs(),
                    lock::BACK.as_secs()
                ))
            ),
        ),
        Gnss::Unlocked => add(
            Level::Warn,
            "gnss",
            match &readings.ts2phc {
                Some(Ok(Some(s))) if u128::from(s.age_ms) > FRESH.as_millis() => format!(
                    "not locked: ts2phc's last sample is {} s old (pulse stopped?)",
                    s.age_ms / 1000
                ),
                Some(Ok(Some(s))) if s.holdover => "not locked: ts2phc coasting (holdover)".into(),
                Some(Ok(Some(s))) if s.locked() && no_fix(&readings.gpsd) => {
                    format!(
                        "not locked: ts2phc s{} offset {} ns, but the receiver has no fix",
                        s.state, s.offset_ns
                    )
                }
                Some(Ok(Some(s))) => {
                    format!("not locked: ts2phc s{} offset {} ns", s.state, s.offset_ns)
                }
                _ => "not locked".into(),
            },
        ),
        Gnss::NoPulse => add(
            Level::Warn,
            "gnss",
            "no pulse: no ts2phc sample in the last 20 s".into(),
        ),
        Gnss::Unknown => add(
            Level::Warn,
            "gnss",
            match &readings.ts2phc {
                Some(Err(e)) => format!(
                    "cannot read ts2phc's journal ({e}); run as root or in group systemd-journal"
                ),
                _ => "unknown".into(),
            },
        ),
    }
    if let (Some(g), Some(r)) = (&settings.gnss, &readings.ts2phc_recent) {
        if !matches!(gnss, Gnss::Absent | Gnss::NoPulse | Gnss::Unknown) {
            let (level, detail) = seconds_judgement(r, g.pulse_width_ns);
            add(level, "gnss seconds", detail);
        }
    }
    if let (Some(g), Some(false)) = (&settings.gnss, readings.igc_patched) {
        if !g.pulse_width_stated {
            add(
                Level::Warn,
                "gnss pulse",
                format!(
                    "the stock igc stamps both edges of the pulse and gnss.pulse_width_ns is not set: the default ({} ms, for the patched igc) can take the falling edge for a second. Set it to the receiver's real pulse width (NEO-M9N: 100000000)",
                    g.pulse_width_ns / 1_000_000
                ),
            );
        }
    }
    if !sanity.checks.is_empty() {
        let alarms = sanity.alarms();
        let text: Vec<String> = sanity
            .checks
            .iter()
            .map(|(c, s)| format!("{} {s}", c.label()))
            .collect();
        if sanity.none_ran() {
            // Not one check could run: nothing shows the GNSS is sane.
            add(
                Level::Warn,
                "gnss sanity",
                format!(
                    "no check could run{}; {}",
                    if sanity.unchecked_withheld {
                        ": GNSS doubted, class 6 withheld (gnss.require_sanity_check)"
                    } else {
                        " (gnss.require_sanity_check = true would withhold class 6)"
                    },
                    text.join("; ")
                ),
            );
        } else if alarms.is_empty() {
            add(Level::Pass, "gnss sanity", text.join("; "));
        } else {
            add(
                Level::Warn,
                "gnss sanity",
                format!(
                    "{}: GNSS lock doubted, class 6 withheld; {}",
                    alarms
                        .iter()
                        .map(|c| c.label())
                        .collect::<Vec<_>>()
                        .join(", "),
                    text.join("; ")
                ),
            );
        }
        if matches!(
            sanity.seen(sanity::Check::Position),
            Some(Seen::NotChecked(_))
        ) && settings.sanity.survey.is_some()
        {
            // A survey was stated and cannot be checked: say so apart.
            add(
                Level::Warn,
                "gnss position",
                "a survey is set but the position cannot be read".into(),
            );
        }
    }
    match &readings.leaps {
        Some(Ok(l)) if l.expired(readings.unix_now) => add(
            Level::Warn,
            "leap seconds",
            format!(
                "the leap-seconds file expired (Unix {}): a newly announced leap second may be missing; the SM TLV is not sent",
                l.expires.unwrap_or(0)
            ),
        ),
        Some(Ok(l)) if l.expires_within(readings.unix_now, LEAP_EXPIRY_WARNING) => add(
            Level::Warn,
            "leap seconds",
            format!(
                "the leap-seconds file expires in {} days (Unix {}): update the system's tzdata before then, or a newly announced leap second may be missing",
                (l.expires.unwrap_or(0) - readings.unix_now).max(0) / 86_400,
                l.expires.unwrap_or(0)
            ),
        ),
        Some(Err(e)) => add(Level::Warn, "leap seconds", e.clone()),
        _ => {
            if let Some(r) = &readings.leaps_refused {
                add(Level::Warn, "leap seconds", r.clone());
            }
        }
    }
    if let Ok(g) = &readings.gpsd {
        if g.devices.unwrap_or(0) > 0 {
            let level = if g.has_fix() {
                Level::Pass
            } else {
                Level::Warn
            };
            add(
                level,
                "gpsd",
                format!(
                    "fix mode {}, {} of {} satellites used",
                    g.mode.map_or("?".into(), |m| m.to_string()),
                    g.satellites_used.map_or("?".into(), |n| n.to_string()),
                    g.satellites_seen.map_or("?".into(), |n| n.to_string()),
                ),
            );
        }
    }

    // The system clock.
    let (mut level, mut detail) = match &readings.chrony {
        Ok(t) if t.synchronised() => (
            Level::Pass,
            format!(
                "chrony on {}, stratum {}, offset {} (rms {})",
                if t.reference.is_empty() {
                    t.reference_id.as_str()
                } else {
                    t.reference.as_str()
                },
                t.stratum,
                seconds_text(t.system_offset_s()),
                seconds_text(t.rms_offset_s)
            ),
        ),
        Ok(_) => (Level::Warn, "chrony is not synchronised".into()),
        Err(e) => (Level::Warn, format!("chrony: {e}")),
    };
    // On the TimeHAT chrony is set to use the card's clock. Without leap
    // seconds it cannot (the card runs on TAI) and takes the system clock
    // from NTP alone, which looks like a pass.
    if let Some(unused) = card_unused(settings, &readings) {
        level = Level::Warn;
        detail.push_str("; ");
        detail.push_str(&unused.to_string());
    }
    add(level, "system clock", detail);

    // The NTP server: what stratum chrony gives clients, against the lock.
    if settings.ntp.serve {
        let (level, mut detail) = ntp_judgement(settings, &readings, state);
        if let Some(n) = &readings.ntp {
            detail.push_str("; ");
            detail.push_str(&ntp_counters(n));
        }
        add(level, "ntp server", detail);
    }

    Report {
        readings,
        gnss,
        sanity,
        believed,
        back,
        state,
        honest,
        role,
        lock,
        action,
        findings: f,
    }
}

/// How many seconds ts2phc used in the last minute, and what to do when
/// some are missing: it drops a pulse without a word.
fn seconds_judgement(r: &Recent, pulse_width_ns: u64) -> (Level, String) {
    let used = format!("ts2phc used {} of the last {} seconds", r.used, r.of);
    if r.missed() <= MISSED_LIMIT {
        return (Level::Pass, used);
    }
    let wide = crate::settings::DEFAULT_PULSE_WIDTH_NS;
    let ms = |ns: u64| ns as f64 / 1e6;
    let why = if pulse_width_ns < wide {
        format!(
            "it drops a pulse when the receiver's time message comes later than half of gnss.pulse_width_ns (now {} ms, so {} ms). With the patched igc set pulse_width_ns = {wide}, run `sudo anyway-clock config --out /etc/anyway-clock` and restart anyway-ts2phc; with the stock igc make the receiver's own pulse longer first (docs/proving.md step 1)",
            ms(pulse_width_ns),
            ms(pulse_width_ns / 2)
        )
    } else {
        "pulses or time messages are missing, or ts2phc was restarted in that minute. Look at the antenna, the receiver's speed (gnss.baud) and the journal of anyway-ts2phc".into()
    };
    (Level::Warn, format!("{used}: {why}"))
}

/// The NTP server's level and its first words: chrony answers clients at
/// its own tracking stratum, so stratum 1 (the card's clock) is honest
/// only while GNSS is believed locked.
fn ntp_judgement(settings: &Settings, readings: &Readings, state: State) -> (Level, String) {
    let t = match &readings.chrony {
        Ok(t) => t,
        Err(e) => return (Level::Warn, format!("chrony: {e}")),
    };
    if !t.synchronised() {
        return (
            Level::Warn,
            "chrony is not synchronised: clients are told so and use other servers".into(),
        );
    }
    let on = if t.reference.is_empty() {
        t.reference_id.as_str()
    } else {
        t.reference.as_str()
    };
    let gnss = settings.gnss.is_some();
    if gnss && t.stratum == 1 && state != State::Locked {
        return (
            Level::Fail,
            format!("answering at stratum 1 (on {on}) while GNSS is not locked ({state}): `anyway-clock serve` keeps the card noselect then; is it running?"),
        );
    }
    if gnss && state == State::Locked && t.stratum != 1 {
        return (
            Level::Warn,
            format!("answering at stratum {} (on {on}); GNSS is locked, so chrony should take the card's clock ({}) within a few seconds of `anyway-clock serve` seeing it", t.stratum, crate::render::GNSS_REFID),
        );
    }
    (
        Level::Pass,
        format!("answering at stratum {} (on {on})", t.stratum),
    )
}

/// "3 clients (2 in the last hour), 1520 requests, 12 rate-limited"
fn ntp_counters(n: &NtpReadings) -> String {
    let clients = match &n.clients {
        Ok(c) => {
            let k = chrony::ntp_clients(c, NTP_CLIENT_WINDOW);
            format!("{} clients ({} in the last hour)", k.seen, k.recent)
        }
        Err(e) => format!("clients not read ({e}; run as root)"),
    };
    match &n.serverstats {
        Ok(st) => format!(
            "{clients}, {} requests, {} rate-limited",
            st.ntp_received, st.ntp_dropped
        ),
        Err(_) => clients,
    }
}

/// TAI less UTC from a leap-seconds.list (IERS/NIST format: lines of
/// `<NTP seconds> <TAI-UTC>`, `#` comments): the last entry's offset.
pub fn utc_offset_from_leapfile(text: &str) -> Option<i16> {
    text.lines()
        .rev()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            w.next()?.parse::<u64>().ok()?;
            w.next()?.parse::<i16>().ok()
        })
        .next()
}

/// "class 6, accuracy 0x21, variance 0xFFFF"
pub fn quality_text(q: ClockQuality) -> String {
    format!(
        "class {}, accuracy 0x{:02X}, variance 0x{:04X}",
        q.class, q.accuracy, q.variance
    )
}

/// Seconds for people: "-21 ns", "191 us", "1.5 ms".
pub fn seconds_text(s: f64) -> String {
    let a = s.abs();
    if a < 1e-6 {
        format!("{:.0} ns", s * 1e9)
    } else if a < 1e-3 {
        format!("{:.1} us", s * 1e6)
    } else if a < 1.0 {
        format!("{:.2} ms", s * 1e3)
    } else {
        format!("{s:.3} s")
    }
}

/// The summary, as `anyway-clock status` prints it.
pub fn summary(settings: &Settings, r: &Report) -> String {
    let mut t = String::new();
    let _ = writeln!(
        t,
        "anyway-clock  profile {}  interface {}  domain {}",
        settings.profile.name(),
        settings.interface,
        settings.domain
    );
    let pmc = &r.readings.pmc;
    if let (Ok(port), Ok(d)) = (&pmc.port, &pmc.default) {
        let who = match (pmc.leading(), &pmc.parent) {
            (Some(true), _) => "leading".to_string(),
            (Some(false), Ok(p)) => format!(
                "following a clock at priority1 {}, {}",
                p.gm_priority1,
                quality_text(p.gm_quality)
            ),
            _ => "leader unknown".into(),
        };
        let _ = writeln!(t, "PTP       port {}, {who}", port.state);
        let _ = writeln!(
            t,
            "Announces priority1 {} priority2 {}, {}",
            d.priority1,
            d.priority2,
            quality_text(d.quality)
        );
    }
    let h = r.honest.quality;
    let _ = writeln!(t, "Honest    {}: {}", r.state, quality_text(h));
    let _ = writeln!(
        t,
        "          class {}: {}; accuracy {}; variance {}",
        h.class,
        quality::class_text(h.class),
        quality::accuracy_text(h.accuracy),
        if h.variance == quality::VARIANCE_UNKNOWN {
            "not computed (no oscillator stability stated)".to_string()
        } else {
            format!(
                "from the {} stated in the settings",
                settings.oscillator.kind.name()
            )
        }
    );
    let _ = writeln!(
        t,
        "Role      {} (lock for a pin: {})",
        r.role, r.lock.reason
    );
    if settings.ntp.serve {
        let nets = settings.ntp.serving();
        let stratum = match &r.readings.chrony {
            Ok(t) if t.synchronised() => format!("stratum {}", t.stratum),
            Ok(_) => "not synchronised".into(),
            Err(_) => "chrony not read".into(),
        };
        let gnss = match &r.readings.chrony_sources {
            Ok(src) => match chrony::reference(src, crate::render::GNSS_REFID) {
                Some(g) if g.state == '*' => ", the card's clock selected".to_string(),
                Some(_) => ", the card's clock not selected".to_string(),
                None => String::new(),
            },
            Err(_) => String::new(),
        };
        let reachable = match &r.readings.chrony_sources {
            Ok(src) => format!(
                ", {} NTP sources reachable",
                src.iter()
                    .filter(|s| !s.is_refclock() && s.reach != 0)
                    .count()
            ),
            Err(_) => String::new(),
        };
        let _ = writeln!(
            t,
            "NTP       serving {} network{} ({}), {stratum}{gnss}{reachable}",
            nets.len(),
            if nets.len() == 1 { "" } else { "s" },
            nets.join(", ")
        );
    }
    t.push('\n');
    for f in &r.findings {
        let _ = writeln!(t, "{:<5} {:<13} {}", f.level.word(), f.what, f.detail);
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pmc::{parse, Error as PmcError};

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn settings(profile: &str) -> Settings {
        Settings::parse(&format!(
            "profile = \"{profile}\"\ninterface = \"eth1\"\ndomain = 110\n{}",
            if profile == "timehat" {
                "[gnss]\nreceiver_accuracy_ns = 0\n"
            } else {
                ""
            }
        ))
        .unwrap()
    }

    fn readings(pmc: &str, ts2phc: &str) -> Readings {
        Readings {
            pmc: Snapshot::from_reply(&parse(&fixture(pmc))),
            ts2phc: Some(Ok(ts2phc::last_sample(&fixture(ts2phc)))),
            gpsd: Ok(gpsd::parse(&fixture("gpsd-no-device.jsonl"))),
            chrony: Ok(chrony::parse_tracking(&fixture("chronyc-tracking-phc.csv")).unwrap()),
            chrony_sources: Ok(chrony::parse_sources(&fixture("chronyc-sources.csv")).unwrap()),
            chrony_leap: None,
            ts2phc_recent: None,
            igc_patched: None,
            leaps: None,
            leaps_refused: None,
            unix_now: 1_798_761_600,
            ntp: None,
            uptime: None,
        }
    }

    fn finding<'a>(r: &'a Report, what: &str) -> &'a Finding {
        r.findings.iter().find(|f| f.what == what).unwrap()
    }

    #[test]
    fn locked_but_still_announcing_248_is_a_warning_with_the_honest_figures() {
        let s = settings("timehat");
        let r = assess(
            &s,
            readings("pmc-leading.txt", "ts2phc-journal.txt"),
            Role::Auto,
            None,
        );
        assert_eq!(r.gnss, Gnss::Locked { offset_ns: 3 });
        assert_eq!(r.state, State::Locked);
        assert_eq!(r.honest.quality.class, 6);
        let q = finding(&r, "quality");
        assert_eq!(q.level, Level::Warn);
        assert!(
            q.detail.contains("it can show class 6, accuracy 0x21"),
            "{}",
            q.detail
        );
        assert_eq!(finding(&r, "port").level, Level::Pass);
        assert_eq!(finding(&r, "gnss").level, Level::Pass);
        assert_eq!(finding(&r, "role").level, Level::Pass);
        assert_eq!(r.exit_code(), 1);
        let text = summary(&s, &r);
        assert!(text.contains("PTP       port leader, leading\n"), "{text}");
        assert!(
            text.contains("Honest    locked to GNSS: class 6, accuracy 0x21, variance 0xFFFF\n"),
            "{text}"
        );
    }

    #[test]
    fn announcing_a_lock_it_does_not_have_fails() {
        let s = settings("timehat");
        let mut rd = readings("pmc-leading-gnss.txt", "ts2phc-journal-unlocked.txt");
        // pmc-leading-gnss runs in domain 0; keep this test about quality.
        if let Ok(d) = rd.pmc.default.as_mut() {
            d.domain = 110;
        }
        let r = assess(&s, rd, Role::Auto, None);
        assert_eq!(r.gnss, Gnss::Unlocked);
        assert_eq!(r.state, State::FreeRunning);
        let q = finding(&r, "quality");
        assert_eq!(q.level, Level::Fail, "{q:?}");
        assert!(q.detail.contains("better than it can show"));
        assert_eq!(r.exit_code(), 2);
    }

    fn serving(rd: &mut Readings) -> Settings {
        rd.ntp = Some(NtpReadings {
            serverstats: Ok(
                chrony::parse_serverstats(&fixture("chronyc-serverstats.csv")).unwrap(),
            ),
            clients: Ok(chrony::parse_clients(&fixture("chronyc-clients.csv")).unwrap()),
        });
        Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\ndomain = 110\n[gnss]\nreceiver_accuracy_ns = 0\n[ntp]\nserve = true\nallow = [\"192.0.2.0/24\"]\n",
        )
        .unwrap()
    }

    #[test]
    fn serving_ntp_at_stratum_1_while_locked_passes_and_counts_clients() {
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal.txt");
        let s = serving(&mut rd);
        let r = assess(&s, rd, Role::Auto, None);
        assert_eq!(r.state, State::Locked);
        let f = finding(&r, "ntp server");
        assert_eq!(f.level, Level::Pass, "{f:?}");
        assert!(f.detail.contains("stratum 1"), "{}", f.detail);
        assert!(
            f.detail.contains("3 clients (2 in the last hour)"),
            "{}",
            f.detail
        );
        assert!(
            f.detail.contains("1520 requests, 12 rate-limited"),
            "{}",
            f.detail
        );
        let text = summary(&s, &r);
        assert!(text.contains("NTP       serving 1 network"), "{text}");
    }

    #[test]
    fn serving_stratum_1_without_a_gnss_lock_fails() {
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal-unlocked.txt");
        let s = serving(&mut rd);
        let r = assess(&s, rd, Role::Auto, None);
        assert_ne!(r.state, State::Locked);
        let f = finding(&r, "ntp server");
        assert_eq!(f.level, Level::Fail, "{f:?}");
        assert!(f.detail.contains("not locked"), "{}", f.detail);
        assert_eq!(r.exit_code(), 2);
    }

    #[test]
    fn serving_from_ntp_sources_or_unsynchronised() {
        // Unlocked, chrony on an NTP server: stratum 3 is the truth.
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal-unlocked.txt");
        rd.chrony = Ok(chrony::parse_tracking(&fixture("chronyc-tracking.csv")).unwrap());
        let s = serving(&mut rd);
        let r = assess(&s, rd.clone(), Role::Auto, None);
        let f = finding(&r, "ntp server");
        assert_eq!(f.level, Level::Pass, "{f:?}");
        assert!(f.detail.contains("stratum 3"), "{}", f.detail);
        // Locked but chrony not on the card yet (serve lifts noselect).
        let mut locked = readings("pmc-leading.txt", "ts2phc-journal.txt");
        locked.chrony = rd.chrony.clone();
        locked.ntp = rd.ntp.clone();
        let f2 = assess(&s, locked, Role::Auto, None);
        assert_eq!(finding(&f2, "ntp server").level, Level::Warn);
        // Unsynchronised: clients are told so.
        rd.chrony = Ok(chrony::parse_tracking(&fixture("chronyc-tracking-unsynced.csv")).unwrap());
        let r = assess(&s, rd.clone(), Role::Auto, None);
        let f = finding(&r, "ntp server");
        assert_eq!(f.level, Level::Warn);
        assert!(f.detail.contains("not synchronised"), "{}", f.detail);
        // Without root the counters are not read; the rest still is.
        rd.chrony = Ok(chrony::parse_tracking(&fixture("chronyc-tracking.csv")).unwrap());
        rd.ntp = Some(NtpReadings {
            serverstats: Err("501 Not authorised".into()),
            clients: Err("501 Not authorised".into()),
        });
        let r = assess(&s, rd, Role::Auto, None);
        let f = finding(&r, "ntp server");
        assert_eq!(f.level, Level::Pass);
        assert!(f.detail.contains("clients not read"), "{}", f.detail);
    }

    #[test]
    fn not_serving_says_nothing_about_ntp() {
        let s = settings("timehat");
        let r = assess(
            &s,
            readings("pmc-leading.txt", "ts2phc-journal.txt"),
            Role::Auto,
            None,
        );
        assert!(r.findings.iter().all(|f| f.what != "ntp server"));
        assert!(!summary(&s, &r).contains("NTP       "));
    }

    #[test]
    fn holdover_is_honest_about_its_time() {
        // No holdover drift stated: no budget, so straight to 187.
        let s = settings("timehat");
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal.txt");
        rd.ts2phc = Some(Ok(None));
        let r = assess(&s, rd.clone(), Role::Auto, Some(Duration::from_secs(30)));
        assert_eq!(r.gnss, Gnss::NoPulse);
        assert_eq!(r.state, State::Degraded(Duration::from_secs(30)));
        assert_eq!(r.honest.quality.class, 187);
        assert_eq!(r.honest.quality.accuracy, 0xFE);
        // 10 ppb stated: 100 + 10 x 30 = 400 ns, inside the AES67 bound.
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\ndomain = 110\n[oscillator]\nholdover_drift_ppb = 10.0\n[gnss]\nreceiver_accuracy_ns = 0\n",
        )
        .unwrap();
        let r = assess(&s, rd.clone(), Role::Auto, Some(Duration::from_secs(30)));
        assert_eq!(r.state, State::Holdover(Duration::from_secs(30)));
        assert_eq!(r.honest.quality.class, 7);
        assert_eq!(r.honest.quality.accuracy, 0x23);
        // 45 s: 550 ns, out of it.
        let r = assess(&s, rd, Role::Auto, Some(Duration::from_secs(45)));
        assert_eq!(r.honest.quality.class, 187);
    }

    #[test]
    fn a_sanity_alarm_withholds_class_6() {
        let s = settings("timehat");
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal.txt");
        let r = assess(&s, rd.clone(), Role::Auto, None);
        assert_eq!(r.state, State::Locked);
        assert_eq!(finding(&r, "gnss sanity").level, Level::Pass);
        // GNSS time 0.5 s from every NTP source.
        if let Ok(src) = rd.chrony_sources.as_mut() {
            for x in src.iter_mut().filter(|x| !x.is_refclock()) {
                x.offset_s += 0.5;
            }
        }
        let r = assess(&s, rd.clone(), Role::Auto, Some(Duration::from_secs(2)));
        assert!(r.sanity.doubted());
        assert_eq!(r.state, State::Doubted(Some(Duration::from_secs(2))));
        assert_eq!(r.honest.quality.class, 187);
        assert_eq!(r.honest.quality.accuracy, 0xFE);
        assert!(!r.honest.time_traceable);
        assert_eq!(r.honest.time_source, 0xA0);
        let f = finding(&r, "gnss sanity");
        assert_eq!(f.level, Level::Warn);
        assert!(
            f.detail
                .starts_with("ntp: GNSS lock doubted, class 6 withheld"),
            "{}",
            f.detail
        );
        // Never believed locked: 248.
        let r = assess(&s, rd, Role::Auto, None);
        assert_eq!(r.honest.quality.class, 248);
    }

    #[test]
    fn no_class_7_from_a_lock_before_a_doubt() {
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\ndomain = 110\n[oscillator]\nholdover_drift_ppb = 10.0\n[gnss]\nreceiver_accuracy_ns = 0\n",
        )
        .unwrap();
        let good = readings("pmc-leading.txt", "ts2phc-journal.txt");
        let mut doubted = good.clone();
        if let Ok(src) = doubted.chrony_sources.as_mut() {
            for x in src.iter_mut().filter(|x| !x.is_refclock()) {
                x.offset_s += 0.5;
            }
        }
        let mut lost = good.clone();
        lost.ts2phc = Some(Ok(None));
        let mut t = Tracker::default();
        let at = |s: u64| Duration::from_secs(s);
        let r = assess_with(&s, doubted, Role::Auto, Some(at(1)), &mut t, at(0));
        assert_eq!(r.state, State::Doubted(Some(at(1))));
        // The alarm has cleared (past its 60 s hold) and GNSS is lost: the
        // lock before the doubt gives no class 7.
        let r = assess_with(&s, lost.clone(), Role::Auto, Some(at(20)), &mut t, at(61));
        assert!(!r.sanity.doubted(), "{:?}", r.sanity);
        assert_eq!(r.state, State::Degraded(at(20)));
        assert_eq!(r.honest.quality.class, 187);
        // A believed lock for two minutes, then lost: holdover again.
        let since = Some(at(0));
        let r = assess_with(&s, good.clone(), Role::Auto, since, &mut t, at(62));
        assert_eq!(r.state, State::Degraded(at(0)));
        let r = assess_with(&s, good, Role::Auto, since, &mut t, at(180));
        assert_eq!(r.state, State::Locked);
        let r = assess_with(&s, lost, Role::Auto, Some(at(20)), &mut t, at(200));
        assert_eq!(r.state, State::Holdover(at(20)));
        assert_eq!(r.honest.quality.class, 7);
    }

    /// What ts2phc's journal shows at `now`.
    fn at_second(rd: &Readings, text: &str, now: f64) -> Readings {
        Readings {
            ts2phc: Some(ts2phc::from_journal(text, now, Duration::from_secs(20))),
            ts2phc_recent: Recent::from_journal(text, now, 100),
            ..rd.clone()
        }
    }

    #[test]
    fn the_stock_igc_needs_the_pulse_width_stated() {
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal.txt");
        let stated = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[gnss]\npulse_width_ns = 500000000\n",
        )
        .unwrap();
        let pulse = |s: &Settings, rd: &Readings| {
            assess(s, rd.clone(), Role::Auto, None)
                .findings
                .into_iter()
                .find(|f| f.what == "gnss pulse")
        };
        for (igc, warned) in [(None, false), (Some(true), false), (Some(false), true)] {
            rd.igc_patched = igc;
            let f = pulse(&settings("timehat"), &rd);
            assert_eq!(f.is_some(), warned, "{igc:?}");
            if let Some(f) = f {
                assert_eq!(f.level, Level::Warn);
                assert!(f.detail.contains("falling edge"), "{}", f.detail);
            }
            assert_eq!(pulse(&stated, &rd), None);
        }
    }

    #[test]
    fn the_patched_igc_is_told_from_the_stock_one() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("anyway-clock-igc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let write = |path: &str| {
            let p = root.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "6.0-test\n").unwrap();
        };
        for (interface, driver) in [("eth1", "igc"), ("eth0", "macb")] {
            let dir = root.join("sys/class/net").join(interface).join("device");
            std::fs::create_dir_all(&dir).unwrap();
            symlink(format!("../../bus/drivers/{driver}"), dir.join("driver")).unwrap();
        }
        write("proc/sys/kernel/osrelease");
        // The modules hidden or not there: not known.
        assert_eq!(igc_patched(&root, "eth1"), None);
        write("lib/modules/6.0-test/modules.dep");
        assert_eq!(igc_patched(&root, "eth1"), Some(false));
        write("lib/modules/6.0-test/updates/dkms/igc.ko.xz");
        assert_eq!(igc_patched(&root, "eth1"), Some(true));
        assert_eq!(igc_patched(&root, "eth0"), None);
        assert_eq!(igc_patched(&root, "eth9"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_minute_with_seconds_missing_is_not_a_pass() {
        let text = fixture("ts2phc-journal-late-rmc.txt");
        let base = readings("pmc-leading.txt", "ts2phc-journal.txt");
        let with = |extra: &str| {
            Settings::parse(&format!(
                "profile = \"timehat\"\ninterface = \"eth1\"\ndomain = 110\n[gnss]\nreceiver_accuracy_ns = 0\n{extra}"
            ))
            .unwrap()
        };
        let look = |s: &Settings, now: f64| {
            let r = assess(s, at_second(&base, &text, now), Role::Auto, None);
            finding(&r, "gnss seconds").clone()
        };
        let f = look(&with(""), 1120.0);
        assert_eq!(
            (f.level, f.detail.as_str()),
            (Level::Pass, "ts2phc used 60 of the last 60 seconds")
        );
        // The setting it ran with: named, with the remedy.
        let f = look(&with("pulse_width_ns = 100000000\n"), 1180.0);
        assert_eq!(f.level, Level::Warn);
        for want in [
            "ts2phc used 38 of the last 60 seconds",
            "now 100 ms, so 50 ms",
            "pulse_width_ns = 500000000",
            "restart anyway-ts2phc",
        ] {
            assert!(f.detail.contains(want), "{want}: {}", f.detail);
        }
        // Wide enough already: something else is wrong.
        let f = look(&with(""), 1180.0);
        assert_eq!(f.level, Level::Warn);
        assert!(f.detail.contains("antenna"), "{}", f.detail);
        assert!(!f.detail.contains("pulse_width_ns ="), "{}", f.detail);
    }

    #[test]
    fn back_but_not_yet_said_is_a_warning_with_the_accuracy_of_the_worst_moment() {
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\ndomain = 110\n[oscillator]\nholdover_drift_ppb = 10.0\n[gnss]\nreceiver_accuracy_ns = 0\n",
        )
        .unwrap();
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal.txt");
        rd.ts2phc_recent = Some(Recent {
            used: 60,
            of: 60,
            unbroken: Duration::from_secs(70),
            ..Recent::default()
        });
        // 30 s without a pulse: 400 ns at the worst.
        let mut t = Tracker::with_lock(Hold::decode("holdover 1 30000 -").unwrap());
        let r = assess_with(
            &s,
            rd,
            Role::Auto,
            Some(Duration::from_secs(1)),
            &mut t,
            Duration::ZERO,
        );
        assert!(r.believed);
        assert_eq!(r.back, Some(Duration::from_secs(70)));
        assert_eq!(r.state, State::Holdover(Duration::from_secs(1)));
        assert_eq!(
            (r.honest.quality.class, r.honest.quality.accuracy),
            (7, 0x23)
        );
        let f = finding(&r, "gnss");
        assert_eq!(f.level, Level::Warn);
        assert!(
            f.detail
                .ends_with("back for 70 s after a loss, class 6 again at 120 s without a break"),
            "{}",
            f.detail
        );
        assert_eq!(finding(&r, "gnss seconds").level, Level::Pass);
    }

    #[test]
    fn seconds_missing_for_minutes_do_not_flap_the_class() {
        // The real board: from 1120 s on up to 40 % of the seconds of a
        // minute are missing, in gaps of up to 6 s; the last gap over 3 s
        // ends at 1448 s. No holdover drift is stated.
        let s = settings("timehat");
        let text = fixture("ts2phc-journal-late-rmc.txt");
        let base = readings("pmc-leading.txt", "ts2phc-journal.txt");
        let mut t = Tracker::default();
        let mut last_lock: Option<f64> = None;
        let mut changes = Vec::new();
        for second in 1001..1820 {
            let now = f64::from(second);
            let rd = at_second(&base, &text, now);
            let since = last_lock.map(|l| Duration::from_secs_f64(now - l));
            // `status` at the same moment, from serve's files (the time of
            // the last lock is up to 10 s old there).
            let mut seen_by_status = Tracker::with_lock(Hold::decode(&t.lock.encode()).unwrap());
            let at = Duration::from_secs_f64(now);
            let r = assess_with(&s, rd.clone(), Role::Auto, since, &mut t, at);
            let stale = since.map(|d| d + Duration::from_secs(9));
            let one = assess_with(&s, rd, Role::Auto, stale, &mut seen_by_status, at);
            assert_eq!(one.honest, r.honest, "at {now}");
            if r.believed {
                last_lock = Some(now);
            }
            let class = r.honest.quality.class;
            if changes.last().map(|(_, c)| *c) != Some(class) {
                changes.push((second, class));
            }
        }
        assert_eq!(changes.len(), 3, "{changes:?}");
        let (at, class) = changes[1];
        assert!((1127..=1129).contains(&at) && class == 7, "{changes:?}");
        let (at, class) = changes[2];
        assert!((1568..=1570).contains(&at) && class == 6, "{changes:?}");
    }

    #[test]
    fn a_plain_pi_at_248_is_honest_and_passes() {
        let s = Settings::parse(
            "profile = \"plain-pi\"\ninterface = \"eth1\"\ndomain = 110\npriority1 = 128\n",
        )
        .unwrap();
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal.txt");
        rd.ts2phc = None;
        let r = assess(&s, rd, Role::Auto, None);
        assert_eq!(r.gnss, Gnss::Absent);
        assert_eq!(finding(&r, "quality").level, Level::Pass);
        assert!(r.findings.iter().all(|f| f.what != "gnss"));
        assert_eq!(r.exit_code(), 0, "{:?}", r.findings);
    }

    #[test]
    fn a_pinned_primary_waits_while_uncalibrated() {
        let s = settings("timehat");
        let r = assess(
            &s,
            readings("pmc-uncalibrated.txt", "ts2phc-journal-unlocked.txt"),
            Role::Primary,
            None,
        );
        let role = finding(&r, "role");
        assert_eq!(role.level, Level::Warn);
        assert!(
            role.detail
                .starts_with("primary: priority1 250 until locked, then 1"),
            "{}",
            role.detail
        );
        assert_eq!(finding(&r, "port").level, Level::Warn);
    }

    #[test]
    fn no_ptp4l_fails_and_the_rest_is_still_read() {
        let s = settings("timehat");
        let mut rd = readings("pmc-no-answer.txt", "ts2phc-journal.txt");
        rd.chrony = Err("chronyc: not found".into());
        rd.ts2phc = Some(Err("permission denied".into()));
        let r = assess(&s, rd, Role::Auto, None);
        let p = finding(&r, "ptp4l");
        assert_eq!(p.level, Level::Fail);
        assert_eq!(
            p.detail,
            PmcError::NoAnswer("PORT_DATA_SET".into()).to_string()
        );
        assert!(finding(&r, "gnss").detail.contains("systemd-journal"));
        assert_eq!(finding(&r, "system clock").level, Level::Warn);
        assert_eq!(r.exit_code(), 2);
    }

    #[test]
    fn a_domain_and_timing_mismatch_is_named() {
        let s =
            Settings::parse("profile = \"timehat\"\ninterface = \"eth1\"\ntiming = \"aes67\"\n")
                .unwrap();
        let r = assess(
            &s,
            readings("pmc-leading.txt", "ts2phc-journal.txt"),
            Role::Auto,
            None,
        );
        assert!(finding(&r, "domain")
            .detail
            .contains("ptp4l runs in 110, the settings say 0"));
        assert_eq!(finding(&r, "timing").level, Level::Warn);
    }

    #[test]
    fn the_utc_offset_from_a_leap_file() {
        let text = "#$\t 3676924800\n#@\t3960057600\n2272060800\t10\t# 1 Jan 1972\n3692217600\t37\t# 1 Jan 2017\n#h\t16edd0f0 3f4ea24f\n";
        assert_eq!(utc_offset_from_leapfile(text), Some(37));
        assert_eq!(utc_offset_from_leapfile("# nothing\n"), None);
    }

    #[test]
    fn seconds_for_people() {
        assert_eq!(seconds_text(-21e-9), "-21 ns");
        assert_eq!(seconds_text(0.000191265), "191.3 us");
        assert_eq!(seconds_text(0.0015), "1.50 ms");
        assert_eq!(seconds_text(2.0), "2.000 s");
    }

    #[test]
    fn a_stale_sample_or_a_receiver_without_a_fix_is_not_a_lock() {
        let s = settings("timehat");
        let fresh = ts2phc::last_sample(&fixture("ts2phc-journal.txt")).unwrap();
        let ok = Ok(gpsd::parse(&fixture("gpsd-3d-fix.jsonl")));
        assert_eq!(
            gnss(&s, &Some(Ok(Some(fresh))), &ok),
            Gnss::Locked { offset_ns: 3 }
        );
        // The pulse stopped: ts2phc logs nothing, the last line ages.
        let stale = Sample {
            age_ms: 5_000,
            ..fresh
        };
        assert_eq!(gnss(&s, &Some(Ok(Some(stale))), &ok), Gnss::Unlocked);
        // gpsd has the receiver and it has no fix: its pulse is not GNSS time.
        let no_fix = Ok(gpsd::parse(&fixture("gpsd-no-fix.jsonl")));
        assert_eq!(gnss(&s, &Some(Ok(Some(fresh))), &no_fix), Gnss::Unlocked);
    }

    #[test]
    fn an_unreadable_journal_is_not_judged() {
        let s = settings("timehat");
        let mut r = readings("pmc-leading.txt", "ts2phc-journal.txt");
        r.ts2phc = Some(Err("no permission".into()));
        let r = assess(&s, r, Role::Auto, None);
        assert_eq!(r.gnss, Gnss::Unknown);
        let q = finding(&r, "quality");
        assert_eq!(q.level, Level::Warn);
        assert!(q.detail.contains("cannot judge"), "{}", q.detail);
    }

    #[test]
    fn no_sanity_check_is_a_warning_and_may_withhold_class_6() {
        let s = settings("timehat");
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal.txt");
        rd.chrony_sources = Err("chronyc: not found".into());
        let r = assess(&s, rd.clone(), Role::Auto, None);
        let f = finding(&r, "gnss sanity");
        assert_eq!(f.level, Level::Warn);
        assert!(
            f.detail
                .starts_with("no check could run (gnss.require_sanity_check"),
            "{}",
            f.detail
        );
        assert_eq!(r.state, State::Locked);
        let strict = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\ndomain = 110\n[gnss]\nreceiver_accuracy_ns = 0\nrequire_sanity_check = true\n",
        )
        .unwrap();
        let r = assess(&strict, rd, Role::Auto, Some(Duration::from_secs(5)));
        assert_eq!(r.state, State::Doubted(Some(Duration::from_secs(5))));
        assert_eq!(r.honest.quality.class, 187);
        assert!(finding(&r, "gnss sanity")
            .detail
            .contains("class 6 withheld"));
    }

    #[test]
    fn chrony_without_leap_seconds_is_not_a_pass() {
        let s = settings("timehat");
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal.txt");
        // chrony is synchronised, on NTP: the plain finding passes.
        let r = assess(&s, rd.clone(), Role::Auto, None);
        assert_eq!(finding(&r, "system clock").level, Level::Pass);
        // The configuration points at a zone this tzdata does not have.
        rd.chrony_leap = Some(chrony::LeapInUse::Zone {
            name: "right/UTC".into(),
            file: "/usr/share/zoneinfo/right/UTC".into(),
            ok: false,
        });
        let r = assess(&s, rd.clone(), Role::Auto, None);
        let f = finding(&r, "system clock");
        assert_eq!(f.level, Level::Warn, "{f:?}");
        for want in [
            "chrony on",
            "does not use the card's clock (GNSS)",
            "no leap seconds known (/usr/share/zoneinfo/right/UTC is missing)",
            "anyway-clock config --out /etc/anyway-clock",
            "restart chrony",
        ] {
            assert!(f.detail.contains(want), "{want}: {}", f.detail);
        }
        assert_eq!(r.exit_code(), 1);
        // No directive at all.
        rd.chrony_leap = Some(chrony::LeapInUse::Unset);
        let r = assess(&s, rd.clone(), Role::Auto, None);
        assert!(finding(&r, "system clock")
            .detail
            .contains("no leapseclist or leapsectz"));
        // Leap seconds there: back to a pass.
        rd.chrony_leap = Some(chrony::LeapInUse::List {
            path: "/usr/share/zoneinfo/leap-seconds.list".into(),
            ok: true,
        });
        let r = assess(&s, rd.clone(), Role::Auto, None);
        assert_eq!(finding(&r, "system clock").level, Level::Pass);
        // Plain profile: chrony is on NTP by design, nothing to say.
        let p = settings("plain-pi");
        let mut prd = readings("pmc-leading.txt", "ts2phc-journal.txt");
        prd.chrony_leap = Some(chrony::LeapInUse::Unset);
        let r = assess(&p, prd, Role::Auto, None);
        assert_eq!(finding(&r, "system clock").level, Level::Pass);
    }

    #[test]
    fn a_card_source_that_chrony_never_reached_is_not_a_pass() {
        let s = settings("timehat");
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal.txt");
        rd.chrony_sources = Ok(chrony::parse_sources(
            "^,*,203.0.113.45,2,10,377,9,-0.001,-0.001,0.038\n#,?,GNSS,0,0,0,-,0.000000000,0.000000000,0.000000000\n",
        )
        .unwrap());
        let r = assess(&s, rd.clone(), Role::Auto, None);
        let f = finding(&r, "system clock");
        assert_eq!(f.level, Level::Warn, "{f:?}");
        assert!(f.detail.contains("reach 0"), "{}", f.detail);
        // Reached: fine.
        rd.chrony_sources = Ok(chrony::parse_sources(
            "#,*,GNSS,0,0,377,1,0.000000012,0.000000012,0.000000100\n",
        )
        .unwrap());
        let r = assess(&s, rd, Role::Auto, None);
        assert_eq!(finding(&r, "system clock").level, Level::Pass);
    }

    #[test]
    fn the_leap_file_gets_a_warning_before_it_expires() {
        let s = settings("timehat");
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal.txt");
        let now = rd.unix_now;
        let ntp = |unix: i64| unix + 2_208_988_800;
        let table =
            |expires: i64| LeapTable::parse(&format!("#@\t{}\n3692217600\t37\n", ntp(expires)));
        rd.leaps = Some(Ok(table(now + 30 * 86_400)));
        let r = assess(&s, rd.clone(), Role::Auto, None);
        let f = finding(&r, "leap seconds");
        assert_eq!(f.level, Level::Warn);
        assert!(
            f.detail.contains("expires in 29 days") || f.detail.contains("expires in 30 days"),
            "{}",
            f.detail
        );
        assert!(f.detail.contains("tzdata"), "{}", f.detail);
        rd.leaps = Some(Ok(table(now + 90 * 86_400)));
        let r = assess(&s, rd.clone(), Role::Auto, None);
        assert!(r.findings.iter().all(|f| f.what != "leap seconds"));
    }

    #[test]
    fn an_expired_or_unreadable_leap_file_is_a_warning() {
        let s = settings("timehat");
        let mut rd = readings("pmc-leading.txt", "ts2phc-journal.txt");
        rd.leaps = Some(Ok(LeapTable::parse("#@\t3960057600\n3692217600\t37\n")));
        let r = assess(&s, rd.clone(), Role::Auto, None);
        assert!(finding(&r, "leap seconds").detail.contains("expired"));
        rd.leaps = Some(Ok(LeapTable::parse("#@\t4102444800\n3692217600\t37\n")));
        let r = assess(&s, rd.clone(), Role::Auto, None);
        assert!(r.findings.iter().all(|f| f.what != "leap seconds"));
        rd.leaps_refused = Some("1 entries, fewer than the 28 held".into());
        let r = assess(&s, rd.clone(), Role::Auto, None);
        assert!(finding(&r, "leap seconds").detail.contains("fewer"));
        assert!(read_leaps("/nonexistent/leap-seconds.list").is_err());
    }
}
