// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The Prometheus text (format 0.0.4) of one assessment, written by hand:
//! no library on either side.
//!
//! Conventions as in Anyway Route's docs/metrics.md: a value not known is
//! left out, not written as 0; labels are fixed sets, never free text; no
//! clock identity (often made from a network card's hardware address)
//! unless asked for.

use std::fmt::Write;

use crate::pin::{Action, Role};
use crate::pmc::PortState;
use crate::quality::{Gnss, State};
use crate::settings::Settings;
use crate::status::{Level, Report};

/// The Content-Type of the text.
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// What the program adds to an assessment.
#[derive(Debug, Clone)]
pub struct Context<'a> {
    /// The program's version.
    pub version: &'a str,
    /// Seconds since it started (monotonic).
    pub uptime_s: f64,
    /// When it started, Unix seconds.
    pub start_time_s: u64,
    /// Changes of priority1 it has made.
    pub priority1_changes: u64,
    /// Failed pmc SETs.
    pub set_failures: u64,
    /// Add `anyway_clock_leader_info{leader}`.
    pub identities: bool,
    /// SM TLV messages sent and failed, when the settings ask for them.
    pub sm_tlv: Option<(u64, u64)>,
    /// Whether the honest quality is withheld (class 248 announced)
    /// because the fail-safe guard is not there; None: not looked at.
    pub withheld: Option<bool>,
}

struct Out(String);

impl Out {
    fn head(&mut self, name: &str, kind: &str, help: &str) {
        let _ = writeln!(self.0, "# HELP anyway_clock_{name} {help}");
        let _ = writeln!(self.0, "# TYPE anyway_clock_{name} {kind}");
    }
    fn one(&mut self, name: &str, kind: &str, help: &str, value: f64) {
        self.head(name, kind, help);
        let _ = writeln!(self.0, "anyway_clock_{name} {}", num(value));
    }
    fn opt(&mut self, name: &str, kind: &str, help: &str, value: Option<f64>) {
        if let Some(v) = value {
            self.one(name, kind, help, v);
        }
    }
    fn labelled(&mut self, name: &str, label: &str, values: &[(&str, f64)], help: &str) {
        self.head(name, "gauge", help);
        for (l, v) in values {
            let _ = writeln!(self.0, "anyway_clock_{name}{{{label}=\"{l}\"}} {}", num(*v));
        }
    }
}

fn num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v:e}")
    }
}

fn b(v: bool) -> f64 {
    if v {
        1.0
    } else {
        0.0
    }
}

/// The metrics text.
pub fn format(settings: &Settings, r: &Report, cx: &Context) -> String {
    let mut o = Out(String::new());
    o.head("info", "gauge", "Always 1; label version.");
    let _ = writeln!(o.0, "anyway_clock_info{{version=\"{}\"}} 1", cx.version);
    o.one(
        "uptime_seconds",
        "gauge",
        "Seconds since the program started.",
        cx.uptime_s.floor(),
    );
    o.one(
        "start_time_seconds",
        "gauge",
        "When the program started, Unix seconds.",
        cx.start_time_s as f64,
    );
    o.one(
        "domain",
        "gauge",
        "The PTP domain in the settings.",
        f64::from(settings.domain),
    );

    // Sources.
    let pmc_up = r.readings.pmc.port.is_ok() && r.readings.pmc.default.is_ok();
    let mut sources = vec![
        ("ptp4l", b(pmc_up)),
        ("chrony", b(r.readings.chrony.is_ok())),
        ("gpsd", b(r.readings.gpsd.is_ok())),
    ];
    if let Some(t) = &r.readings.ts2phc {
        sources.push(("ts2phc_journal", b(t.is_ok())));
    }
    o.labelled(
        "source_up",
        "source",
        &sources,
        "1 when the source could be read on the last pass.",
    );

    // ptp4l.
    let pmc = &r.readings.pmc;
    if let Ok(port) = &pmc.port {
        let states: Vec<(&str, f64)> = PortState::ALL
            .iter()
            .map(|s| (s.label(), b(*s == port.state)))
            .collect();
        o.labelled(
            "port_state",
            "state",
            &states,
            "1 for the PTP port's state now.",
        );
    }
    if let Some(leading) = pmc.leading() {
        o.one(
            "leading",
            "gauge",
            "1 when this clock is the grandmaster.",
            b(leading),
        );
    }
    if let Ok(d) = &pmc.default {
        o.one(
            "priority1",
            "gauge",
            "priority1 announced now.",
            f64::from(d.priority1),
        );
        o.one(
            "priority2",
            "gauge",
            "priority2 announced now.",
            f64::from(d.priority2),
        );
        o.one(
            "clock_class",
            "gauge",
            "clockClass announced now.",
            f64::from(d.quality.class),
        );
        o.one(
            "clock_accuracy",
            "gauge",
            "clockAccuracy announced now (IEEE 1588-2019 Table 5 code; 254 unknown).",
            f64::from(d.quality.accuracy),
        );
        o.one(
            "offset_scaled_log_variance",
            "gauge",
            "offsetScaledLogVariance announced now (65535 not computed).",
            f64::from(d.quality.variance),
        );
    }
    if let (Ok(p), Some(false)) = (&pmc.parent, pmc.leading()) {
        o.one(
            "leader_priority1",
            "gauge",
            "The followed leader's priority1.",
            f64::from(p.gm_priority1),
        );
        o.one(
            "leader_clock_class",
            "gauge",
            "The followed leader's clockClass.",
            f64::from(p.gm_quality.class),
        );
        o.one(
            "leader_clock_accuracy",
            "gauge",
            "The followed leader's clockAccuracy.",
            f64::from(p.gm_quality.accuracy),
        );
        o.one(
            "leader_offset_scaled_log_variance",
            "gauge",
            "The followed leader's offsetScaledLogVariance.",
            f64::from(p.gm_quality.variance),
        );
        if cx.identities {
            o.head(
                "leader_info",
                "gauge",
                "Always 1; label leader (its clock identity).",
            );
            let _ = writeln!(
                o.0,
                "anyway_clock_leader_info{{leader=\"{}\"}} 1",
                p.gm_identity
                    .chars()
                    .filter(|c| c.is_ascii_hexdigit() || *c == '.')
                    .collect::<String>()
            );
        }
    }
    if let (Ok(t), Some(false)) = (&pmc.time, pmc.leading()) {
        if t.gm_present {
            o.one(
                "offset_seconds",
                "gauge",
                "This clock less the leader's (ptp4l's TIME_STATUS_NP offset); only when following.",
                t.leader_offset_ns as f64 / 1e9,
            );
        }
    }

    // Honest quality.
    let h = r.honest.quality;
    let states: Vec<(&str, f64)> = State::LABELS
        .iter()
        .map(|l| (*l, b(*l == r.state.label())))
        .collect();
    o.labelled(
        "quality_state",
        "state",
        &states,
        "1 for the clock's state now: locked to GNSS, holdover, out of holdover specification (degraded), GNSS doubted by a sanity alarm, or free running.",
    );
    o.one(
        "honest_clock_class",
        "gauge",
        "The clockClass this clock can show.",
        f64::from(h.class),
    );
    o.one(
        "honest_clock_accuracy",
        "gauge",
        "The clockAccuracy this clock can show.",
        f64::from(h.accuracy),
    );
    o.one(
        "honest_offset_scaled_log_variance",
        "gauge",
        "The offsetScaledLogVariance this clock can show.",
        f64::from(h.variance),
    );
    if let Some(a) = r.announced() {
        o.one(
            "quality_honest",
            "gauge",
            "1 when the announced quality is the one this clock can show.",
            b(a == h),
        );
    }
    if let Some(d) = r.state.since_lock() {
        o.one(
            "holdover_seconds",
            "gauge",
            "Seconds since GNSS was last believed locked; only in holdover, degraded or doubted.",
            d.as_secs() as f64,
        );
    }

    // GNSS.
    match r.gnss {
        Gnss::Absent => {}
        Gnss::Unknown => {}
        g => o.one(
            "gnss_locked",
            "gauge",
            "1 when ts2phc's servo is locked within the lock limit.",
            b(matches!(g, Gnss::Locked { .. })),
        ),
    }
    if let Some(m) = &r.readings.ts2phc_recent {
        o.one(
            "gnss_seconds_used",
            "gauge",
            "Seconds of the last minute in which ts2phc used a pulse.",
            f64::from(m.used),
        );
        o.one(
            "gnss_seconds_counted",
            "gauge",
            "Seconds that figure is out of: 60, or fewer just after ts2phc's first sample.",
            f64::from(m.of),
        );
    }
    if !r.sanity.checks.is_empty() {
        let alarms: Vec<(&str, f64)> = r
            .sanity
            .checks
            .iter()
            .map(|(c, s)| (c.label(), b(s.alarm())))
            .collect();
        o.labelled(
            "gnss_sanity_alarm",
            "check",
            &alarms,
            "1 while a GNSS sanity alarm holds (class 6 is then withheld): position, satellites, ntp.",
        );
        let checked: Vec<(&str, f64)> = r
            .sanity
            .checks
            .iter()
            .map(|(c, s)| {
                (
                    c.label(),
                    b(!matches!(s, crate::sanity::Seen::NotChecked(_))),
                )
            })
            .collect();
        o.labelled(
            "gnss_sanity_checked",
            "check",
            &checked,
            "1 when the check could run on the last pass.",
        );
        o.opt(
            "gnss_position_error_meters",
            "gauge",
            "The fix's distance from the surveyed position.",
            r.sanity.position_error_m,
        );
        o.opt(
            "gnss_ntp_offset_seconds",
            "gauge",
            "NTP time less GNSS time: chrony's median NTP source offset less its PHC reference clock's.",
            r.sanity.ntp_offset_s,
        );
    }
    if let Some(Ok(Some(s))) = &r.readings.ts2phc {
        o.one(
            "gnss_offset_seconds",
            "gauge",
            "ts2phc's last servo offset: the card's clock less the GNSS pulse.",
            s.offset_ns as f64 / 1e9,
        );
    }
    if let Ok(g) = &r.readings.gpsd {
        if g.devices.unwrap_or(0) > 0 {
            o.opt(
                "gnss_fix_mode",
                "gauge",
                "gpsd's fix mode: 1 none, 2 2D, 3 3D.",
                g.mode.map(f64::from),
            );
            o.opt(
                "gnss_satellites_used",
                "gauge",
                "Satellites gpsd uses in the fix.",
                g.satellites_used.map(f64::from),
            );
        }
    }

    // The system clock.
    if let Ok(t) = &r.readings.chrony {
        o.one(
            "system_clock_synchronised",
            "gauge",
            "1 when chrony is synchronised.",
            b(t.synchronised()),
        );
        if t.synchronised() {
            o.one(
                "system_clock_offset_seconds",
                "gauge",
                "The system clock less its reference (chrony).",
                t.system_offset_s(),
            );
            o.one(
                "system_clock_rms_offset_seconds",
                "gauge",
                "RMS of chrony's recent offsets.",
                t.rms_offset_s,
            );
            o.one(
                "system_clock_stratum",
                "gauge",
                "chrony's stratum.",
                f64::from(t.stratum),
            );
        }
    }

    // Role.
    let roles: Vec<(&str, f64)> = Role::ALL
        .iter()
        .map(|x| (x.name(), b(*x == r.role)))
        .collect();
    o.labelled(
        "role",
        "role",
        &roles,
        "1 for the role kept: auto, primary or backup.",
    );
    if let Some(a) = &r.action {
        o.one(
            "role_applied",
            "gauge",
            "1 when priority1 in force is the role's.",
            b(matches!(a, Action::Keep)),
        );
    }
    o.one(
        "priority1_changes_total",
        "counter",
        "priority1 changes this program made.",
        cx.priority1_changes as f64,
    );
    o.one(
        "set_failures_total",
        "counter",
        "pmc SETs that failed.",
        cx.set_failures as f64,
    );
    if let Some(withheld) = cx.withheld {
        o.one(
            "failsafe_withheld",
            "gauge",
            "1 while the quality is withheld (class 248 announced) because the fail-safe guard is missing or cannot be asked; the reason is in the journal and in status.",
            if withheld { 1.0 } else { 0.0 },
        );
    }
    if let Some((sent, failed)) = cx.sm_tlv {
        o.one(
            "sm_tlv_sent_total",
            "counter",
            "ST 2059-2 SM TLV management messages sent.",
            sent as f64,
        );
        o.one(
            "sm_tlv_failures_total",
            "counter",
            "ST 2059-2 SM TLV messages that could not be sent.",
            failed as f64,
        );
    }
    o.one(
        "healthy",
        "gauge",
        "1 when no check fails (as `anyway-clock status` exits 0 or 1).",
        b(r.level() < Level::Fail),
    );
    o.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pmc::{parse, Snapshot};
    use crate::status::{assess, Readings};
    use crate::{chrony, gpsd, ts2phc};

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn cx(identities: bool) -> Context<'static> {
        Context {
            version: "0.1.0-alpha.1",
            uptime_s: 12.7,
            start_time_s: 1_797_729_000,
            priority1_changes: 1,
            set_failures: 0,
            identities,
            sm_tlv: None,
            withheld: None,
        }
    }

    fn report(pmc: &str) -> (Settings, crate::status::Report) {
        let s = Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\n[gnss.survey]\nlat = 0.5\nlon = -30.25\nalt_m = 12.5\n",
        )
        .unwrap();
        let rd = Readings {
            pmc: Snapshot::from_reply(&parse(&fixture(pmc))),
            ts2phc: Some(Ok(ts2phc::last_sample(&fixture("ts2phc-journal.txt")))),
            gpsd: Ok(gpsd::parse(&fixture("gpsd-3d-fix.jsonl"))),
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
        };
        let r = assess(&s, rd, Role::Primary, None);
        (s, r)
    }

    /// Every sample line: a name, optional labels, one value.
    fn well_formed(text: &str) {
        for line in text.lines() {
            if line.starts_with('#') {
                assert!(
                    line.starts_with("# HELP anyway_clock_")
                        || line.starts_with("# TYPE anyway_clock_"),
                    "{line}"
                );
                continue;
            }
            let (name, value) = line.rsplit_once(' ').unwrap();
            assert!(name.starts_with("anyway_clock_"), "{line}");
            assert!(value.parse::<f64>().is_ok(), "{line}");
        }
    }

    #[test]
    fn following_figures_and_no_identity_by_default() {
        let (s, r) = report("pmc-following.txt");
        let t = format(&s, &r, &cx(false));
        well_formed(&t);
        for want in [
            "anyway_clock_info{version=\"0.1.0-alpha.1\"} 1\n",
            "anyway_clock_uptime_seconds 12\n",
            "anyway_clock_port_state{state=\"follower\"} 1\n",
            "anyway_clock_port_state{state=\"leader\"} 0\n",
            "anyway_clock_leading 0\n",
            "anyway_clock_leader_priority1 249\n",
            "anyway_clock_offset_seconds 4.2e-8\n",
            "anyway_clock_quality_state{state=\"locked\"} 1\n",
            "anyway_clock_honest_clock_class 6\n",
            "anyway_clock_quality_honest 0\n",
            "anyway_clock_gnss_locked 1\n",
            "anyway_clock_gnss_offset_seconds 3e-9\n",
            "anyway_clock_gnss_satellites_used 14\n",
            "anyway_clock_system_clock_stratum 1\n",
            "anyway_clock_role{role=\"primary\"} 1\n",
            "anyway_clock_role_applied 0\n",
            "anyway_clock_source_up{source=\"ts2phc_journal\"} 1\n",
            "anyway_clock_healthy 1\n",
            "anyway_clock_quality_state{state=\"degraded\"} 0\n",
            "anyway_clock_quality_state{state=\"doubted\"} 0\n",
            "anyway_clock_gnss_sanity_alarm{check=\"position\"} 0\n",
            "anyway_clock_gnss_sanity_alarm{check=\"satellites\"} 0\n",
            "anyway_clock_gnss_sanity_alarm{check=\"ntp\"} 0\n",
            "anyway_clock_gnss_sanity_checked{check=\"ntp\"} 1\n",
            "anyway_clock_gnss_position_error_meters 0\n",
            "anyway_clock_gnss_ntp_offset_seconds -1.8412185e-3\n",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
        assert!(!t.contains("leader_info"));
        assert!(!t.contains("fffe"));
        let t = format(&s, &r, &cx(true));
        assert!(t.contains("anyway_clock_leader_info{leader=\"001dc1.fffe.000003\"} 1\n"));
    }

    #[test]
    fn the_seconds_ts2phc_used() {
        let (s, mut r) = report("pmc-leading.txt");
        assert!(!format(&s, &r, &cx(false)).contains("gnss_seconds"));
        r.readings.ts2phc_recent = Some(ts2phc::Recent {
            used: 38,
            of: 60,
            ..Default::default()
        });
        let t = format(&s, &r, &cx(false));
        well_formed(&t);
        assert!(t.contains("anyway_clock_gnss_seconds_used 38\n"), "{t}");
        assert!(t.contains("anyway_clock_gnss_seconds_counted 60\n"));
    }

    #[test]
    fn a_leading_clock_has_no_leader_or_offset_series() {
        let (s, r) = report("pmc-leading.txt");
        let t = format(&s, &r, &cx(false));
        well_formed(&t);
        assert!(t.contains("anyway_clock_leading 1\n"));
        assert!(!t.contains("anyway_clock_leader_priority1"));
        assert!(!t.contains("anyway_clock_offset_seconds"));
    }

    #[test]
    fn unknown_values_are_left_out() {
        let (s, mut r) = report("pmc-no-answer.txt");
        r.readings.chrony = Err("no chronyc".into());
        let t = format(&s, &r, &cx(false));
        well_formed(&t);
        assert!(t.contains("anyway_clock_source_up{source=\"ptp4l\"} 0\n"));
        assert!(!t.contains("anyway_clock_priority1 "));
        assert!(!t.contains("anyway_clock_port_state"));
        assert!(!t.contains("anyway_clock_system_clock"));
        assert!(!t.contains("anyway_clock_role_applied"));
        assert!(t.contains("anyway_clock_healthy 0\n"));
    }
}
