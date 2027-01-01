// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Pinned roles: the user's way to force a rank.
//!
//! The owner's rule for every Anyway clock: rank honestly by quality, and
//! let the user pin one primary and one backup, which then rank 1st and 2nd
//! whatever their quality. The pin is priority1 alone (IEEE 1588-2019 9.3.4
//! compares priority1 before any quality), so a pinned clock keeps
//! announcing its true class, accuracy and variance:
//!
//! | Role | priority1 |
//! |---|---|
//! | primary | 1 |
//! | backup | 2 |
//! | auto | the settings' `priority1` (128 for this appliance) |
//!
//! **Retaken once locked.** A clock asked to rise (auto to backup, backup to
//! primary) raises its priority1 only once it is locked: to GNSS, or
//! following the clock serving now with its offset inside the lock limit,
//! or alone with no other clock heard. So a returning primary does not
//! pull the network to a time it has not caught up with. A role that lowers
//! a clock (unpin, primary to backup) is taken at once.
//!
//! ptp4l starts at the priority1 in its config file every time, so after a
//! restart a pinned clock is automatic again until `anyway-clock serve`
//! sees it locked and raises it: the same rule, with no special case.
//!
//! **A GNSS clock starts last.** Its config file says priority1 255
//! ([`START_PRIORITY1`]), and the rise to the automatic value is held
//! until GNSS has locked once in this boot, or a stated wait is over
//! ([`first_lock_gate`]): after a reboot it does not lead with a card
//! clock that ts2phc has yet to set.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use crate::pmc::{PortState, Snapshot};
use crate::quality::State;

/// A role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Ranked by quality, at the automatic priority1.
    Auto,
    /// Pinned first: priority1 1.
    Primary,
    /// Pinned second: priority1 2.
    Backup,
}

impl Role {
    /// Every role.
    pub const ALL: [Role; 3] = [Role::Auto, Role::Primary, Role::Backup];

    /// Reads `auto`, `primary` or `backup`.
    pub fn parse(text: &str) -> Option<Role> {
        match text.trim() {
            "auto" => Some(Role::Auto),
            "primary" => Some(Role::Primary),
            "backup" => Some(Role::Backup),
            _ => None,
        }
    }

    /// Its name.
    pub fn name(self) -> &'static str {
        match self {
            Role::Auto => "auto",
            Role::Primary => "primary",
            Role::Backup => "backup",
        }
    }

    /// The priority1 it announces, given the automatic one.
    pub fn priority1(self, automatic: u8) -> u8 {
        match self {
            Role::Auto => automatic,
            Role::Primary => 1,
            Role::Backup => 2,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Whether the clock may take a higher rank now, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lock {
    /// True when locked.
    pub locked: bool,
    /// Why, in words.
    pub reason: String,
}

/// Decides whether the clock is locked for the purpose of a pin.
///
/// Locked when any of these holds:
/// - its own time source is locked (GNSS, class 6);
/// - its port follows a leader (TIME_RECEIVER) with the offset inside `limit_ns`;
/// - its port leads and the leader is itself: no other clock is heard, or
///   every one heard is worse, so taking the rank moves nobody's time.
pub fn lock(snapshot: &Snapshot, state: State, limit_ns: u64) -> Lock {
    if state == State::Locked {
        return Lock {
            locked: true,
            reason: "locked to GNSS".into(),
        };
    }
    let Ok(port) = &snapshot.port else {
        return Lock {
            locked: false,
            reason: "ptp4l does not answer".into(),
        };
    };
    match port.state {
        PortState::Follower => match &snapshot.time {
            Ok(t) if t.gm_present && t.leader_offset_ns.unsigned_abs() <= limit_ns => Lock {
                locked: true,
                reason: format!(
                    "following the clock serving, offset {} ns",
                    t.leader_offset_ns
                ),
            },
            Ok(t) => Lock {
                locked: false,
                reason: format!(
                    "following, offset {} ns, outside {} ns",
                    t.leader_offset_ns, limit_ns
                ),
            },
            Err(_) => Lock {
                locked: false,
                reason: "following, offset not known".into(),
            },
        },
        s if s.leads() => match snapshot.leading() {
            Some(true) => Lock {
                locked: true,
                reason: "leading: no better clock heard".into(),
            },
            _ => Lock {
                locked: false,
                reason: "leading, but the leader is not known".into(),
            },
        },
        other => Lock {
            locked: false,
            reason: format!("port {other}"),
        },
    }
}

/// The priority1 ptp4l starts with on a clock with a GNSS receiver: last
/// in rank (IEEE 1588-2019 7.6.2.3: 0 to 255, lower wins).
pub const START_PRIORITY1: u8 = 255;

/// On a GNSS clock, holds a rise in rank until the card's clock has been
/// set from GNSS once in this boot.
///
/// ptp4l starts at once after a reboot, before ts2phc has its first fix.
/// At the automatic priority1 it would win the lead with a card clock
/// nobody has set, and then step every follower when ts2phc sets it. So
/// it starts at [`START_PRIORITY1`], and `lock` (the retake-once-locked
/// rule's answer) counts only once GNSS is locked now (`state`), or was
/// locked earlier in this boot (`locked_before`), or `wait` has passed
/// since boot (`uptime`) with no lock: a clock with no antenna still takes
/// its rank, late and once.
pub fn first_lock_gate(
    lock: Lock,
    state: State,
    locked_before: bool,
    uptime: Option<Duration>,
    wait: Duration,
) -> Lock {
    if state == State::Locked || locked_before || uptime.is_some_and(|u| u >= wait) {
        return lock;
    }
    Lock {
        locked: false,
        reason: format!(
            "no GNSS lock yet in this boot; priority1 stays {START_PRIORITY1} until one, or {} s after boot",
            wait.as_secs()
        ),
    }
}

/// What to do about priority1 now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Nothing: priority1 is already the role's.
    Keep,
    /// Set priority1 to this value now.
    Set(u8),
    /// The role asks for a higher rank; wait until locked.
    Wait {
        /// The priority1 it will take.
        want: u8,
        /// Why it waits.
        reason: String,
    },
}

/// The retake-once-locked rule.
pub fn decide(role: Role, automatic: u8, current: u8, lock: &Lock) -> Action {
    let want = role.priority1(automatic);
    if want == current || current == 0 {
        // priority1 0 is left for a person: a clock set to 0 by hand is
        // left alone.
        Action::Keep
    } else if want > current || lock.locked {
        // A lower rank (a larger number) is taken at once; a higher one
        // only once locked.
        Action::Set(want)
    } else {
        Action::Wait {
            want,
            reason: lock.reason.clone(),
        }
    }
}

/// Reads the role file. A missing file is `auto`.
pub fn read_role(path: &Path) -> Result<Role, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Role::parse(&text)
            .ok_or_else(|| format!("{}: not auto, primary or backup", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Role::Auto),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Writes the role file whole and durably (a temporary file, synced,
/// renamed, the folder synced): a reader never sees half of it, and a
/// power cut leaves the old role or the new one, not an empty file.
pub fn write_role(path: &Path, role: Role) -> Result<(), String> {
    crate::files::write_atomic(path, &format!("{}\n", role.name()), true)
        .map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pmc::{parse, Snapshot};

    fn snap(name: &str) -> Snapshot {
        let text = std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        Snapshot::from_reply(&parse(&text))
    }

    const LOCKED: Lock = Lock {
        locked: true,
        reason: String::new(),
    };

    fn unlocked() -> Lock {
        Lock {
            locked: false,
            reason: "port uncalibrated".into(),
        }
    }

    #[test]
    fn raising_waits_for_the_lock_and_lowering_does_not() {
        // auto -> primary, not locked: wait.
        assert_eq!(
            decide(Role::Primary, 128, 128, &unlocked()),
            Action::Wait {
                want: 1,
                reason: "port uncalibrated".into()
            }
        );
        // ...locked: take it.
        assert_eq!(decide(Role::Primary, 128, 128, &LOCKED), Action::Set(1));
        // backup -> primary also waits.
        assert!(matches!(
            decide(Role::Primary, 128, 2, &unlocked()),
            Action::Wait { want: 1, .. }
        ));
        // primary -> backup, primary -> auto: at once, locked or not.
        assert_eq!(decide(Role::Backup, 128, 1, &unlocked()), Action::Set(2));
        assert_eq!(decide(Role::Auto, 128, 1, &unlocked()), Action::Set(128));
        // Already there.
        assert_eq!(decide(Role::Backup, 128, 2, &unlocked()), Action::Keep);
        assert_eq!(decide(Role::Auto, 128, 128, &LOCKED), Action::Keep);
        // A person's priority1 0 is left alone, whatever the role.
        assert_eq!(decide(Role::Auto, 128, 0, &LOCKED), Action::Keep);
        assert_eq!(decide(Role::Primary, 128, 0, &LOCKED), Action::Keep);
        // Someone set priority1 by hand above the automatic value (a
        // larger number): auto brings it back down to 128 only when locked.
        assert!(matches!(
            decide(Role::Auto, 128, 200, &unlocked()),
            Action::Wait { want: 128, .. }
        ));
    }

    #[test]
    fn a_restarted_primary_is_automatic_until_locked() {
        // ptp4l restarted: priority1 is back to 128 from its config.
        let s = snap("pmc-uncalibrated.txt");
        let l = lock(&s, State::FreeRunning, 100);
        assert!(!l.locked, "{l:?}");
        assert_eq!(l.reason, "port uncalibrated");
        assert!(matches!(
            decide(Role::Primary, 128, 128, &l),
            Action::Wait { want: 1, .. }
        ));
    }

    #[test]
    fn following_inside_the_limit_is_locked() {
        let s = snap("pmc-following.txt");
        let l = lock(&s, State::FreeRunning, 100);
        assert!(l.locked, "{l:?}");
        assert_eq!(l.reason, "following the clock serving, offset 42 ns");
        let l = lock(&s, State::FreeRunning, 10);
        assert!(!l.locked);
    }

    #[test]
    fn leading_alone_and_gnss_are_locked() {
        let s = snap("pmc-leading.txt");
        assert!(lock(&s, State::FreeRunning, 100).locked);
        let none = snap("pmc-no-answer.txt");
        assert!(lock(&none, State::Locked, 100).locked);
        let l = lock(&none, State::FreeRunning, 100);
        assert!(!l.locked);
        assert_eq!(l.reason, "ptp4l does not answer");
    }

    #[test]
    fn a_gnss_clock_rises_above_its_start_rank_only_after_a_first_lock_or_the_wait() {
        // I3: ptp4l starts at priority1 255 on a GNSS clock. Until ts2phc
        // has set the card's clock once in this boot, leading would serve
        // an unset clock and then step it under every follower.
        let wait = Duration::from_secs(300);
        let up = |s| Some(Duration::from_secs(s));
        let alone = lock(&snap("pmc-leading.txt"), State::FreeRunning, 100);
        assert!(alone.locked);
        // Just booted, no lock yet: held, though it leads alone.
        let g = first_lock_gate(alone.clone(), State::FreeRunning, false, up(20), wait);
        assert!(!g.locked);
        assert_eq!(
            g.reason,
            "no GNSS lock yet in this boot; priority1 stays 255 until one, or 300 s after boot"
        );
        assert_eq!(
            decide(Role::Auto, 128, START_PRIORITY1, &g),
            Action::Wait {
                want: 128,
                reason: g.reason.clone()
            }
        );
        // Time since boot not known: held.
        assert!(!first_lock_gate(alone.clone(), State::FreeRunning, false, None, wait).locked);
        // Locked now: the lock decides.
        let l = lock(&snap("pmc-leading.txt"), State::Locked, 100);
        let g = first_lock_gate(l, State::Locked, false, up(20), wait);
        assert!(g.locked);
        assert_eq!(
            decide(Role::Auto, 128, START_PRIORITY1, &g),
            Action::Set(128)
        );
        // Locked earlier in this boot (holdover now): the usual rule.
        let h = State::Holdover(Duration::from_secs(5));
        assert!(first_lock_gate(alone.clone(), h, true, up(20), wait).locked);
        // No lock, but the wait is over (no antenna): the usual rule, so a
        // TCXO clock still outranks crystal ones.
        assert!(first_lock_gate(alone.clone(), State::FreeRunning, false, up(300), wait).locked);
        // The gate never makes an unlocked clock locked.
        let not = lock(&snap("pmc-uncalibrated.txt"), State::FreeRunning, 100);
        assert!(!first_lock_gate(not, State::FreeRunning, false, up(900), wait).locked);
        // A pinned primary waits the same way.
        let g = first_lock_gate(alone, State::FreeRunning, false, up(20), wait);
        assert!(matches!(
            decide(Role::Primary, 128, START_PRIORITY1, &g),
            Action::Wait { want: 1, .. }
        ));
    }

    #[test]
    fn the_role_file() {
        let dir = std::env::temp_dir().join(format!("anyway-clock-pin-{}", std::process::id()));
        let path = dir.join("role");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read_role(&path), Ok(Role::Auto));
        write_role(&path, Role::Backup).unwrap();
        assert_eq!(read_role(&path), Ok(Role::Backup));
        std::fs::write(&path, "leader\n").unwrap();
        assert!(read_role(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(Role::parse(" primary\n"), Some(Role::Primary));
        assert_eq!(Role::Backup.priority1(128), 2);
    }
}
