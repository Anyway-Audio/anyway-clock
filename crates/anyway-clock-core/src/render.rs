// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The configs for ptp4l, ts2phc and chrony, rendered from the settings.
//!
//! Written from the option descriptions in ptp4l(8), ts2phc(8) and
//! chrony.conf(5). What each profile does:
//!
//! - **timehat**: ts2phc steers the i226's clock (PHC) to the GNSS pulse,
//!   taking the time of day from the receiver's NMEA sentences; ptp4l serves
//!   that clock and never steers it (`free_running 1`); chrony steers the
//!   system clock to the PHC (a `refclock PHC`, TAI corrected to UTC) and
//!   keeps NTP servers as a cross-check.
//! - **plain-pi**: ptp4l on the built-in port's clock, as an ordinary clock
//!   that follows a better leader and steers its clock to it, or leads with
//!   its own; chrony keeps the system clock on NTP.
//!
//! Both start at clockClass 248 and accuracy unknown: a clock claims a lock
//! only once it can show one (`anyway-clock serve --apply-quality`).

use std::fmt::Write;

use crate::quality::{ptp_variance, scaled_log_variance, VARIANCE_UNKNOWN};
use crate::settings::{Profile, Settings};

/// One rendered file: its name and text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// The file name (`ptp4l.conf`).
    pub name: &'static str,
    /// Its text.
    pub text: String,
}

const HEADER: &str = "# Rendered by anyway-clock from its settings file. Edit the settings and\n# render again (`anyway-clock config`); changes made here are lost.\n";

/// The offsetScaledLogVariance the settings justify (0xFFFF when the
/// oscillator's stability is not stated).
pub fn variance(s: &Settings) -> u16 {
    ptp_variance(&s.oscillator)
        .map(scaled_log_variance)
        .unwrap_or(VARIANCE_UNKNOWN)
}

/// ptp4l.conf
pub fn ptp4l(s: &Settings) -> String {
    let r = s.timing.rates();
    let mut t = String::from(HEADER);
    let _ = writeln!(
        t,
        "# Profile {}, timing {}. Message rates are log2 of seconds.",
        s.profile.name(),
        s.timing.name()
    );
    t.push_str("\n[global]\n");
    let mut kv = |k: &str, v: String| {
        let _ = writeln!(t, "{k:<26}{v}");
    };
    kv("domainNumber", s.domain.to_string());
    kv("priority1", s.start_priority1().to_string());
    kv("priority2", s.priority2.to_string());
    kv("clockClass", "248".into());
    kv("clockAccuracy", "0xFE".into());
    kv("offsetScaledLogVariance", format!("0x{:04X}", variance(s)));
    kv("timeSource", "0xA0".into());
    kv("logAnnounceInterval", r.log_announce.to_string());
    kv("logSyncInterval", r.log_sync.to_string());
    kv("logMinDelayReqInterval", r.log_delay_req.to_string());
    kv(
        "announceReceiptTimeout",
        r.announce_receipt_timeout.to_string(),
    );
    kv("network_transport", "UDPv4".into());
    kv("delay_mechanism", "E2E".into());
    kv("time_stamping", "hardware".into());
    if s.linuxptp.stamp_all {
        kv("hwts_filter", "full".into());
    }
    kv("twoStepFlag", "1".into());
    kv("dscp_event", s.dscp.to_string());
    kv("dscp_general", s.dscp.to_string());
    kv("udp_ttl", "1".into());
    kv(
        "free_running",
        if s.profile == Profile::TimeHat {
            "1".into()
        } else {
            "0".into()
        },
    );
    kv("uds_address", s.linuxptp.uds.clone());
    kv("uds_ro_address", s.linuxptp.uds_ro.clone());
    kv("use_syslog", "1".into());
    kv("verbose", "0".into());
    kv("summary_interval", "4".into());
    if s.profile == Profile::TimeHat {
        t.push_str("# free_running 1: ts2phc steers the card's clock to GNSS; ptp4l must not.\n");
    }
    if s.start_priority1() != s.priority1 {
        let _ = writeln!(
            t,
            "# priority1 {}: last in rank at every start, before ts2phc has set the\n# card's clock. `anyway-clock serve` sets {} (or a pinned 1 or 2) once GNSS\n# has locked, or {} s after boot without a lock.",
            s.start_priority1(),
            s.priority1,
            s.first_lock_wait.as_secs()
        );
    }
    let _ = write!(t, "\n[{}]\n", s.interface);
    t
}

/// ts2phc.conf (TimeHAT only). Run as `ts2phc -f ts2phc.conf -s nmea`:
/// the interface's section names the clock to steer.
pub fn ts2phc(s: &Settings) -> Option<String> {
    let g = s.gnss.as_ref()?;
    let mut t = String::from(HEADER);
    t.push_str("# Run: ts2phc -f <this file> -s nmea\n");
    t.push_str("# The pulse comes in on the card's pin; the time of day from the receiver.\n");
    t.push_str("\n[global]\n");
    let mut kv = |k: &str, v: String| {
        let _ = writeln!(t, "{k:<26}{v}");
    };
    kv("use_syslog", "1".into());
    kv("verbose", "0".into());
    kv("logging_level", "6".into());
    kv("leapfile", g.leapfile.clone());
    kv("ts2phc.nmea_serialport", g.tty.clone());
    kv("ts2phc.nmea_baudrate", g.baud.to_string());
    kv("ts2phc.pulsewidth", g.pulse_width_ns.to_string());
    let _ = write!(t, "\n[{}]\n", s.interface);
    let mut kv = |k: &str, v: String| {
        let _ = writeln!(t, "{k:<26}{v}");
    };
    kv("ts2phc.pin_index", g.pps_pin.to_string());
    kv("ts2phc.channel", g.pps_channel.to_string());
    kv("ts2phc.extts_polarity", "both".into());
    kv("ts2phc.extts_correction", g.correction_ns.to_string());
    Some(t)
}

/// What the machine offers chrony for leap seconds: the facts that decide
/// which directive chrony.conf gets. Rendering is a function of the
/// settings and these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeapEnv {
    /// The installed chrony's (major, minor), None when not known (not
    /// installed, or `chronyd --version` unreadable).
    pub chrony: Option<(u32, u32)>,
    /// The leap-seconds list (`chrony.leapseclist`) is there and has
    /// entries.
    pub list_present: bool,
    /// The time zone `chrony.leapsectz` names exists under the system's
    /// zoneinfo. Debian 13's tzdata has no `right/` zones.
    pub zone_present: bool,
}

/// The first chrony that reads `leapseclist` (its NEWS: new in 4.6).
pub const LEAPSECLIST_SINCE: (u32, u32) = (4, 6);

/// The leap seconds directive chrony.conf gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeapChoice {
    /// `leapseclist <path>`
    List(String),
    /// `leapsectz <zone>`
    Zone(String),
    /// Neither can be used here: chrony would know no leap seconds, so
    /// its `tai` card clock is ignored. `leapsectz` is written anyway (the
    /// machine may get its tzdata later) with a comment saying so.
    Neither(String),
}

impl LeapEnv {
    /// A machine with a current chrony and the system's list: what the
    /// golden files show.
    pub const MODERN: LeapEnv = LeapEnv {
        chrony: Some((4, 6)),
        list_present: true,
        zone_present: false,
    };

    /// Looks at this machine: `chronyd --version` and the files.
    pub fn detect(s: &Settings) -> LeapEnv {
        let zone = std::path::Path::new("/usr/share/zoneinfo").join(&s.chrony.leapsectz);
        LeapEnv {
            chrony: ["chronyd", "/usr/sbin/chronyd"].iter().find_map(|p| {
                let out = crate::run::Command::new(
                    p,
                    &["--version".to_string()],
                    std::time::Duration::from_secs(3),
                )
                .output()
                .ok()?;
                chrony_version(&out)
            }),
            list_present: std::fs::read_to_string(&s.chrony.leapseclist)
                .is_ok_and(|t| !crate::sm::LeapTable::parse(&t).entries.is_empty()),
            zone_present: zone.is_file(),
        }
    }

    /// The directive to write. The list wins where chrony reads it: it is
    /// the file ts2phc and `serve` use too. A chrony of unknown version
    /// gets the zone when there is one (an old chrony refuses the
    /// directive it does not know and does not start).
    pub fn choose(&self, s: &Settings) -> LeapChoice {
        let list = || LeapChoice::List(s.chrony.leapseclist.clone());
        let zone = || LeapChoice::Zone(s.chrony.leapsectz.clone());
        match self.chrony {
            Some(v) if v >= LEAPSECLIST_SINCE && self.list_present => list(),
            Some(_) if self.zone_present => zone(),
            Some(_) => LeapChoice::Neither(s.chrony.leapsectz.clone()),
            None if self.zone_present => zone(),
            None if self.list_present => list(),
            None => LeapChoice::Neither(s.chrony.leapsectz.clone()),
        }
    }
}

/// The version in `chronyd --version` ("chronyd (chrony) version 4.6.1 (...)").
pub fn chrony_version(text: &str) -> Option<(u32, u32)> {
    let rest = text.split("version ").nth(1)?;
    let mut n = rest
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .next()?
        .split('.');
    Some((n.next()?.parse().ok()?, n.next()?.parse().ok()?))
}

/// The reference ID chrony.conf gives the card's clock: what NTP clients
/// see as this server's reference, and what `chronyc selectopts` names.
pub const GNSS_REFID: &str = "GNSS";

/// chrony.conf
///
/// Serving NTP (`[ntp] serve`), chrony answers the listed networks at the
/// stratum its own selection gives: 1 on the card's clock, one more than
/// its NTP source otherwise, and "not synchronised" with none. chrony
/// cannot tell a card that ts2phc keeps on GNSS from one that runs free,
/// so on the TimeHAT the card's clock starts `noselect`, and
/// `anyway-clock serve` lifts that only while GNSS is believed locked
/// (class 6). No `local` line: chrony never claims a stratum on its own.
pub fn chrony(s: &Settings, env: &LeapEnv) -> String {
    let serving = !s.ntp.serving().is_empty();
    let mut t = String::from(HEADER);
    if s.profile == Profile::TimeHat {
        t.push_str("\n# The system clock follows the card's clock, which ts2phc keeps on GNSS\n# time. The card's clock runs on TAI; `tai` makes chrony subtract the\n# TAI-UTC offset (from the leap seconds below).\n");
        if serving {
            t.push_str("# Serving NTP: noselect until `anyway-clock serve` sees GNSS locked; it\n# puts noselect back when the lock goes (chronyc selectopts GNSS).\n");
        }
        let _ = writeln!(
            t,
            "refclock PHC {} poll 0 dpoll -2 tai refid {GNSS_REFID} prefer{}",
            s.chrony.phc,
            if serving { " noselect" } else { "" }
        );
        t.push_str("\n# NTP: a cross-check, and the time before the first GNSS lock.\n");
    } else {
        t.push_str("\n# NTP keeps the system clock.\n");
    }
    for server in &s.chrony.servers {
        let kind = if server.contains("pool") {
            "pool"
        } else {
            "server"
        };
        let _ = writeln!(t, "{kind} {server} iburst");
    }
    if !s.chrony.nts_servers.is_empty() {
        t.push_str("# Authenticated (Network Time Security): these answers cannot be forged\n# on the path. Needs TCP 4460 out and a date near enough for the\n# servers' certificates to be in their validity.\n");
        for server in &s.chrony.nts_servers {
            let _ = writeln!(t, "server {server} iburst nts");
        }
        t.push_str("# Keeps the NTS cookies across a restart of chronyd.\n");
        t.push_str("ntsdumpdir /var/lib/chrony\n");
    }
    t.push('\n');
    match env.choose(s) {
        LeapChoice::List(p) => {
            let _ = writeln!(t, "leapseclist {p}");
        }
        LeapChoice::Zone(z) => {
            let _ = writeln!(t, "leapsectz {z}");
        }
        LeapChoice::Neither(z) => {
            let _ = writeln!(
                t,
                "# No leap seconds known when this was rendered: {} is missing, and chrony\n# {} read the list. Install tzdata and render again.\nleapsectz {z}",
                s.chrony.leapseclist,
                if env.chrony.is_some() { "cannot" } else { "may not" }
            );
        }
    }
    t.push_str("makestep 1 3\n");
    t.push_str("driftfile /var/lib/chrony/chrony.drift\n");
    t.push_str("# Copy the system time to the real-time clock every 11 minutes.\n");
    t.push_str("rtcsync\n");
    if serving {
        t.push_str("\n# NTP for these networks ([ntp] allow); the firewall opens UDP 123 to\n# the same list. No `local`: unsynchronised, clients are told so.\n");
        for a in s.ntp.serving() {
            let _ = writeln!(t, "allow {a}");
        }
        t.push_str("# Per client address: on average one answer per 8 s after a burst of 8\n# (an iburst start fits); past that, one request in 4 is still answered.\n");
        t.push_str("ratelimit interval 3 burst 8 leak 2\n");
    } else {
        t.push_str("\n# Not serving NTP: no `allow`, so chrony answers nobody. Set [ntp]\n# serve = true and allow in the settings to serve networks.\n");
    }
    t
}

/// ntp-allow.txt: the client networks served, one a line (none when not
/// serving). Provisioning fills the firewall's NTP sets from it.
pub fn ntp_allow(s: &Settings) -> String {
    let mut t = String::from(HEADER);
    t.push_str("# Networks allowed to ask this clock for NTP time (UDP 123), one a line.\n# None: not serving.\n");
    for a in s.ntp.serving() {
        let _ = writeln!(t, "{a}");
    }
    t
}

/// Every file for the profile, in order.
pub fn files(s: &Settings, env: &LeapEnv) -> Vec<File> {
    let mut out = vec![File {
        name: "ptp4l.conf",
        text: ptp4l(s),
    }];
    if let Some(text) = ts2phc(s) {
        out.push(File {
            name: "ts2phc.conf",
            text,
        });
    }
    out.push(File {
        name: "chrony.conf",
        text: chrony(s, env),
    });
    out.push(File {
        name: "ntp-allow.txt",
        text: ntp_allow(s),
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example(name: &str) -> Settings {
        let path = format!("{}/../../examples/{name}", env!("CARGO_MANIFEST_DIR"));
        Settings::load(std::path::Path::new(&path)).unwrap()
    }

    /// Compares with tests/golden/<dir>/<file>; `ANYWAY_CLOCK_BLESS=1`
    /// rewrites the golden files.
    fn golden(dir: &str, files: &[File]) {
        let base = format!("{}/tests/golden/{dir}", env!("CARGO_MANIFEST_DIR"));
        for f in files {
            let path = format!("{base}/{}", f.name);
            if std::env::var_os("ANYWAY_CLOCK_BLESS").is_some() {
                std::fs::create_dir_all(&base).unwrap();
                std::fs::write(&path, &f.text).unwrap();
            }
            let want = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{path}: {e} (ANYWAY_CLOCK_BLESS=1 writes it)"));
            assert_eq!(f.text, want, "{path} differs");
        }
    }

    #[test]
    fn a_gnss_clock_starts_last_in_rank() {
        // I3: ptp4l starts from this file after every reboot and restart,
        // before ts2phc has set the card's clock. 255 here; `serve` raises
        // it once GNSS has locked (or the wait is over).
        let t = ptp4l(&example("timehat.toml"));
        assert!(
            t.lines()
                .any(|l| l.split_whitespace().eq(["priority1", "255"])),
            "{t}"
        );
        let p = ptp4l(&example("plain-pi.toml"));
        assert!(
            p.lines()
                .any(|l| l.split_whitespace().eq(["priority1", "250"])),
            "{p}"
        );
    }

    #[test]
    fn nts_servers_are_rendered_with_the_nts_option() {
        let s = Settings::parse(
            "profile = \"plain-pi\"\ninterface = \"eth0\"\n[chrony]\nservers = [\"pool.ntp.org\"]\nnts_servers = [\"nts.example.net\"]\n",
        )
        .unwrap();
        let t = chrony(&s, &LeapEnv::MODERN);
        assert!(t.contains("\nserver nts.example.net iburst nts\n"), "{t}");
        assert!(t.contains("\npool pool.ntp.org iburst\n"), "{t}");
        assert!(t.contains("\nntsdumpdir /var/lib/chrony\n"), "{t}");
        // Without any, nothing about NTS is written.
        assert!(!chrony(&example("plain-pi.toml"), &LeapEnv::MODERN).contains(" nts"));
        assert!(!chrony(&example("plain-pi.toml"), &LeapEnv::MODERN).contains("ntsdumpdir"));
    }

    fn leap_lines(s: &Settings, env: &LeapEnv) -> Vec<String> {
        chrony(s, env)
            .lines()
            .filter(|l| l.starts_with("leapse"))
            .map(String::from)
            .collect()
    }

    #[test]
    fn the_leap_seconds_directive_follows_what_the_machine_has() {
        let s = example("timehat.toml");
        let env = |chrony, list_present, zone_present| LeapEnv {
            chrony,
            list_present,
            zone_present,
        };
        let list = ["leapseclist /usr/share/zoneinfo/leap-seconds.list"];
        let zone = ["leapsectz right/UTC"];
        // Debian 13: chrony 4.6, the list, no right/ zones.
        assert_eq!(leap_lines(&s, &env(Some((4, 6)), true, false)), list);
        assert_eq!(leap_lines(&s, &env(Some((4, 9)), true, true)), list);
        assert_eq!(leap_lines(&s, &env(Some((5, 0)), true, false)), list);
        // Before 4.6 the directive does not exist: the zone, if there is one.
        assert_eq!(leap_lines(&s, &env(Some((4, 5)), true, true)), zone);
        assert_eq!(leap_lines(&s, &env(Some((3, 5)), true, true)), zone);
        // 4.6 without the list: the zone, if there is one.
        assert_eq!(leap_lines(&s, &env(Some((4, 6)), false, true)), zone);
        // chrony not known: the zone when it exists, else the list.
        assert_eq!(leap_lines(&s, &env(None, true, true)), zone);
        assert_eq!(leap_lines(&s, &env(None, true, false)), list);
        // Nothing usable: leapsectz stays, with the reason beside it.
        for e in [
            env(Some((4, 5)), true, false),
            env(Some((4, 6)), false, false),
        ] {
            assert_eq!(leap_lines(&s, &e), zone);
            assert!(chrony(&s, &e).contains("No leap seconds known"));
            assert_eq!(e.choose(&s), LeapChoice::Neither("right/UTC".into()));
        }
        // The plain profile has no card clock but the same file.
        let p = example("plain-pi.toml");
        assert_eq!(leap_lines(&p, &env(Some((4, 6)), true, false)), list);
        // Settings that name them: a zone of the old file, a list of its own.
        let s = Settings::parse(
            "profile = \"plain-pi\"\ninterface = \"eth0\"\n[chrony]\nleapsectz = \"right/Etc/UTC\"\nleapseclist = \"/srv/l.list\"\n",
        )
        .unwrap();
        assert_eq!(
            leap_lines(&s, &env(Some((4, 6)), true, true)),
            ["leapseclist /srv/l.list"]
        );
        assert_eq!(
            leap_lines(&s, &env(Some((4, 4)), true, true)),
            ["leapsectz right/Etc/UTC"]
        );
    }

    #[test]
    fn chronyd_version_text() {
        let v = |t| chrony_version(t);
        assert_eq!(
            v("chronyd (chrony) version 4.6.1 (+CMDMON +NTP)"),
            Some((4, 6))
        );
        assert_eq!(v("chronyd (chrony) version 4.9 (+CMDMON)\n"), Some((4, 9)));
        assert_eq!(v("chronyd (chrony) version 3.5-pre1"), Some((3, 5)));
        assert_eq!(v("chronyd (chrony) version DEVELOPMENT"), None);
        assert_eq!(v(""), None);
    }

    #[test]
    fn every_packet_is_stamped_only_when_the_settings_say_so() {
        let says = |extra: &str| {
            let s = Settings::parse(&format!(
                "profile = \"plain-pi\"\ninterface = \"eth0\"\n{extra}"
            ))
            .unwrap();
            ptp4l(&s)
                .lines()
                .any(|l| l.split_whitespace().eq(["hwts_filter", "full"]))
        };
        assert!(says("[linuxptp]\nstamp_all = true\n"));
        assert!(!says("[linuxptp]\nstamp_all = false\n"));
        assert!(!says(""));
    }

    #[test]
    fn the_timehat_example_renders_its_golden_files() {
        let s = example("timehat.toml");
        let f = files(&s, &LeapEnv::MODERN);
        assert_eq!(
            f.iter().map(|f| f.name).collect::<Vec<_>>(),
            ["ptp4l.conf", "ts2phc.conf", "chrony.conf", "ntp-allow.txt"]
        );
        golden("timehat", &f);
    }

    #[test]
    fn a_late_time_message_has_250_ms_unless_the_card_stamps_both_edges() {
        let rendered = |extra: &str| {
            let s = Settings::parse(&format!(
                "profile = \"timehat\"\ninterface = \"eth1\"\n{extra}"
            ))
            .unwrap();
            ts2phc(&s)
                .unwrap()
                .lines()
                .find_map(|l| {
                    l.strip_prefix("ts2phc.pulsewidth")
                        .map(|v| v.trim().to_string())
                })
                .unwrap()
        };
        assert_eq!(rendered(""), "500000000");
        // The stock igc: the receiver's real width.
        assert_eq!(
            rendered("[gnss]\npulse_width_ns = 100000000\n"),
            "100000000"
        );
    }

    #[test]
    fn the_plain_pi_example_renders_its_golden_files() {
        let s = example("plain-pi.toml");
        let f = files(&s, &LeapEnv::MODERN);
        assert_eq!(
            f.iter().map(|f| f.name).collect::<Vec<_>>(),
            ["ptp4l.conf", "chrony.conf", "ntp-allow.txt"]
        );
        golden("plain-pi", &f);
    }

    #[test]
    fn the_media_values_and_honest_start() {
        let s = Settings::parse("profile = \"timehat\"\ninterface = \"eth1\"\n").unwrap();
        let p = ptp4l(&s);
        for line in [
            "domainNumber              0\n",
            "priority1                 255\n",
            "clockClass                248\n",
            "clockAccuracy             0xFE\n",
            "offsetScaledLogVariance   0xFFFF\n",
            "logAnnounceInterval       0\n",
            "logSyncInterval           -3\n",
            "logMinDelayReqInterval    -3\n",
            "announceReceiptTimeout    3\n",
            "delay_mechanism           E2E\n",
            "dscp_event                46\n",
            "free_running              1\n",
            "\n[eth1]\n",
        ] {
            assert!(p.contains(line), "missing {line:?} in\n{p}");
        }
        let c = chrony(&s, &LeapEnv::MODERN);
        assert!(c.contains("refclock PHC eth1 poll 0 dpoll -2 tai refid GNSS prefer\n"));
        assert!(c.contains("pool pool.ntp.org iburst\n"));
        assert!(!c.contains("\nallow "));
        assert!(c.contains("\nrtcsync\n"));
    }

    #[test]
    fn chrony_takes_a_phc_device_path() {
        // chrony before 4.7 opens the parameter as a file: an interface
        // name there stops chronyd.
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[chrony]\nphc = \"/dev/ptp-eth1\"\n",
        )
        .unwrap();
        assert!(chrony(&s, &LeapEnv::MODERN)
            .contains("refclock PHC /dev/ptp-eth1 poll 0 dpoll -2 tai refid GNSS prefer\n"));
        // ptp4l and ts2phc keep the interface name.
        assert!(ptp4l(&s).contains("\n[eth1]\n"));
    }

    const SERVE: &str = "[ntp]\nserve = true\nallow = [\"192.0.2.0/24\", \"2001:db8::/32\"]\n";

    fn lines(text: &str) -> Vec<&str> {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect()
    }

    #[test]
    fn a_timehat_serving_ntp_starts_with_gnss_unselectable() {
        let s = Settings::parse(&format!(
            "profile = \"timehat\"\ninterface = \"eth1\"\n{SERVE}"
        ))
        .unwrap();
        let c = chrony(&s, &LeapEnv::MODERN);
        // anyway-clock serve lifts noselect only while GNSS is locked:
        // chrony cannot tell a free-running card from a locked one.
        assert!(
            c.contains("refclock PHC eth1 poll 0 dpoll -2 tai refid GNSS prefer noselect\n"),
            "{c}"
        );
        assert!(c.contains("\nallow 192.0.2.0/24\nallow 2001:db8::/32\n"));
        assert!(c.contains("\nratelimit interval 3 burst 8 leak 2\n"));
        assert_eq!(lines(&ntp_allow(&s)), ["192.0.2.0/24", "2001:db8::/32"]);
    }

    #[test]
    fn a_plain_pi_serving_ntp_passes_on_its_own_stratum() {
        let s = Settings::parse(&format!(
            "profile = \"plain-pi\"\ninterface = \"eth0\"\n{SERVE}"
        ))
        .unwrap();
        let c = chrony(&s, &LeapEnv::MODERN);
        assert!(!c.contains("refclock"));
        assert!(c.contains("\nallow 192.0.2.0/24\n"));
        assert!(c.contains("\nratelimit interval 3 burst 8 leak 2\n"));
    }

    #[test]
    fn not_serving_answers_nobody_and_keeps_the_card_selectable() {
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[ntp]\nallow = [\"192.0.2.0/24\"]\n",
        )
        .unwrap();
        let c = chrony(&s, &LeapEnv::MODERN);
        assert!(!c.contains("noselect"));
        assert!(!lines(&c).iter().any(|l| l.starts_with("allow")));
        assert!(!c.contains("ratelimit"));
        assert!(lines(&ntp_allow(&s)).is_empty());
    }

    #[test]
    fn no_config_claims_a_stratum_of_its_own() {
        // `local` would let chrony answer at a stratum it set itself, with
        // no reference behind it.
        for profile in [
            "profile = \"timehat\"\ninterface = \"eth1\"\n",
            "profile = \"plain-pi\"\ninterface = \"eth0\"\n",
        ] {
            for extra in ["", SERVE] {
                let s = Settings::parse(&format!("{profile}{extra}")).unwrap();
                for l in lines(&chrony(&s, &LeapEnv::MODERN)) {
                    let word = l.split_whitespace().next().unwrap();
                    assert!(
                        !matches!(
                            word,
                            "local" | "orphan" | "manual" | "stratumweight" | "deny"
                        ),
                        "{l}"
                    );
                    assert!(!l.contains("stratum"), "{l}");
                }
            }
        }
    }

    #[test]
    fn a_stated_oscillator_gives_a_computed_variance() {
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[oscillator]\nadev = 1e-10\n",
        )
        .unwrap();
        assert_ne!(variance(&s), VARIANCE_UNKNOWN);
        assert!(ptp4l(&s).contains(&format!(
            "offsetScaledLogVariance   0x{:04X}\n",
            variance(&s)
        )));
    }
}
