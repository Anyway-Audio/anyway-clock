// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! ts2phc's servo, read from its log lines in the journal.
//!
//! ts2phc steers the network card's clock (PHC) to the GNSS receiver's
//! pulse per second. It has no management socket, so its state comes from
//! its log: one line a second of the form
//! `<clock> offset <ns> s<state> freq <ppb>` (linuxptp 4.x). State `s2` is
//! the servo locked; `s0` and `s1` are unlocked and stepping. No sample in
//! the window means no pulse is arriving (or ts2phc is down).

use std::time::Duration;

use crate::run::Command;

/// One servo sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// The PHC less the pulse, nanoseconds.
    pub offset_ns: i64,
    /// The servo state: 0 unlocked, 1 stepped (jump), 2 locked, 3 locked
    /// stable (linuxptp's SERVO_* order).
    pub state: u8,
    /// ts2phc says `holdover`: no pulse, the clock coasting (its own
    /// holdover option). Not a lock.
    pub holdover: bool,
    /// How old the sample is, milliseconds (0 when read from a bare line).
    pub age_ms: u64,
}

impl Sample {
    /// True when the servo reports a lock (s2 or s3) and is not coasting.
    pub fn locked(&self) -> bool {
        !self.holdover && self.state >= 2
    }
}

/// Reads one log line; None when it is not a servo sample.
pub fn parse_line(line: &str) -> Option<Sample> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let i = words.iter().position(|w| *w == "offset")?;
    let offset_ns = words.get(i + 1)?.parse::<i64>().ok()?;
    let state = words.get(i + 2)?.strip_prefix('s')?.parse::<u8>().ok()?;
    if state > 3 || words.get(i + 3) != Some(&"freq") {
        return None;
    }
    // `... freq <ppb> holdover` (linuxptp's ts2phc.c prints the word after
    // the frequency).
    let holdover = words.get(i + 5) == Some(&"holdover");
    Some(Sample {
        offset_ns,
        state,
        holdover,
        age_ms: 0,
    })
}

/// The last servo sample in `text`.
pub fn last_sample(text: &str) -> Option<Sample> {
    text.lines().rev().find_map(parse_line)
}

/// Splits a journal line in `-o short-monotonic` form,
/// `[<seconds since boot>] <host> <tag>: <message>`, into its stamp and
/// the rest. None when the line does not start that way.
pub fn split_stamp(line: &str) -> Option<(f64, &str)> {
    let (stamp, rest) = line.strip_prefix('[')?.split_once(']')?;
    let t: f64 = stamp.trim().parse().ok()?;
    (t.is_finite() && t >= 0.0).then_some((t, rest.trim_start()))
}

/// Reads journal lines in `-o short-monotonic` form and returns the last
/// servo sample no older than `window` before `now`, both in seconds
/// since boot.
///
/// The age of a sample is `now` less its stamp. Neither moves when the
/// system clock is stepped, so a step back cannot make an old sample look
/// fresh (with wall-clock stamps the last "s2" line would be fresh again
/// for the size of the step, and once more when the clock reached its
/// stamp). A sample stamped after `now` is not of this boot's past: it is
/// refused.
///
/// - `Err`: not one line could be read. ts2phc has not logged in this
///   boot, or (the usual case for a normal user) the journal is not
///   readable: reading another unit's journal needs root or the
///   systemd-journal group, and journalctl says nothing when it cannot.
/// - `Ok(None)`: lines were read, but no sample in the window: no pulse is
///   arriving, or ts2phc stopped.
pub fn from_journal(text: &str, now: f64, window: Duration) -> Result<Option<Sample>, String> {
    let mut readable = false;
    let mut last = None;
    for line in text.lines() {
        let Some((t, rest)) = split_stamp(line) else {
            continue;
        };
        readable = true;
        let age = now - t;
        if (0.0..=window.as_secs_f64()).contains(&age) {
            if let Some(mut s) = parse_line(rest) {
                s.age_ms = (age * 1000.0) as u64;
                last = Some(s);
            }
        }
    }
    if readable {
        Ok(last)
    } else {
        Err(
            "nothing readable in ts2phc's journal: not started in this boot, or no permission"
                .into(),
        )
    }
}

/// How far back [`Recent`] counts seconds and measures the drift.
pub const MINUTE: Duration = Duration::from_secs(60);

/// The fewest samples of the minute that the drift is measured from.
const COAST_SAMPLES: usize = 20;

/// ts2phc's last minutes, from the same journal lines as the last sample.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Recent {
    /// The seconds of [`MINUTE`] in which ts2phc used a pulse (it logs
    /// one servo line for each, and nothing for a second it drops).
    pub used: u32,
    /// The seconds counted: 60, or fewer when ts2phc's first sample is
    /// younger than that.
    pub of: u32,
    /// The age of the last good sample: servo locked, offset within the
    /// lock limit.
    pub last_good: Option<Duration>,
    /// For how long, up to that sample, there has been a good one at
    /// least every 3 s and none that was not good, as far back as the
    /// lines go. Zero when the last sample is not good.
    pub unbroken: Duration,
    /// When this was read, seconds since boot (the journal's clock).
    pub read_at: Duration,
    /// How the card's clock runs on without a pulse. None with fewer
    /// than 20 locked samples in the minute up to the last one.
    pub coast: Option<Coast>,
}

/// How the card's clock runs on after its last locked sample with nothing
/// steering it, as the servo itself shows it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coast {
    /// The size of that sample's offset, nanoseconds.
    pub offset_ns: u64,
    /// Its age.
    pub age: Duration,
    /// How fast the clock can drift from there, parts per billion: how
    /// far the last correction is from the mean one of the minute before,
    /// plus one standard deviation of them.
    pub ppb: f64,
}

impl Coast {
    /// The phase error, nanoseconds, the clock can have `age` after the
    /// sample: its offset, or the lock limit when that is more, plus the
    /// drift.
    pub fn budget_ns(&self, lock_limit_ns: u64, age: Duration) -> f64 {
        self.offset_ns.max(lock_limit_ns) as f64 + self.ppb * age.as_secs_f64()
    }
}

impl Recent {
    /// The seconds in which ts2phc used no pulse.
    pub fn missed(&self) -> u32 {
        self.of.saturating_sub(self.used)
    }

    /// Reads journal lines in `-o short-monotonic` form at `now` (seconds
    /// since boot). None when there is no servo sample in them.
    pub fn from_journal(text: &str, now: f64, lock_limit_ns: u64) -> Option<Recent> {
        // (age, sample, frequency), oldest first. Samples stamped after
        // `now` are refused, as in `from_journal`.
        let samples: Vec<(f64, Sample, f64)> = text
            .lines()
            .filter_map(|l| {
                let (t, rest) = split_stamp(l)?;
                let s = parse_line(rest)?;
                (now >= t && !s.holdover).then(|| (now - t, s, frequency(rest).unwrap_or(0.0)))
            })
            .collect();
        let minute = MINUTE.as_secs_f64();
        let oldest = samples.first()?.0;
        let of = (oldest.floor() + 1.0).min(minute) as u32;
        let used = samples.iter().filter(|(a, ..)| *a < minute).count() as u32;

        // Whole seconds apart, give or take the journal's stamps.
        let most = crate::lock::FRESH.as_secs_f64() + 0.5;
        let mut run: Option<(f64, f64)> = None;
        let mut last_good = None;
        for (age, s, _) in &samples {
            let good = s.locked() && s.offset_ns.unsigned_abs() <= lock_limit_ns;
            if good {
                last_good = Some(*age);
            }
            run = match run {
                _ if !good => None,
                Some((from, last)) if last - age <= most => Some((from, *age)),
                _ => Some((*age, *age)),
            };
        }

        let seconds = |s: f64| Duration::try_from_secs_f64(s).unwrap_or_default();
        let coast = samples.iter().rfind(|(_, s, _)| s.locked()).and_then(
            |(newest, sample, correction)| {
                let f: Vec<f64> = samples
                    .iter()
                    .filter(|(a, s, _)| s.locked() && a - newest <= minute)
                    .map(|(_, _, f)| *f)
                    .collect();
                let n = f.len() as f64;
                let mean = f.iter().sum::<f64>() / n;
                let var = f.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n;
                (f.len() >= COAST_SAMPLES).then(|| Coast {
                    offset_ns: sample.offset_ns.unsigned_abs(),
                    age: seconds(*newest),
                    ppb: (correction - mean).abs() + var.sqrt(),
                })
            },
        );

        Some(Recent {
            used: used.min(of),
            of,
            last_good: last_good.map(seconds),
            read_at: seconds(now),
            unbroken: run.map_or(Duration::ZERO, |(from, last)| seconds(from - last)),
            coast,
        })
    }
}

/// The frequency correction of a servo line, parts per billion.
fn frequency(line: &str) -> Option<f64> {
    let mut w = line.split_whitespace();
    w.find(|x| *x == "freq")?;
    w.next()?.parse().ok().filter(|f: &f64| f.is_finite())
}

/// The first field of `/proc/uptime`: seconds since boot.
pub fn parse_uptime(text: &str) -> Option<f64> {
    let t: f64 = text.split_whitespace().next()?.parse().ok()?;
    (t.is_finite() && t >= 0.0).then_some(t)
}

/// Seconds since boot, from `/proc/uptime` (proc(5)): for "how long has
/// this machine been up". It counts time asleep, which the journal's
/// monotonic stamps do not, so as the clock for sample ages
/// ([`read_journal`]) it makes every sample of a machine that has slept
/// read older than it is: the safe side (no lock), but wrong. The
/// program passes CLOCK_MONOTONIC instead; this is the stand-in where
/// that is not to hand.
pub fn uptime() -> Result<f64, String> {
    let text = std::fs::read_to_string("/proc/uptime").map_err(|e| format!("/proc/uptime: {e}"))?;
    parse_uptime(&text).ok_or_else(|| "/proc/uptime: not a number of seconds".into())
}

/// journalctl's arguments for the last lines of `unit` in this boot, with
/// monotonic stamps (journalctl(1): `-b`, `-o short-monotonic`).
pub fn journal_args(unit: &str) -> Vec<String> {
    [
        "-b",
        "-u",
        unit,
        "-n",
        "512",
        "--no-pager",
        "-q",
        "-o",
        "short-monotonic",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// What one read of the journal gives.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Journal {
    /// The last servo sample in the window.
    pub sample: Option<Sample>,
    /// The last minutes.
    pub recent: Option<Recent>,
}

/// Reads the systemd unit `unit`'s part of this boot's journal (its last
/// 512 lines): the last servo sample within the last `window`, and the
/// last minutes ([`Recent`], with `lock_limit_ns` for a good sample). `now`
/// gives the time on the journal's own clock: CLOCK_MONOTONIC, seconds
/// (sd_journal_get_monotonic_usec(3)). See [`from_journal`].
pub fn read_journal(
    journalctl: &str,
    unit: &str,
    window: Duration,
    lock_limit_ns: u64,
    timeout: Duration,
    now: fn() -> Result<f64, String>,
) -> Result<Journal, String> {
    let args = journal_args(unit);
    let out = Command::new(journalctl, &args, timeout)
        .output()
        .map_err(|e| e.to_string())?;
    // Read after journalctl returns: a sample cannot be stamped later.
    let now = now()?;
    Ok(Journal {
        sample: from_journal(&out, now, window)?,
        recent: Recent::from_journal(&out, now, lock_limit_ns),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn the_last_locked_sample() {
        let s = last_sample(&fixture("ts2phc-journal.txt")).unwrap();
        assert_eq!(
            s,
            Sample {
                offset_ns: 3,
                state: 2,
                holdover: false,
                age_ms: 0
            }
        );
        assert!(s.locked());
    }

    #[test]
    fn unlocked_samples_and_other_lines() {
        let s = last_sample(&fixture("ts2phc-journal-unlocked.txt")).unwrap();
        assert_eq!(s.state, 1);
        assert_eq!(s.offset_ns, -999_999_911);
        assert!(!s.locked());
        assert_eq!(parse_line("nmea delay: 81839637 ns"), None);
        assert_eq!(
            parse_line("UTC-TAI offset not set in system! Trying to revert to leapfile"),
            None
        );
        assert_eq!(parse_line("/dev/ptp1 offset 12 s9 freq +1"), None);
        assert_eq!(last_sample(""), None);
    }

    #[test]
    fn the_journal_window_and_an_unreadable_journal() {
        let text = fixture("ts2phc-journal.txt");
        // The fixture's last sample is 5140.004512 s after boot.
        let at = 5_140.004_512;
        let w = Duration::from_secs(20);
        assert_eq!(
            from_journal(&text, at + 1.0, w),
            Ok(Some(Sample {
                offset_ns: 3,
                state: 2,
                holdover: false,
                age_ms: 1000
            }))
        );
        // A minute later: readable, but nothing recent.
        assert_eq!(from_journal(&text, at + 60.0, w), Ok(None));
        // Nothing at all: unreadable, not "no pulse".
        assert!(from_journal("", at, w).is_err());
        assert!(from_journal("-- No entries --\n", at, w).is_err());
        // Wall-clock stamps (short-unix) are not read as seconds since
        // boot: a journal in another form is unreadable, not a lock.
        assert!(from_journal(
            "1797729940.004512 clock ts2phc[612]: /dev/ptp1 offset 3 s2 freq -8719\n",
            1_797_729_941.0,
            w
        )
        .is_err());
    }

    #[test]
    fn a_sample_stamped_after_now_is_never_fresh() {
        // I2: ages come from the journal's monotonic stamps against the
        // time since boot, which no step of the system clock moves. A
        // stamp later than now cannot be a sample of this boot's past: it
        // is refused, whatever the distance.
        let w = Duration::from_secs(20);
        let line = "[ 5140.004512] clock ts2phc[612]: /dev/ptp1 offset 3 s2 freq -8719\n";
        for ahead in [0.5, 3.0, 3600.0] {
            assert_eq!(
                from_journal(line, 5_140.004_512 - ahead, w),
                Ok(None),
                "{ahead} s ahead"
            );
        }
        // An older true sample is still read beside a refused one.
        let two =
            format!("[ 5100.000000] clock ts2phc[612]: /dev/ptp1 offset 9 s2 freq -1\n{line}");
        let s = from_journal(&two, 5_101.0, w).unwrap().unwrap();
        assert_eq!((s.offset_ns, s.age_ms), (9, 1000));
    }

    #[test]
    fn the_monotonic_stamp_of_a_journal_line() {
        assert_eq!(
            split_stamp("[ 5140.004512] clock ts2phc[612]: x"),
            Some((5_140.004_512, "clock ts2phc[612]: x"))
        );
        assert_eq!(
            split_stamp("[260423.102866] h t: m").unwrap().0,
            260_423.102_866
        );
        assert_eq!(split_stamp("-- No entries --"), None);
        assert_eq!(split_stamp("[nan] h t: m"), None);
        assert_eq!(split_stamp("[-1.0] h t: m"), None);
        assert_eq!(split_stamp("[inf] h t: m"), None);
        // /proc/uptime's first field.
        assert_eq!(parse_uptime("261966.82 2835960.75\n"), Some(261_966.82));
        assert_eq!(parse_uptime(""), None);
        assert_eq!(parse_uptime("-5 1"), None);
    }

    #[test]
    fn the_journal_is_read_against_the_clock_given() {
        use std::os::unix::fs::PermissionsExt;
        // A stand-in journalctl that prints one locked sample stamped
        // 100 s after boot.
        let dir = std::env::temp_dir().join(format!("anyway-clock-jctl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("journalctl");
        std::fs::write(
            &fake,
            "#!/bin/sh\necho '[  100.000000] clock ts2phc[1]: /dev/ptp1 offset 3 s2 freq -1'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run = |now: fn() -> Result<f64, String>| {
            read_journal(
                fake.to_str().unwrap(),
                "anyway-ts2phc",
                Duration::from_secs(20),
                100,
                Duration::from_secs(5),
                now,
            )
        };
        assert_eq!(run(|| Ok(101.0)).unwrap().sample.unwrap().age_ms, 1000);
        // The clock says the sample is not yet: refused.
        assert_eq!(
            run(|| Ok(99.0)),
            Ok(Journal {
                sample: None,
                recent: None
            })
        );
        // No clock to compare with: not readable, never a lock.
        assert!(run(|| Err("no clock".into())).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_journal_is_asked_for_this_boot_in_monotonic_form() {
        // A line of an earlier boot carries that boot's seconds, which
        // could read as fresh in this one: only this boot is asked for.
        let a = journal_args("anyway-ts2phc.service");
        assert!(a.iter().any(|x| x == "-b"), "{a:?}");
        let o = a.iter().position(|x| x == "-o").unwrap();
        assert_eq!(a[o + 1], "short-monotonic");
        let u = a.iter().position(|x| x == "-u").unwrap();
        assert_eq!(a[u + 1], "anyway-ts2phc.service");
    }

    #[test]
    fn ptp4l_and_phc2sys_lines_read_the_same_way() {
        assert_eq!(
            parse_line(
                "ptp4l[10.2]: master offset       -483 s0 freq    -611 path delay      2898"
            ),
            Some(Sample {
                offset_ns: -483,
                state: 0,
                holdover: false,
                age_ms: 0
            })
        );
        assert_eq!(
            parse_line(
                "phc2sys[5.0]: CLOCK_REALTIME phc offset        -9 s2 freq  +1200 delay    310"
            ),
            Some(Sample {
                offset_ns: -9,
                state: 2,
                holdover: false,
                age_ms: 0
            })
        );
    }

    #[test]
    fn the_seconds_used_in_the_last_minute() {
        let line = |t: u32, offset: i64, state: u8| {
            format!("[{t:>5}.846000] clock ts2phc[612]: /dev/ptp1 offset {offset:>10} s{state} freq     -10\n")
        };
        let good = |r: std::ops::Range<u32>| r.map(|t| line(t, 5, 2)).collect::<String>();
        let at = |text: &str, now: f64| Recent::from_journal(text, now, 100).unwrap();
        // Every second there.
        let r = at(&good(1000..1200), 1200.0);
        assert_eq!((r.used, r.of, r.missed()), (60, 60, 0));
        assert_eq!(r.unbroken.as_secs(), 199);
        assert_eq!(r.last_good.unwrap().as_millis(), 154);
        assert_eq!(
            r.coast.map(|c| (c.offset_ns, c.age.as_millis(), c.ppb)),
            Some((5, 154, 0.0))
        );
        // Ten seconds missing, 5 s ago.
        let r = at(&(good(1000..1185) + &good(1195..1200)), 1200.0);
        assert_eq!((r.used, r.missed()), (50, 10));
        assert_eq!(r.unbroken.as_secs(), 4);
        // Two in a row missing is no break (3 s between two samples)...
        let r = at(&(good(1000..1180) + &good(1182..1200)), 1200.0);
        assert_eq!((r.missed(), r.unbroken.as_secs()), (2, 199));
        // ... three are.
        let r = at(&(good(1000..1180) + &good(1183..1200)), 1200.0);
        assert_eq!((r.missed(), r.unbroken.as_secs()), (3, 16));
        // Just started: only the seconds since its first sample count.
        let r = at(&good(1000..1012), 1012.0);
        assert_eq!((r.used, r.of, r.coast), (12, 12, None));
        // The pulse gone: the seconds since are missed ones.
        let r = at(&good(1000..1100), 1130.0);
        assert_eq!((r.used, r.of), (30, 60));
        assert_eq!(r.last_good.unwrap().as_secs(), 30);
        // A sample out of the limit, or an unlocked servo, is used but
        // not good: the run starts anew after it.
        let mut t = good(1000..1100);
        t += &line(1100, 101, 2);
        let r = at(&t, 1101.0);
        assert_eq!((r.used, r.unbroken.as_secs()), (60, 0));
        assert_eq!(r.last_good.unwrap().as_millis(), 1154);
        t += &good(1101..1110);
        assert_eq!(at(&t, 1110.0).unbroken.as_secs(), 8);
        t += &line(1110, -5, 0);
        let r = at(&t, 1111.0);
        assert_eq!(r.unbroken.as_secs(), 0);
        assert_eq!(r.last_good.unwrap().as_millis(), 1154);
        // Not a sample at all, or only one from after now.
        assert_eq!(Recent::from_journal("", 1.0, 100), None);
        assert_eq!(Recent::from_journal(&good(1000..1001), 900.0, 100), None);
    }

    #[test]
    fn a_receiver_whose_time_message_comes_late_loses_seconds() {
        // The real board (see the fixtures' README).
        let text = fixture("ts2phc-journal-late-rmc.txt");
        let r = Recent::from_journal(&text, 1120.0, 100).unwrap();
        assert_eq!((r.used, r.of), (60, 60));
        let r = Recent::from_journal(&text, 1180.0, 100).unwrap();
        assert_eq!((r.used, r.of), (38, 60));
        // The drift it measured covers what the card did in every gap:
        // the next offset is within the lock limit plus that drift.
        let s: Vec<(f64, i64)> = text
            .lines()
            .map(|l| {
                let (t, rest) = split_stamp(l).unwrap();
                (t, parse_line(rest).unwrap().offset_ns)
            })
            .collect();
        let mut gaps = 0;
        for w in s.windows(2) {
            let gap = w[1].0 - w[0].0;
            if gap < 3.5 {
                continue;
            }
            gaps += 1;
            let coast = Recent::from_journal(&text, w[0].0, 100)
                .unwrap()
                .coast
                .unwrap();
            let budget = coast.budget_ns(100, Duration::from_secs_f64(gap));
            assert!(w[1].1.unsigned_abs() as f64 <= budget, "{w:?} {coast:?}");
        }
        assert_eq!(gaps, 20);
    }

    #[test]
    fn a_coasting_clock_is_not_locked() {
        let s = parse_line("eth0 offset          0 s2 freq    -12 holdover").unwrap();
        assert!(s.holdover);
        assert!(!s.locked());
        let s = parse_line("eth0 offset          0 s2 freq    -12").unwrap();
        assert!(!s.holdover);
        assert!(s.locked());
    }
}
