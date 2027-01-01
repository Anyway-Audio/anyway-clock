// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What ptp4l says of itself, as the device core's clock state (Anyway
//! Route's docs/aes70.md, "A clock state"). Nothing is added: a value ptp4l
//! did not give is unknown, and the quality is the one it announces now,
//! not one the settings promise.

use anyway_clock_core::pin::{self, Role};
use anyway_clock_core::pmc::{PortState, Snapshot};
use anyway_clock_core::quality::{class_text, State};
use anyway_control_face::numbers::{clock_known as known, clock_role as role};
use anyway_control_face::wire::ClockEntry;

/// What an engine's settings say when its role is automatic (Anyway
/// Route's `SetClockSettings`). The clock's own automatic priority1, 128
/// say, is in its dataset.
pub const AUTOMATIC: u8 = 250;

/// `Timestamping`: hardware. The rendered ptp4l.conf asks for nothing else,
/// and ptp4l does not start where the card has none.
const HARDWARE: u8 = 2;

/// The priority1 that stands for a role in the settings.
pub fn setting(r: Role) -> u8 {
    r.priority1(AUTOMATIC)
}

/// The role a priority1 in the settings stands for.
pub fn role_of(priority1: u8) -> Option<Role> {
    Role::ALL.into_iter().find(|r| setting(*r) == priority1)
}

/// A role as the engines' history writes it.
pub fn role_text(r: Role) -> &'static str {
    match r {
        Role::Auto => "automatic (by quality)",
        Role::Primary => "pinned primary (priority1 1)",
        Role::Backup => "pinned backup (priority1 2)",
    }
}

/// pmc's `02005e.fffe.100001` as the face writes an identity,
/// `02-00-5E-FF-FE-10-00-01`. `None` for anything that is not eight bytes.
pub fn identity(text: &str) -> Option<String> {
    let digits: Vec<char> = text.chars().filter(|c| *c != '.').collect();
    if digits.len() != 16 || !digits.iter().all(char::is_ascii_hexdigit) {
        return None;
    }
    let bytes: Vec<String> = digits
        .chunks(2)
        .map(|b| b.iter().collect::<String>().to_ascii_uppercase())
        .collect();
    Some(bytes.join("-"))
}

/// The clock state of a snapshot. `domain` is the settings', for when
/// ptp4l does not answer; `limit_ns` the offset within which a follower is
/// locked.
pub fn entry(s: &Snapshot, domain: u8, limit_ns: u64) -> ClockEntry {
    let mut e = ClockEntry {
        domain,
        ..ClockEntry::default()
    };
    // Without its own dataset or its port nothing of a clock is known.
    let (Ok(own), Ok(port)) = (&s.default, &s.port) else {
        return e;
    };
    e.domain = own.domain;
    e.timestamping = HARDWARE;
    e.known = known::TIMESTAMPING | known::OWN_DATASET;
    if let Some(id) = identity(&own.clock_identity) {
        e.own_identity = id;
        e.known |= known::OWN_IDENTITY;
    }
    e.own_priority1 = own.priority1;
    e.own_priority2 = own.priority2;
    e.own_class = own.quality.class;
    e.own_accuracy = own.quality.accuracy;
    e.own_variance = own.quality.variance;
    // By the port and not by the leader named alone: a port that only
    // listens names its own clock as the leader too, and leads nobody.
    e.role = match port.state {
        p if p.leads() && s.leading() == Some(true) => role::LEADING,
        PortState::Follower | PortState::Uncalibrated => role::FOLLOWING,
        _ => role::ALONE,
    };
    if e.role == role::ALONE {
        return e;
    }
    // FreeRunning: GNSS says nothing of the lock to a leader.
    e.locked = pin::lock(s, State::FreeRunning, limit_ns).locked;
    if let Ok(p) = &s.parent {
        if let Some(id) = identity(&p.gm_identity) {
            e.leader_identity = id;
            e.known |= known::LEADER_IDENTITY;
        }
        e.leader_priority1 = p.gm_priority1;
        e.leader_class = p.gm_quality.class;
        e.leader_accuracy = p.gm_quality.accuracy;
        e.leader_variance = p.gm_quality.variance;
        e.known |= known::LEADER_QUALITY;
    }
    if let (PortState::Follower, Ok(t)) = (port.state, &s.time) {
        if t.gm_present {
            e.offset_ns = t.leader_offset_ns;
            e.known |= known::OFFSET;
        }
    }
    e
}

/// Whether two states differ in more than the offset's value, which moves
/// with every measurement.
pub fn differ(a: &ClockEntry, b: &ClockEntry) -> bool {
    let still = |e: &ClockEntry| ClockEntry {
        offset_ns: 0,
        ..e.clone()
    };
    still(a) != still(b)
}

/// The state as a history line. The source of the time is in the class.
pub fn line(e: &ClockEntry) -> String {
    let own = format!(
        "class {} ({}), accuracy 0x{:02X}",
        e.own_class,
        class_text(e.own_class),
        e.own_accuracy
    );
    match e.role {
        role::NONE => "clock: ptp4l does not answer".into(),
        role::LEADING => format!("clock: leading, {own}"),
        role::FOLLOWING if e.known & known::LEADER_IDENTITY != 0 => format!(
            "clock: following {} (priority1 {}, class {}), {}",
            e.leader_identity,
            e.leader_priority1,
            e.leader_class,
            if e.locked { "locked" } else { "not locked" }
        ),
        role::FOLLOWING => "clock: following, leader not known".into(),
        _ => format!("clock: no leader, and not leading; {own}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_clock_core::pmc::{parse, Error};

    fn read(fixture: &str) -> Snapshot {
        let dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../crates/anyway-clock-core/tests/fixtures/"
        );
        Snapshot::from_reply(&parse(
            &std::fs::read_to_string(format!("{dir}{fixture}")).unwrap(),
        ))
    }

    #[test]
    fn a_leader_says_its_own_quality_as_it_announces_it() {
        let s = read("pmc-leading-gnss.txt");
        let e = entry(&s, 9, 100);
        let own = s.default.clone().unwrap();
        assert_eq!((e.role, e.locked), (role::LEADING, true));
        assert_eq!(e.domain, own.domain);
        assert_eq!(e.own_class, own.quality.class);
        assert_eq!(e.own_accuracy, own.quality.accuracy);
        assert_eq!(e.own_variance, own.quality.variance);
        assert_eq!(e.leader_identity, e.own_identity);
        // Not measured here, so not said: the stated variance is no
        // measured steadiness.
        assert_eq!(
            e.known & (known::OFFSET | known::JITTER | known::STEADINESS),
            0
        );
        assert!(
            line(&e).starts_with("clock: leading, class "),
            "{}",
            line(&e)
        );
    }

    #[test]
    fn a_follower_is_locked_within_the_limit_only() {
        let mut s = read("pmc-following.txt");
        let t = s.time.as_mut().unwrap();
        t.leader_offset_ns = -100;
        let e = entry(&s, 0, 100);
        assert_eq!(
            (e.role, e.locked, e.offset_ns),
            (role::FOLLOWING, true, -100)
        );
        assert_ne!(e.leader_identity, e.own_identity);
        s.time.as_mut().unwrap().leader_offset_ns = -101;
        let far = entry(&s, 0, 100);
        assert!(!far.locked);
        // The lock is news, the offset alone is not.
        assert!(differ(&e, &far));
        assert!(!differ(
            &far,
            &ClockEntry {
                offset_ns: 7,
                ..far.clone()
            }
        ));
        // Calibrating: it follows, and is not locked.
        let e = entry(&read("pmc-uncalibrated.txt"), 0, u64::MAX);
        assert_eq!((e.role, e.locked), (role::FOLLOWING, false));
        assert_eq!(e.known & known::OFFSET, 0);
    }

    #[test]
    fn a_port_that_only_listens_does_not_lead() {
        let mut s = read("pmc-leading-gnss.txt");
        for state in [
            PortState::Listening,
            PortState::Faulty,
            PortState::PreLeader,
        ] {
            s.port.as_mut().unwrap().state = state;
            let e = entry(&s, 0, 100);
            assert_eq!((e.role, e.locked), (role::ALONE, false), "{state}");
            assert_eq!(e.leader_identity, "");
        }
    }

    #[test]
    fn a_silent_ptp4l_is_no_clock() {
        let e = entry(&read("pmc-no-answer.txt"), 5, 100);
        assert_eq!(
            e,
            ClockEntry {
                domain: 5,
                ..ClockEntry::default()
            }
        );
        let mut s = read("pmc-leading-gnss.txt");
        s.default = Err(Error::NoAnswer("DEFAULT_DATA_SET".into()));
        assert_eq!(entry(&s, 5, 100).role, role::NONE);
    }

    #[test]
    fn identities_and_roles() {
        assert_eq!(
            identity("02005e.fffe.100001").as_deref(),
            Some("02-00-5E-FF-FE-10-00-01")
        );
        for bad in [
            "",
            "02005e.fffe.10000",
            "02005e.fffe.10000g",
            "é2005e.fffe.10000",
        ] {
            assert_eq!(identity(bad), None, "{bad}");
        }
        for r in Role::ALL {
            assert_eq!(role_of(setting(r)), Some(r));
        }
        assert_eq!(role_of(128), None);
        assert_eq!(role_of(0), None);
    }
}
