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

use std::fmt;
use std::path::Path;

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
/// - its port follows a leader (SLAVE) with the offset inside `limit_ns`;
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
        PortState::Slave => match &snapshot.time {
            Ok(t) if t.gm_present && t.master_offset_ns.unsigned_abs() <= limit_ns => Lock {
                locked: true,
                reason: format!(
                    "following the clock serving, offset {} ns",
                    t.master_offset_ns
                ),
            },
            Ok(t) => Lock {
                locked: false,
                reason: format!(
                    "following, offset {} ns, outside {} ns",
                    t.master_offset_ns, limit_ns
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

/// Writes the role file (through a temporary file, so a reader never sees
/// half of it).
pub fn write_role(path: &Path, role: Role) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, format!("{}\n", role.name()))
        .and_then(|()| std::fs::rename(&tmp, path))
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
