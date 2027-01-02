// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The settings file: one small TOML file from which every config is
//! rendered and every check reads its limits.
//!
//! ```toml
//! profile = "timehat"        # or "plain-pi"
//! interface = "eth1"         # the PTP port
//!
//! [oscillator]
//! kind = "tcxo"
//! ```
//!
//! Everything else has a default; `examples/` has both profiles in full.

use std::fmt;
use std::time::Duration;

use serde::Deserialize;

use anyway_ntp::access::Network;

use crate::quality::{Degradation, Oscillator, OscillatorKind, Policy};
use crate::sanity::{Limits, Position};
use crate::sm::{FrameRate, St2059};

/// The hardware this clock runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Profile {
    /// A Raspberry Pi 5 with a TimeHAT: an Intel i226 port with its own
    /// clock (PHC), a GNSS receiver whose pulse reaches the i226, a TCXO.
    #[serde(rename = "timehat")]
    TimeHat,
    /// A Raspberry Pi on its own port: hardware timestamps on the built-in
    /// port's clock, no GNSS, a plain crystal.
    #[serde(rename = "plain-pi")]
    PlainPi,
}

impl Profile {
    /// Its name, as in the settings file.
    pub fn name(self) -> &'static str {
        match self {
            Profile::TimeHat => "timehat",
            Profile::PlainPi => "plain-pi",
        }
    }

    /// Whether it has a GNSS receiver.
    pub fn has_gnss(self) -> bool {
        matches!(self, Profile::TimeHat)
    }
}

/// The PTP message rates (each a log2 of seconds) and the default domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Timing {
    /// Announce 1/s, Sync 8/s, Delay_Req 8/s, receipt timeout 3: inside
    /// the ranges of both the AES67 media profile (AES67-2023 A.2.2) and
    /// SMPTE ST 2059-2:2021 (6.5), as AES-R16-2021 5.3.2 recommends for a
    /// mixed network. Domain 0.
    #[serde(rename = "media")]
    Media,
    /// The AES67 media profile's defaults (AES67-2023 A.2.2): announce
    /// every 2 s, Sync 8/s, Delay_Req 1/s, domain 0.
    #[serde(rename = "aes67")]
    Aes67,
    /// SMPTE ST 2059-2:2021's defaults (6.5): announce 1/s, Sync 8/s,
    /// Delay_Req 8/s, domain 127.
    #[serde(rename = "st2059-2")]
    St2059,
}

/// The rates of a timing set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rates {
    /// logAnnounceInterval
    pub log_announce: i8,
    /// logSyncInterval
    pub log_sync: i8,
    /// logMinDelayReqInterval
    pub log_delay_req: i8,
    /// announceReceiptTimeout
    pub announce_receipt_timeout: u8,
    /// The domain when none is set.
    pub default_domain: u8,
}

impl Timing {
    /// Its rates.
    pub fn rates(self) -> Rates {
        match self {
            Timing::Media => Rates {
                log_announce: 0,
                log_sync: -3,
                log_delay_req: -3,
                announce_receipt_timeout: 3,
                default_domain: 0,
            },
            Timing::Aes67 => Rates {
                log_announce: 1,
                log_sync: -3,
                log_delay_req: 0,
                announce_receipt_timeout: 3,
                default_domain: 0,
            },
            Timing::St2059 => Rates {
                log_announce: 0,
                log_sync: -3,
                log_delay_req: -3,
                announce_receipt_timeout: 3,
                default_domain: 127,
            },
        }
    }

    /// Its name, as in the settings file.
    pub fn name(self) -> &'static str {
        match self {
            Timing::Media => "media",
            Timing::Aes67 => "aes67",
            Timing::St2059 => "st2059-2",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    profile: Profile,
    interface: String,
    #[serde(default)]
    domain: Option<u8>,
    #[serde(default)]
    timing: Option<Timing>,
    #[serde(default)]
    priority1: Option<u8>,
    #[serde(default)]
    priority2: Option<u8>,
    #[serde(default)]
    dscp: Option<u8>,
    #[serde(default)]
    oscillator: Option<OscillatorFile>,
    #[serde(default)]
    gnss: Option<GnssFile>,
    #[serde(default)]
    chrony: Option<ChronyFile>,
    #[serde(default)]
    linuxptp: Option<LinuxptpFile>,
    #[serde(default)]
    st2059: Option<St2059File>,
    #[serde(default)]
    ntp: Option<NtpFile>,
    #[serde(default)]
    aes70: Option<Aes70File>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Aes70File {
    enabled: Option<bool>,
    name: Option<String>,
    read_only: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NtpFile {
    serve: Option<bool>,
    allow: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct St2059File {
    sm_tlv: Option<bool>,
    frame_rate: Option<String>,
    local_offset_s: Option<i32>,
    boundary_hops: Option<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SurveyFile {
    lat: f64,
    lon: f64,
    alt_m: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OscillatorFile {
    kind: Option<OscillatorKind>,
    adev: Option<f64>,
    adev_tau: Option<f64>,
    timestamp_noise_ns: Option<f64>,
    holdover_drift_ppb: Option<f64>,
    tolerance_ppm: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct GnssFile {
    tty: Option<String>,
    baud: Option<u32>,
    pps_pin: Option<u32>,
    pps_channel: Option<u32>,
    pulse_width_ns: Option<u64>,
    correction_ns: Option<i64>,
    receiver_accuracy_ns: Option<f64>,
    lock_limit_ns: Option<u64>,
    holdover_s: Option<u64>,
    degraded_class: Option<Degradation>,
    leapfile: Option<String>,
    sanity: Option<bool>,
    survey: Option<SurveyFile>,
    position_limit_m: Option<f64>,
    satellites_drop_percent: Option<f64>,
    satellites_drop_min: Option<u32>,
    alarm_hold_s: Option<u64>,
    ntp_limit_ms: Option<f64>,
    ntp_min_sources: Option<usize>,
    require_sanity_check: Option<bool>,
    first_lock_wait_s: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChronyFile {
    servers: Option<Vec<String>>,
    nts_servers: Option<Vec<String>>,
    allow: Option<Vec<String>>,
    leapsectz: Option<String>,
    leapseclist: Option<String>,
    phc: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LinuxptpFile {
    uds: Option<String>,
    uds_ro: Option<String>,
    pmc: Option<String>,
    ts2phc_unit: Option<String>,
    stamp_all: Option<bool>,
}

/// `gnss.pulse_width_ns` when the settings do not say: ts2phc's own
/// default, right for a card that stamps rising edges only.
pub const DEFAULT_PULSE_WIDTH_NS: u64 = 500_000_000;

/// The GNSS receiver and the pulse path to the network card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gnss {
    /// The receiver's serial port (ts2phc reads its NMEA sentences).
    pub tty: String,
    /// Its baud rate.
    pub baud: u32,
    /// The network card's pin that takes the pulse (SDP index).
    pub pps_pin: u32,
    /// The external-timestamp channel of that pin.
    pub pps_channel: u32,
    /// `ts2phc.pulsewidth`, nanoseconds: less a width than a tolerance.
    /// ts2phc takes an edge for the start of a second only when it is
    /// within half of this of the second the receiver's time message
    /// gives, so a message that comes later than that loses the pulse,
    /// without a word in the log. With a card that stamps rising edges
    /// only (the patched igc) the pulse's real width does not matter and
    /// the default leaves 250 ms. A card that stamps both edges (the stock
    /// igc) needs the receiver's real width here: with more, the falling
    /// edge could be taken for a second.
    pub pulse_width_ns: u64,
    /// The settings file gives it (it is not the default).
    pub pulse_width_stated: bool,
    /// Added to every pulse timestamp: antenna, cable and receiver delay
    /// (about 5 ns a metre of cable).
    pub correction_ns: i64,
    /// The leap-seconds file.
    pub leapfile: String,
}

/// chrony's part: the system clock and NTP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chrony {
    /// NTP servers or pools, `pool` lines when the name says "pool".
    pub servers: Vec<String>,
    /// NTP servers asked with Network Time Security (RFC 8915): their
    /// answers are authenticated, so nobody on the path can forge the
    /// time the GNSS-against-NTP check compares with.
    pub nts_servers: Vec<String>,
    /// The time zone chrony reads leap seconds from (`leapsectz`). Used
    /// only where chrony cannot read `leapseclist` (before 4.6) or the
    /// list is not there, and then only when the zone exists: Debian 13's
    /// tzdata has no `right/` zones. Read from old settings files.
    pub leapsectz: String,
    /// The leap-seconds file chrony reads (`leapseclist`, chrony 4.6 and
    /// later). Default: the `gnss.leapfile` of the profile, else
    /// `/usr/share/zoneinfo/leap-seconds.list`.
    pub leapseclist: String,
    /// The card's clock as chrony's `refclock PHC` names it: a device path
    /// (`/dev/ptp1`, or a stable link such as `/dev/ptp-eth1`), or the
    /// interface name, which chrony accepts from 4.7 on. Default: the
    /// interface.
    pub phc: String,
}

/// This clock on a routing page (`[aes70]`), read by the program
/// `anyway-clock-aes70`; nothing else looks at it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Aes70 {
    /// Whether the face runs at all. Off by default.
    pub enabled: bool,
    /// The name shown; `None`: the machine's host name.
    pub name: Option<String>,
    /// Other machines may look, and not set the role.
    pub read_only: bool,
}

/// This clock as an NTP server for other machines (`[ntp]`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Ntp {
    /// Answer NTP requests from the networks in `allow`. Off by default.
    pub serve: bool,
    /// Client networks: IPv4 or IPv6 addresses, each with an optional
    /// prefix length. Checked; never a host name and never everything.
    pub allow: Vec<String>,
}

impl Ntp {
    /// The networks served now: `allow` when serving, else none.
    pub fn serving(&self) -> &[String] {
        if self.serve {
            &self.allow
        } else {
            &[]
        }
    }
}

/// Checks the client networks (`anyway_ntp::access::Network`: an IPv4 or
/// IPv6 address, optionally `/prefix`, never prefix 0, the rule the NTP
/// server uses too) and drops repeats (the same network written twice, or
/// with host bits set). Overlapping networks are refused: nft would merge
/// them, but the NTP server and a reader of the settings would see two
/// rules for one host.
fn check_networks(list: Vec<String>) -> Result<Vec<String>, Error> {
    let mut seen: Vec<(Network, String)> = Vec::new();
    let mut out = Vec::new();
    for v in list {
        let net = Network::parse(&v).map_err(|e| Error(format!("ntp.allow {v:?}: {e}")))?;
        if seen.iter().any(|(n, _)| *n == net) {
            continue;
        }
        if let Some((_, other)) = seen.iter().find(|(n, _)| n.overlaps(&net)) {
            return Err(Error(format!(
                "ntp.allow: {v:?} overlaps {other:?}; list each network once"
            )));
        }
        seen.push((net, v.clone()));
        out.push(v);
    }
    Ok(out)
}

/// Where linuxptp is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Linuxptp {
    /// ptp4l's read-write socket (SETs: root and the anyway-clock group).
    /// In ptp4l's own runtime folder, so its unit needs no other place
    /// to write.
    pub uds: String,
    /// ptp4l's read-only socket (GETs).
    pub uds_ro: String,
    /// The pmc program.
    pub pmc: String,
    /// The systemd unit ts2phc runs as.
    pub ts2phc_unit: String,
    /// The port stamps every packet it receives (`hwts_filter full`), not
    /// only those its own filter takes for PTP. A Pi 5's port left the
    /// requests of PTP 2.1 followers unstamped, so they were not answered
    /// (measured 2027-01-02). Only for a port that can (`ethtool -T` lists
    /// the receive filter "all"): with another, a CM4's, ptp4l would not
    /// start.
    pub stamp_all: bool,
}

/// Every setting, defaults filled in.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// The hardware.
    pub profile: Profile,
    /// The PTP network interface.
    pub interface: String,
    /// The PTP domain.
    pub domain: u8,
    /// The timing set.
    pub timing: Timing,
    /// priority1 when the clock is not pinned.
    pub priority1: u8,
    /// priority2.
    pub priority2: u8,
    /// DSCP of every PTP message (AES67-2023 Table 1: EF, 46).
    pub dscp: u8,
    /// The oscillator.
    pub oscillator: Oscillator,
    /// Lock limit and holdover.
    pub policy: Policy,
    /// The GNSS sanity checks (timehat profile; off on plain-pi).
    pub sanity: Limits,
    /// The ST 2059-2 SM TLV.
    pub st2059: St2059,
    /// The receiver (TimeHAT profile only).
    pub gnss: Option<Gnss>,
    /// chrony.
    pub chrony: Chrony,
    /// linuxptp's paths.
    pub linuxptp: Linuxptp,
    /// NTP for other machines.
    pub ntp: Ntp,
    /// The AES70 face.
    pub aes70: Aes70,
    /// On a GNSS clock: how long after boot priority1 stays at its start
    /// value (255) when GNSS has not locked. Once GNSS locks it rises at
    /// once.
    pub first_lock_wait: Duration,
}

/// A settings file that cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// The automatic priority1 for an oscillator kind.
///
/// A TCXO or OCXO appliance announces 128, the default of IEEE 1588-2019's
/// default profiles and of AES67-2023 A.2.2: with or without GNSS lock it is
/// a better clock than a crystal one, so it outranks devices that announce
/// 249 or 250 (the owner's ruling for the TimeHAT appliance). A plain
/// crystal is a computer's clock: it takes Anyway's automatic band, 250, and
/// leads only when nothing better is heard. Either is overridden by
/// `priority1` in the file.
pub fn automatic_priority1(kind: OscillatorKind) -> u8 {
    match kind {
        OscillatorKind::Tcxo | OscillatorKind::Ocxo => 128,
        OscillatorKind::Xo => 250,
    }
}

/// The leap-seconds file of the system's time zone database.
pub const DEFAULT_LEAPFILE: &str = "/usr/share/zoneinfo/leap-seconds.list";

fn check_name(what: &str, v: &str) -> Result<(), Error> {
    let ok = !v.is_empty()
        && v.len() <= 255
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-:@".contains(c));
    if ok {
        Ok(())
    } else {
        Err(Error(format!(
            "{what} {v:?}: use letters, digits and / . _ - : @ only"
        )))
    }
}

impl Settings {
    /// Reads and checks a settings file's text.
    pub fn parse(text: &str) -> Result<Settings, Error> {
        let f: File = toml::from_str(text).map_err(|e| Error(e.to_string()))?;
        check_name("interface", &f.interface)?;
        if f.interface.len() > 15 || f.interface.contains('/') {
            return Err(Error(format!(
                "interface {:?}: not an interface name",
                f.interface
            )));
        }
        let timing = f.timing.unwrap_or(Timing::Media);
        let domain = f.domain.unwrap_or(timing.rates().default_domain);
        if domain > 127 {
            return Err(Error(format!(
                "domain {domain}: AES67 and ST 2059-2 allow 0 to 127"
            )));
        }
        let o = f.oscillator.unwrap_or(OscillatorFile {
            kind: None,
            adev: None,
            adev_tau: None,
            timestamp_noise_ns: None,
            holdover_drift_ppb: None,
            tolerance_ppm: None,
        });
        let default_kind = match f.profile {
            Profile::TimeHat => OscillatorKind::Tcxo,
            Profile::PlainPi => OscillatorKind::Xo,
        };
        let oscillator = Oscillator {
            kind: o.kind.unwrap_or(default_kind),
            adev: o.adev,
            adev_tau: o.adev_tau.unwrap_or(1.0),
            timestamp_noise_ns: o.timestamp_noise_ns,
            holdover_drift_ppb: o.holdover_drift_ppb,
            tolerance_ppm: o.tolerance_ppm,
        };
        // (name, value, zero allowed)
        for (name, v, zero_ok) in [
            ("oscillator.adev", oscillator.adev, false),
            ("oscillator.adev_tau", Some(oscillator.adev_tau), false),
            (
                "oscillator.timestamp_noise_ns",
                oscillator.timestamp_noise_ns,
                true,
            ),
            // 0 would keep the locked accuracy through all of holdover.
            (
                "oscillator.holdover_drift_ppb",
                oscillator.holdover_drift_ppb,
                false,
            ),
            ("oscillator.tolerance_ppm", oscillator.tolerance_ppm, false),
        ] {
            if let Some(v) = v {
                if !v.is_finite() || v < 0.0 || (v == 0.0 && !zero_ok) {
                    return Err(Error(format!("{name} {v}: must be a positive number")));
                }
            }
        }
        let priority1 = f
            .priority1
            .unwrap_or_else(|| automatic_priority1(oscillator.kind));
        if priority1 <= 2 {
            return Err(Error(format!(
                "priority1 {priority1}: 0 is left for a person, 1 and 2 are the pinned primary and backup (`anyway-clock pin`); the automatic value must be 3 or more"
            )));
        }
        let g = f.gnss;
        if !f.profile.has_gnss() && g.is_some() {
            return Err(Error(
                "[gnss] is for the timehat profile; plain-pi has no receiver".into(),
            ));
        }
        let g = g.unwrap_or_default();
        let g_first_lock_wait = g.first_lock_wait_s;
        let policy = Policy {
            lock_limit_ns: g.lock_limit_ns.unwrap_or(100),
            holdover: Duration::from_secs(g.holdover_s.unwrap_or(300)),
            degradation: g.degraded_class.unwrap_or(Degradation::B),
            receiver_accuracy_ns: g.receiver_accuracy_ns,
        };
        let d = Limits::default();
        let survey = match &g.survey {
            None => None,
            Some(p) => {
                let ok = p.lat.is_finite()
                    && p.lon.is_finite()
                    && p.lat.abs() <= 90.0
                    && p.lon.abs() <= 180.0
                    && p.alt_m.is_none_or(|a| a.is_finite() && a.abs() < 100_000.0);
                if !ok {
                    return Err(Error(
                        "gnss.survey: lat -90 to 90, lon -180 to 180, alt_m in metres".into(),
                    ));
                }
                Some(Position {
                    lat_deg: p.lat,
                    lon_deg: p.lon,
                    alt_m: p.alt_m,
                })
            }
        };
        let sanity = Limits {
            enabled: f.profile.has_gnss() && g.sanity.unwrap_or(true),
            survey,
            position_limit_m: g.position_limit_m.unwrap_or(d.position_limit_m),
            satellites_drop_percent: g
                .satellites_drop_percent
                .unwrap_or(d.satellites_drop_percent),
            satellites_drop_min: g.satellites_drop_min.unwrap_or(d.satellites_drop_min),
            window: d.window,
            hold: g.alarm_hold_s.map_or(d.hold, Duration::from_secs),
            ntp_limit_s: g.ntp_limit_ms.map_or(d.ntp_limit_s, |ms| ms / 1e3),
            ntp_min_sources: g.ntp_min_sources.unwrap_or(d.ntp_min_sources),
            require_check: g.require_sanity_check.unwrap_or(false),
        };
        if !(sanity.position_limit_m.is_finite() && sanity.position_limit_m > 0.0) {
            return Err(Error("gnss.position_limit_m: a positive number".into()));
        }
        if !(sanity.satellites_drop_percent > 0.0 && sanity.satellites_drop_percent < 100.0) {
            return Err(Error(
                "gnss.satellites_drop_percent: more than 0, less than 100".into(),
            ));
        }
        if sanity.satellites_drop_min == 0 {
            return Err(Error("gnss.satellites_drop_min: 1 or more".into()));
        }
        if !(sanity.ntp_limit_s.is_finite() && sanity.ntp_limit_s > 0.0) {
            return Err(Error("gnss.ntp_limit_ms: a positive number".into()));
        }
        if sanity.ntp_min_sources == 0 {
            return Err(Error("gnss.ntp_min_sources: 1 or more".into()));
        }
        let s = f.st2059.unwrap_or(St2059File {
            sm_tlv: None,
            frame_rate: None,
            local_offset_s: None,
            boundary_hops: None,
        });
        let sd = St2059::default();
        let st2059 = St2059 {
            sm_tlv: s.sm_tlv.unwrap_or(sd.sm_tlv),
            frame_rate: match &s.frame_rate {
                None => sd.frame_rate,
                Some(t) => FrameRate::parse(t).ok_or_else(|| {
                    Error(format!(
                        "st2059.frame_rate {t:?}: a rate such as \"30000/1001\" or \"25\""
                    ))
                })?,
            },
            local_offset_s: s.local_offset_s.unwrap_or(sd.local_offset_s),
            boundary_hops: s.boundary_hops.unwrap_or(sd.boundary_hops),
        };
        // UTC-12 to UTC+14.
        if !(-12 * 3600..=14 * 3600).contains(&st2059.local_offset_s) {
            return Err(Error(format!(
                "st2059.local_offset_s {}: -43200 to 50400 (UTC-12 to UTC+14)",
                st2059.local_offset_s
            )));
        }
        if !(1..=1_000_000).contains(&policy.lock_limit_ns) {
            return Err(Error(format!(
                "gnss.lock_limit_ns {}: 1 to 1000000",
                policy.lock_limit_ns
            )));
        }
        if let Some(r) = policy.receiver_accuracy_ns {
            if !r.is_finite() || r < 0.0 {
                return Err(Error(format!(
                    "gnss.receiver_accuracy_ns {r}: 0 or a positive number"
                )));
            }
        }
        let gnss = if f.profile.has_gnss() {
            let gnss = Gnss {
                tty: g.tty.unwrap_or_else(|| "/dev/ttyAMA0".into()),
                baud: g.baud.unwrap_or(38400),
                pps_pin: g.pps_pin.unwrap_or(2),
                pps_channel: g.pps_channel.unwrap_or(0),
                pulse_width_stated: g.pulse_width_ns.is_some(),
                pulse_width_ns: g.pulse_width_ns.unwrap_or(DEFAULT_PULSE_WIDTH_NS),
                correction_ns: g.correction_ns.unwrap_or(0),
                leapfile: g.leapfile.unwrap_or_else(|| DEFAULT_LEAPFILE.into()),
            };
            check_name("gnss.tty", &gnss.tty)?;
            check_name("gnss.leapfile", &gnss.leapfile)?;
            if gnss.pulse_width_ns == 0 || gnss.pulse_width_ns >= 1_000_000_000 {
                return Err(Error("gnss.pulse_width_ns: between 1 and 999999999".into()));
            }
            Some(gnss)
        } else {
            None
        };
        let c = f.chrony.unwrap_or(ChronyFile {
            servers: None,
            nts_servers: None,
            allow: None,
            leapsectz: None,
            leapseclist: None,
            phc: None,
        });
        if c.allow.as_ref().is_some_and(|a| !a.is_empty()) {
            return Err(Error(
                "chrony.allow has moved: list the networks in [ntp] allow, with serve = true"
                    .into(),
            ));
        }
        let chrony = Chrony {
            servers: c.servers.unwrap_or_else(|| vec!["pool.ntp.org".into()]),
            nts_servers: c.nts_servers.unwrap_or_default(),
            leapsectz: c.leapsectz.unwrap_or_else(|| "right/UTC".into()),
            leapseclist: c.leapseclist.unwrap_or_else(|| {
                gnss.as_ref()
                    .map_or_else(|| DEFAULT_LEAPFILE.into(), |g| g.leapfile.clone())
            }),
            phc: c.phc.unwrap_or_else(|| f.interface.clone()),
        };
        for s in chrony.servers.iter().chain(&chrony.nts_servers) {
            check_name("chrony entry", s)?;
        }
        if let Some(twice) = chrony
            .nts_servers
            .iter()
            .find(|n| chrony.servers.contains(n))
        {
            return Err(Error(format!(
                "chrony.nts_servers {twice:?} is in chrony.servers too: name a server once"
            )));
        }
        let n = f.ntp.unwrap_or(NtpFile {
            serve: None,
            allow: None,
        });
        let ntp = Ntp {
            serve: n.serve.unwrap_or(false),
            allow: check_networks(n.allow.unwrap_or_default())?,
        };
        let a = f.aes70.unwrap_or_default();
        let aes70 = Aes70 {
            enabled: a.enabled.unwrap_or(false),
            name: a.name,
            read_only: a.read_only.unwrap_or(false),
        };
        if let Some(name) = &aes70.name {
            // A DNS-SD instance name holds 63 bytes (RFC 6763 4.1.1).
            if name.trim().is_empty() || name.len() > 63 || name.chars().any(char::is_control) {
                return Err(Error(format!(
                    "aes70.name {name:?}: 1 to 63 bytes, no control characters"
                )));
            }
        }
        if ntp.serve && ntp.allow.is_empty() {
            return Err(Error(
                "ntp.serve = true needs the client networks in ntp.allow".into(),
            ));
        }
        check_name("chrony.leapsectz", &chrony.leapsectz)?;
        check_name("chrony.leapseclist", &chrony.leapseclist)?;
        if !chrony.leapseclist.starts_with('/') {
            return Err(Error(format!(
                "chrony.leapseclist {:?}: an absolute path",
                chrony.leapseclist
            )));
        }
        check_name("chrony.phc", &chrony.phc)?;
        if chrony.phc.contains('/') && !chrony.phc.starts_with("/dev/") {
            return Err(Error(format!(
                "chrony.phc {:?}: a path under /dev/ or an interface name",
                chrony.phc
            )));
        }
        let l = f.linuxptp.unwrap_or(LinuxptpFile {
            uds: None,
            uds_ro: None,
            pmc: None,
            ts2phc_unit: None,
            stamp_all: None,
        });
        let linuxptp = Linuxptp {
            uds: l.uds.unwrap_or_else(|| "/run/anyway-ptp4l/ptp4l".into()),
            uds_ro: l
                .uds_ro
                .unwrap_or_else(|| "/run/anyway-ptp4l/ptp4l-ro".into()),
            pmc: l.pmc.unwrap_or_else(|| "pmc".into()),
            ts2phc_unit: l.ts2phc_unit.unwrap_or_else(|| "anyway-ts2phc".into()),
            stamp_all: l.stamp_all.unwrap_or(false),
        };
        check_name("linuxptp.uds", &linuxptp.uds)?;
        check_name("linuxptp.uds_ro", &linuxptp.uds_ro)?;
        check_name("linuxptp.pmc", &linuxptp.pmc)?;
        // A unit name, not a path or a journalctl pattern.
        check_name("linuxptp.ts2phc_unit", &linuxptp.ts2phc_unit)?;
        if linuxptp.ts2phc_unit.contains('/') {
            return Err(Error(format!(
                "linuxptp.ts2phc_unit {:?}: a unit name, without /",
                linuxptp.ts2phc_unit
            )));
        }
        let first_lock_wait = g_first_lock_wait.unwrap_or(300);
        if first_lock_wait > 86_400 {
            return Err(Error(format!(
                "gnss.first_lock_wait_s {first_lock_wait}: 0 to 86400"
            )));
        }
        let dscp = f.dscp.unwrap_or(46);
        if dscp > 63 {
            return Err(Error(format!("dscp {dscp}: 0 to 63")));
        }
        Ok(Settings {
            profile: f.profile,
            interface: f.interface,
            domain,
            timing,
            priority1,
            priority2: f.priority2.unwrap_or(128),
            dscp,
            oscillator,
            policy,
            sanity,
            st2059,
            gnss,
            chrony,
            linuxptp,
            ntp,
            aes70,
            first_lock_wait: Duration::from_secs(first_lock_wait),
        })
    }

    /// The priority1 ptp4l starts with (its config file's): on a clock
    /// with a GNSS receiver 255, raised by `anyway-clock serve` once GNSS
    /// has locked ([`crate::pin::first_lock_gate`]); otherwise the
    /// automatic value.
    pub fn start_priority1(&self) -> u8 {
        if self.gnss.is_some() {
            crate::pin::START_PRIORITY1
        } else {
            self.priority1
        }
    }

    /// Reads and checks a settings file.
    pub fn load(path: &std::path::Path) -> Result<Settings, Error> {
        let text =
            std::fs::read_to_string(path).map_err(|e| Error(format!("{}: {e}", path.display())))?;
        Settings::parse(&text).map_err(|e| Error(format!("{}: {e}", path.display())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_lock_wait_and_the_start_priority() {
        let s = Settings::parse("profile = \"timehat\"\ninterface = \"eth1\"\n").unwrap();
        assert_eq!(s.first_lock_wait, Duration::from_secs(300));
        // A GNSS clock starts last in rank, whatever its automatic value.
        assert_eq!((s.priority1, s.start_priority1()), (128, 255));
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[gnss]\nfirst_lock_wait_s = 0\n",
        )
        .unwrap();
        assert_eq!(s.first_lock_wait, Duration::ZERO);
        assert!(Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[gnss]\nfirst_lock_wait_s = 86401\n"
        )
        .is_err());
        // No receiver: ptp4l starts at the automatic value, as before.
        let p = Settings::parse("profile = \"plain-pi\"\ninterface = \"eth0\"\n").unwrap();
        assert_eq!((p.priority1, p.start_priority1()), (250, 250));
    }

    #[test]
    fn ptp4l_sockets_are_in_its_own_runtime_folder() {
        let s = Settings::parse("profile = \"timehat\"\ninterface = \"eth1\"\n").unwrap();
        assert_eq!(s.linuxptp.uds, "/run/anyway-ptp4l/ptp4l");
        assert_eq!(s.linuxptp.uds_ro, "/run/anyway-ptp4l/ptp4l-ro");
    }

    #[test]
    fn nts_servers_are_named_apart() {
        let s = Settings::parse(
            "profile = \"plain-pi\"\ninterface = \"eth0\"\n[chrony]\nservers = [\"pool.ntp.org\"]\nnts_servers = [\"nts.example.net\", \"192.0.2.9\"]\n",
        )
        .unwrap();
        assert_eq!(s.chrony.nts_servers, ["nts.example.net", "192.0.2.9"]);
        assert!(
            Settings::parse("profile = \"plain-pi\"\ninterface = \"eth0\"\n")
                .unwrap()
                .chrony
                .nts_servers
                .is_empty()
        );
        // Checked like every name: nothing that could add an option or a line.
        for bad in ["nts.example.net nts", "a\\nserver b", ""] {
            let t = format!(
                "profile = \"plain-pi\"\ninterface = \"eth0\"\n[chrony]\nnts_servers = [\"{bad}\"]\n"
            );
            assert!(Settings::parse(&t).is_err(), "{bad:?}");
        }
        // A name in both lists is one server asked twice: refused.
        assert!(Settings::parse(
            "profile = \"plain-pi\"\ninterface = \"eth0\"\n[chrony]\nservers = [\"a.example\"]\nnts_servers = [\"a.example\"]\n"
        )
        .is_err());
    }

    #[test]
    fn the_smallest_timehat_file_and_its_defaults() {
        let s = Settings::parse("profile = \"timehat\"\ninterface = \"eth1\"\n").unwrap();
        assert_eq!(s.profile, Profile::TimeHat);
        assert_eq!(s.domain, 0);
        assert_eq!(s.timing, Timing::Media);
        assert_eq!(s.priority1, 128);
        assert_eq!(s.priority2, 128);
        assert_eq!(s.dscp, 46);
        assert_eq!(s.oscillator.kind, OscillatorKind::Tcxo);
        assert_eq!(s.oscillator.adev, None);
        assert_eq!(s.policy.lock_limit_ns, 100);
        assert_eq!(s.policy.holdover, Duration::from_secs(300));
        let g = s.gnss.unwrap();
        assert_eq!(g.baud, 38400);
        assert_eq!(g.pps_pin, 2);
        assert_eq!(s.chrony.servers, vec!["pool.ntp.org".to_string()]);
        assert_eq!(s.linuxptp.uds_ro, "/run/anyway-ptp4l/ptp4l-ro");
        assert_eq!(s.policy.degradation, Degradation::B);
        assert!(s.sanity.enabled);
        assert_eq!(s.sanity.survey, None);
        assert_eq!(s.sanity.ntp_limit_s, 0.1);
        assert!(!s.sanity.require_check);
        assert!(!s.st2059.sm_tlv);
        assert_eq!(s.st2059.frame_rate.to_string(), "30000/1001");
        assert_eq!(s.st2059.boundary_hops, 1);
    }

    #[test]
    fn sanity_survey_and_st2059_settings() {
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[oscillator]\ntolerance_ppm = 2.0\n[gnss]\ndegraded_class = \"aes67\"\nntp_limit_ms = 20\nalarm_hold_s = 5\nrequire_sanity_check = true\n[gnss.survey]\nlat = 0.5\nlon = -30.25\nalt_m = 10.0\n[st2059]\nframe_rate = \"50/2\"\nlocal_offset_s = -18000\nsm_tlv = true\nboundary_hops = 3\n",
        )
        .unwrap();
        assert_eq!(s.oscillator.tolerance_ppm, Some(2.0));
        assert_eq!(s.policy.degradation, Degradation::Aes67);
        assert_eq!(s.sanity.ntp_limit_s, 0.02);
        assert_eq!(s.sanity.hold, Duration::from_secs(5));
        assert!(s.sanity.require_check);
        assert_eq!(s.sanity.survey.unwrap().alt_m, Some(10.0));
        assert_eq!(s.st2059.frame_rate.to_string(), "25/1");
        assert_eq!(s.st2059.local_offset_s, -18000);
        assert!(s.st2059.sm_tlv);
        assert_eq!(s.st2059.boundary_hops, 3);
        // plain-pi has no receiver: the checks are off.
        let p = Settings::parse("profile = \"plain-pi\"\ninterface = \"eth0\"\n").unwrap();
        assert!(!p.sanity.enabled);
    }

    #[test]
    fn ntp_serving_is_off_until_asked_and_names_its_networks() {
        let s = Settings::parse("profile = \"timehat\"\ninterface = \"eth1\"\n").unwrap();
        assert!(!s.ntp.serve);
        assert!(s.ntp.allow.is_empty());
        assert!(s.ntp.serving().is_empty());
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[ntp]\nserve = true\nallow = [\"192.0.2.0/24\", \"198.51.100.7\", \"2001:db8::/32\"]\n",
        )
        .unwrap();
        assert!(s.ntp.serve);
        assert_eq!(
            s.ntp.serving(),
            ["192.0.2.0/24", "198.51.100.7", "2001:db8::/32"]
        );
        // The same network twice (as written, or with host bits set) is
        // kept once; nft would merge it, chrony would repeat it.
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[ntp]\nserve = true\nallow = [\"192.0.2.0/24\", \"192.0.2.0/24\", \"192.0.2.7/24\", \"198.51.100.0/24\"]\n",
        )
        .unwrap();
        assert_eq!(s.ntp.serving(), ["192.0.2.0/24", "198.51.100.0/24"]);
        // IPv4 and IPv6 never overlap; neighbours do not either.
        assert!(Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[ntp]\nallow = [\"192.0.2.0/25\", \"192.0.2.128/25\", \"::ffff:192.0.2.0/120\"]\n"
        )
        .is_ok());
        // Networks kept while serving is off: nothing is served.
        let s = Settings::parse(
            "profile = \"plain-pi\"\ninterface = \"eth0\"\n[ntp]\nallow = [\"192.0.2.0/24\"]\n",
        )
        .unwrap();
        assert!(!s.ntp.serve);
        assert!(s.ntp.serving().is_empty());
        // The old place for the networks: an empty list is still read.
        assert!(Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[chrony]\nallow = []\n"
        )
        .is_ok());
        let e = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[chrony]\nallow = [\"192.0.2.0/24\"]\n",
        )
        .unwrap_err();
        assert!(e.0.contains("[ntp]"), "{e}");
    }

    #[test]
    fn a_plain_pi_takes_the_automatic_band() {
        let s = Settings::parse("profile = \"plain-pi\"\ninterface = \"eth0\"\n").unwrap();
        assert_eq!(s.oscillator.kind, OscillatorKind::Xo);
        assert_eq!(s.priority1, 250);
        assert!(s.gnss.is_none());
        let s = Settings::parse("profile = \"plain-pi\"\ninterface = \"eth0\"\npriority1 = 128\n")
            .unwrap();
        assert_eq!(s.priority1, 128);
    }

    #[test]
    fn the_st2059_timing_moves_the_default_domain() {
        let s =
            Settings::parse("profile = \"timehat\"\ninterface = \"eth1\"\ntiming = \"st2059-2\"\n")
                .unwrap();
        assert_eq!(s.domain, 127);
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\ntiming = \"st2059-2\"\ndomain = 3\n",
        )
        .unwrap();
        assert_eq!(s.domain, 3);
    }

    #[test]
    fn the_leap_second_sources() {
        // Old settings files name only leapsectz: still read, and the
        // list gets its default beside it.
        let s = Settings::parse(
            "profile = \"plain-pi\"\ninterface = \"eth0\"\n[chrony]\nleapsectz = \"right/Etc/UTC\"\n",
        )
        .unwrap();
        assert_eq!(s.chrony.leapsectz, "right/Etc/UTC");
        assert_eq!(
            s.chrony.leapseclist,
            "/usr/share/zoneinfo/leap-seconds.list"
        );
        let s = Settings::parse("profile = \"plain-pi\"\ninterface = \"eth0\"\n").unwrap();
        assert_eq!(s.chrony.leapsectz, "right/UTC");
        // The timehat profile's list is the one ts2phc reads.
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[gnss]\nleapfile = \"/srv/leaps.list\"\n",
        )
        .unwrap();
        assert_eq!(s.chrony.leapseclist, "/srv/leaps.list");
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[gnss]\nleapfile = \"/srv/leaps.list\"\n[chrony]\nleapseclist = \"/srv/other.list\"\n",
        )
        .unwrap();
        assert_eq!(s.chrony.leapseclist, "/srv/other.list");
    }

    #[test]
    fn refusals() {
        let base = "profile = \"timehat\"\ninterface = \"eth1\"\n";
        for extra in [
            "domain = 128\n",
            "priority1 = 1\n",
            "priority1 = 0\n",
            "dscp = 64\n",
            "colour = \"red\"\n",
            "[oscillator]\nadev = -1.0\n",
            "[oscillator]\nkind = \"rubidium\"\n",
            "[gnss]\npulse_width_ns = 0\n",
            "[gnss]\ntty = \"/dev/tty AMA0\"\n",
            "[chrony]\nallow = [\"10.0.0.0/8\"]\n",
            "[ntp]\nserve = true\n",
            "[ntp]\nserve = true\nallow = []\n",
            "[ntp]\nallow = [\"10.0.0.0/33\"]\n",
            "[ntp]\nallow = [\"10.0.0.0/8\\nrogue\"]\n",
            "[ntp]\nallow = [\"10.0.0.0/8 rogue\"]\n",
            "[ntp]\nallow = [\"all\"]\n",
            "[ntp]\nallow = [\"0.0.0.0/0\"]\n",
            "[ntp]\nallow = [\"::/0\"]\n",
            "[ntp]\nallow = [\"ntp.example\"]\n",
            "[ntp]\nallow = [\"10.0.0.0/08\"]\n",
            "[ntp]\nallow = [\"2001:db8::/032\"]\n",
            "[ntp]\nallow = [\"198.51.100.0/24\", \"198.51.100.128/25\"]\n",
            "[ntp]\nallow = [\"198.51.100.9\", \"198.51.100.0/24\"]\n",
            "[ntp]\nallow = [\"2001:db8::/32\", \"2001:db8:1::/48\"]\n",
            "[ntp]\nserve = true\nallow = [\"10.0.0.0/8\"]\nnts = true\n",
            "[chrony]\nphc = \"/tmp/ptp0\"\n",
            "[chrony]\nphc = \"/dev/ptp0 poll 9\"\n",
            "[chrony]\nleapseclist = \"leap-seconds.list\"\n",
            "[chrony]\nleapseclist = \"/usr/share/leap seconds\"\n",
            "[gnss]\nlock_limit_ns = 0\n",
            "[gnss]\nlock_limit_ns = 1000001\n",
            "[gnss]\nreceiver_accuracy_ns = -1.0\n",
            "[oscillator]\nholdover_drift_ppb = 0.0\n",
            "[linuxptp]\nts2phc_unit = \"*\"\n",
            "[linuxptp]\nts2phc_unit = \"a/b\"\n",
            "[linuxptp]\npmc = \"pmc -b 9\"\n",
            "[oscillator]\ntolerance_ppm = 0.0\n",
            "[gnss]\ndegraded_class = \"a\"\n",
            "[gnss.survey]\nlat = 91.0\nlon = 0.0\n",
            "[gnss.survey]\nlat = 1.0\n",
            "[gnss]\nposition_limit_m = 0.0\n",
            "[gnss]\nsatellites_drop_percent = 100.0\n",
            "[gnss]\nsatellites_drop_min = 0\n",
            "[gnss]\nntp_limit_ms = -1.0\n",
            "[gnss]\nntp_min_sources = 0\n",
            "[st2059]\nframe_rate = \"25/0\"\n",
            "[st2059]\nlocal_offset_s = 90000\n",
            "[st2059]\nsmtlv = true\n",
        ] {
            assert!(
                Settings::parse(&format!("{base}{extra}")).is_err(),
                "accepted {extra:?}"
            );
        }
        assert!(Settings::parse("profile = \"timehat\"\n").is_err());
        assert!(Settings::parse("profile = \"timehat\"\ninterface = \"a/b\"\n").is_err());
        assert!(Settings::parse(
            "profile = \"plain-pi\"\ninterface = \"eth0\"\n[gnss]\nbaud = 9600\n"
        )
        .is_err());
    }

    #[test]
    fn the_aes70_face_is_off_until_asked_for() {
        let base = "profile = \"timehat\"\ninterface = \"eth1\"\n";
        assert_eq!(Settings::parse(base).unwrap().aes70, Aes70::default());
        let s = Settings::parse(&format!(
            "{base}[aes70]\nenabled = true\nname = \"Roof clock\"\nread_only = true\n"
        ))
        .unwrap();
        assert!(s.aes70.enabled && s.aes70.read_only);
        assert_eq!(s.aes70.name.as_deref(), Some("Roof clock"));
        for bad in [" ", "a\\nb", &"x".repeat(64)] {
            let e = Settings::parse(&format!("{base}[aes70]\nname = \"{bad}\"\n")).unwrap_err();
            assert!(e.0.contains("aes70.name"), "{e}");
        }
        assert!(Settings::parse(&format!("{base}[aes70]\nport = 1\n")).is_err());
    }
}
