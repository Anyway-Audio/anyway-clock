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

/// Reads journal lines in `-o short-unix` form (`<unix seconds> <host>
/// <tag>: <message>`) and returns the last servo sample no older than
/// `window` before `now` (Unix seconds).
///
/// - `Err`: not one line could be read. ts2phc has never logged, or (the
///   usual case for a normal user) the journal is not readable: reading
///   another unit's journal needs root or the systemd-journal group, and
///   journalctl says nothing when it cannot.
/// - `Ok(None)`: lines were read, but no sample in the window: no pulse is
///   arriving, or ts2phc stopped.
pub fn from_journal(text: &str, now: f64, window: Duration) -> Result<Option<Sample>, String> {
    let mut readable = false;
    let mut last = None;
    for line in text.lines() {
        let Some((stamp, rest)) = line.split_once(' ') else {
            continue;
        };
        let Ok(t) = stamp.parse::<f64>() else {
            continue;
        };
        readable = true;
        let age = now - t;
        if age <= window.as_secs_f64() {
            if let Some(mut s) = parse_line(rest) {
                s.age_ms = (age.max(0.0) * 1000.0) as u64;
                last = Some(s);
            }
        }
    }
    if readable {
        Ok(last)
    } else {
        Err("nothing readable in ts2phc's journal: not started yet, or no permission".into())
    }
}

/// Reads the last servo sample of the systemd unit `unit` from the
/// journal (its last 64 lines), within the last `window`. See
/// [`from_journal`].
pub fn read_journal(
    journalctl: &str,
    unit: &str,
    window: Duration,
    timeout: Duration,
) -> Result<Option<Sample>, String> {
    let args = vec![
        "-u".to_string(),
        unit.to_string(),
        "-n".to_string(),
        "64".to_string(),
        "--no-pager".to_string(),
        "-q".to_string(),
        "-o".to_string(),
        "short-unix".to_string(),
    ];
    let out = Command::new(journalctl, &args, timeout)
        .output()
        .map_err(|e| e.to_string())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs_f64();
    from_journal(&out, now, window)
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
        // The fixture's last sample is at 1797729940.004512.
        let at = 1_797_729_940.004_512;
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
    fn a_coasting_clock_is_not_locked() {
        let s = parse_line("eth0 offset          0 s2 freq    -12 holdover").unwrap();
        assert!(s.holdover);
        assert!(!s.locked());
        let s = parse_line("eth0 offset          0 s2 freq    -12").unwrap();
        assert!(!s.holdover);
        assert!(s.locked());
    }
}
