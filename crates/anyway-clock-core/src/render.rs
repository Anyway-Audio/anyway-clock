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
    kv("priority1", s.priority1.to_string());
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

/// chrony.conf
pub fn chrony(s: &Settings) -> String {
    let mut t = String::from(HEADER);
    if s.profile == Profile::TimeHat {
        t.push_str("\n# The system clock follows the card's clock, which ts2phc keeps on GNSS\n# time. The card's clock runs on TAI; `tai` makes chrony subtract the\n# TAI-UTC offset (from leapsectz).\n");
        let _ = writeln!(
            t,
            "refclock PHC {} poll 0 dpoll -2 tai prefer",
            s.chrony.phc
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
    t.push('\n');
    let _ = writeln!(t, "leapsectz {}", s.chrony.leapsectz);
    t.push_str("makestep 1 3\n");
    t.push_str("driftfile /var/lib/chrony/chrony.drift\n");
    t.push_str("# Copy the system time to the real-time clock every 11 minutes.\n");
    t.push_str("rtcsync\n");
    if s.chrony.allow.is_empty() {
        t.push_str("\n# No `allow`: this clock answers NTP for nobody. List networks in the\n# settings file's [chrony] allow to serve them.\n");
    } else {
        t.push_str("\n# Networks that may ask this clock for NTP time.\n");
        for a in &s.chrony.allow {
            let _ = writeln!(t, "allow {a}");
        }
    }
    t
}

/// Every file for the profile, in order.
pub fn files(s: &Settings) -> Vec<File> {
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
        text: chrony(s),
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
    fn the_timehat_example_renders_its_golden_files() {
        let s = example("timehat.toml");
        let f = files(&s);
        assert_eq!(
            f.iter().map(|f| f.name).collect::<Vec<_>>(),
            ["ptp4l.conf", "ts2phc.conf", "chrony.conf"]
        );
        golden("timehat", &f);
    }

    #[test]
    fn the_plain_pi_example_renders_its_golden_files() {
        let s = example("plain-pi.toml");
        let f = files(&s);
        assert_eq!(
            f.iter().map(|f| f.name).collect::<Vec<_>>(),
            ["ptp4l.conf", "chrony.conf"]
        );
        golden("plain-pi", &f);
    }

    #[test]
    fn the_media_values_and_honest_start() {
        let s = Settings::parse("profile = \"timehat\"\ninterface = \"eth1\"\n").unwrap();
        let p = ptp4l(&s);
        for line in [
            "domainNumber              0\n",
            "priority1                 128\n",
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
        let c = chrony(&s);
        assert!(c.contains("refclock PHC eth1 poll 0 dpoll -2 tai prefer\n"));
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
        assert!(chrony(&s).contains("refclock PHC /dev/ptp-eth1 poll 0 dpoll -2 tai prefer\n"));
        // ptp4l and ts2phc keep the interface name.
        assert!(ptp4l(&s).contains("\n[eth1]\n"));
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
