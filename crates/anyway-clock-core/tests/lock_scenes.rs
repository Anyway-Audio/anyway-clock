// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The lock's rule (`lock.rs`) played pass by pass, as `serve` runs it:
//! what a clock announces while its receiver or its samples come and go.

use std::collections::BTreeSet;
use std::time::Duration;

use anyway_clock_core::pin::Role;
use anyway_clock_core::pmc::{parse, Snapshot};
use anyway_clock_core::sanity::Tracker;
use anyway_clock_core::settings::Settings;
use anyway_clock_core::status::{self, Readings};
use anyway_clock_core::ts2phc::{self, Recent};
use anyway_clock_core::{chrony, gpsd};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

/// (second, offset ns, servo state, frequency)
type Line = (u32, i64, u8, i64);

fn good(from: u32, to: u32) -> Vec<Line> {
    (from..to)
        .map(|t| (t, i64::from(t % 7) - 3, 2, -30 + i64::from(t % 5)))
        .collect()
}

/// A clock with ts2phc's lines and what goes wrong beside them.
#[derive(Default)]
struct Scene {
    lines: Vec<Line>,
    /// More of `[gnss]`.
    gnss: &'static str,
    /// The receiver is gpsd's, and without a fix in these seconds.
    receiver: bool,
    no_fix: BTreeSet<u32>,
    /// NTP and GNSS time half a second apart in these seconds.
    apart: BTreeSet<u32>,
    /// chrony has no source at all in these seconds.
    no_sources: BTreeSet<u32>,
}

impl Scene {
    fn of(lines: Vec<Line>) -> Scene {
        Scene {
            lines,
            ..Scene::default()
        }
    }

    /// Every change of the class, with its second, for passes every
    /// `step` seconds.
    fn play(&self, from: u32, to: u32, step: usize) -> Vec<(u32, u8)> {
        let settings = Settings::parse(&format!(
            "profile = \"timehat\"\ninterface = \"eth1\"\ndomain = 110\n[gnss]\n{}",
            self.gnss
        ))
        .unwrap();
        let mut tracker = Tracker::default();
        let mut last_lock: Option<f64> = None;
        let mut out: Vec<(u32, u8)> = Vec::new();
        for second in (from..to).step_by(step) {
            let now = f64::from(second) + 0.6;
            let seen: Vec<String> = self
                .lines
                .iter()
                .filter(|l| l.0 <= second)
                .map(|(t, offset, state, freq)| {
                    format!(
                        "[ {t}.100] clock ts2phc[6]: /dev/ptp1 offset {offset} s{state} freq {freq}\n"
                    )
                })
                .collect();
            let text = seen[seen.len().saturating_sub(512)..].concat();
            let mut sources = chrony::parse_sources(&fixture("chronyc-sources.csv")).unwrap();
            if self.apart.contains(&second) {
                for s in sources.iter_mut().filter(|s| !s.is_refclock()) {
                    s.offset_s += 0.5;
                }
            }
            if self.no_sources.contains(&second) {
                sources.clear();
            }
            let readings = Readings {
                pmc: Snapshot::from_reply(&parse(&fixture("pmc-leading.txt"))),
                ts2phc: Some(ts2phc::from_journal(&text, now, Duration::from_secs(20))),
                ts2phc_recent: Recent::from_journal(&text, now, 100),
                gpsd: Ok(gpsd::parse(&fixture(
                    match (self.receiver, self.no_fix.contains(&second)) {
                        (false, _) => "gpsd-no-device.jsonl",
                        (true, false) => "gpsd-3d-fix.jsonl",
                        (true, true) => "gpsd-no-fix.jsonl",
                    },
                ))),
                chrony: Ok(chrony::parse_tracking(&fixture("chronyc-tracking-phc.csv")).unwrap()),
                chrony_sources: Ok(sources),
                chrony_leap: None,
                igc_patched: None,
                leaps: None,
                leaps_refused: None,
                unix_now: 1_798_761_600,
                ntp: None,
                uptime: None,
            };
            let report = status::assess_with(
                &settings,
                readings,
                Role::Auto,
                last_lock.map(|l| Duration::from_secs_f64(now - l)),
                &mut tracker,
                Duration::from_secs(second.into()),
            );
            if report.believed {
                last_lock = Some(now - 0.5);
            }
            let class = report.honest.quality.class;
            if out.last().map(|(_, c)| *c) != Some(class) {
                out.push((second, class));
            }
        }
        out
    }
}

/// 6, then `down`, then 6 again no sooner than two minutes after `bad`, the
/// last bad second.
fn once(changes: &[(u32, u8)], down: u8, bad: u32) {
    let classes: Vec<u8> = changes.iter().map(|(_, c)| *c).collect();
    assert_eq!(classes, [6, down, 6], "{changes:?}");
    let back = changes[2].0;
    assert!((bad + 120..=bad + 131).contains(&back), "{changes:?}");
}

#[test]
fn samples_out_of_the_limit_start_the_wait_anew() {
    // One in ten, for two minutes.
    for (offset, down) in [(120, 7), (700, 187)] {
        let mut lines = good(1000, 1700);
        for l in &mut lines {
            if (1300..1420).contains(&l.0) && l.0 % 10 == 0 {
                l.1 = offset;
            }
        }
        once(&Scene::of(lines).play(1000, 1700, 1), down, 1410);
    }
    // One second a whole second wrong.
    let mut lines = good(1000, 1700);
    lines[400].1 = 1_000_000_000;
    once(&Scene::of(lines).play(1000, 1700, 1), 187, 1400);
}

#[test]
fn a_servo_that_stepped_is_not_back_with_its_next_sample() {
    let mut lines = good(1000, 1700);
    lines[400] = (1400, 900_000, 0, 0);
    lines[401] = (1401, 900_000, 1, 0);
    once(&Scene::of(lines).play(1000, 1700, 1), 187, 1401);
}

#[test]
fn a_fix_that_comes_back_or_comes_and_goes_starts_the_wait_anew() {
    let mut s = Scene::of(good(1000, 1900));
    s.receiver = true;
    // By the fix alone, without the satellite alarm that comes with it.
    s.gnss = "sanity = false\n";
    // Five minutes without one, the pulse running on.
    s.no_fix = (1300..1600).collect();
    once(&s.play(1000, 1900, 1), 187, 1599);
    // Five seconds in ten.
    s.no_fix = (1300..1400).filter(|t| t % 10 < 5).collect();
    once(&s.play(1000, 1900, 1), 187, 1394);
}

#[test]
fn a_doubt_starts_the_wait_anew() {
    let mut s = Scene::of(good(1000, 1900));
    s.apart = (1300..1310).collect();
    // The alarm is held for 60 s after its last second.
    once(&s.play(1000, 1900, 1), 187, 1368);
}

#[test]
fn a_gap_between_two_passes_is_a_gap() {
    let mut lines = good(1000, 1400);
    lines.extend(good(1407, 1900));
    let s = Scene::of(lines);
    for (from, step) in [(1000, 1), (1000, 10), (1003, 10), (1006, 10)] {
        once(&s.play(from, 1900, step), 7, 1406);
    }
    // Forty seconds, passes every 60: out of specification meanwhile.
    let mut lines = good(1000, 1305);
    lines.extend(good(1345, 1900));
    let changes = Scene::of(lines).play(1000, 1900, 60);
    let classes: Vec<u8> = changes.iter().map(|(_, c)| *c).collect();
    assert_eq!(classes, [6, 187, 6], "{changes:?}");
}

#[test]
fn passes_further_apart_than_a_steady_lock_needs_do_not_leave_class_6() {
    for step in [1, 10, 60] {
        let changes = Scene::of(good(1000, 3000)).play(1000, 3000, step);
        assert_eq!(changes, [(1000, 6)], "passes every {step} s");
    }
}

#[test]
fn no_check_for_some_seconds_does_not_forget_the_lock() {
    // The fail-safe has chrony drop its measurements when class 6 goes;
    // with NTP as the only check none runs until the servers answer.
    let mut lines = good(1000, 1400);
    lines.extend(good(1405, 1900));
    let mut s = Scene::of(lines);
    s.no_sources = (1404..1412).collect();
    // Not required: nothing to see.
    once(&s.play(1000, 1900, 1), 7, 1404);
    s.gnss = "require_sanity_check = true\n";
    let changes = s.play(1000, 1900, 1);
    let classes: Vec<u8> = changes.iter().map(|(_, c)| *c).collect();
    assert_eq!(classes, [6, 7, 187, 7, 6], "{changes:?}");
    assert!(changes[4].0 >= 1525, "{changes:?}");
}
