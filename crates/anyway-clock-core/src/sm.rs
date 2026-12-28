// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The SMPTE ST 2059-2 Synchronization Metadata (SM) TLV: the management
//! COMMAND a grandmaster's leading port sends once a second and when its
//! locking status changes (ST 2059-2:2021 6.12), with the message layout
//! of its Table 1 and the TLV layout of its Table 2. ptp4l does not send
//! it (no linuxptp option for it is known; UNVERIFIED), so `anyway-clock
//! serve` sends it beside ptp4l, from ptp4l's own port identity, when
//! `[st2059] sm_tlv = true` (off by default).
//!
//! What is filled in:
//! - defaultSystemFrameRate from `[st2059] frame_rate`, in lowest terms;
//! - gmLockingStatus: 4 (externally locked) while locked to GNSS, else 1
//!   (internal): holdover, out of holdover, free running and a doubted
//!   lock all run on the internal oscillator. 2 and 3 (cold and warm
//!   locking) are not sent: nothing here knows in advance how ts2phc will
//!   re-lock;
//! - currentLocalOffset: `[st2059] local_offset_s` (Local Time less UTC)
//!   less TAI-UTC from the leap-seconds file;
//! - a leap second listed in the leap-seconds file and not yet passed is
//!   signalled as a Time Jump (6.13.2): leapSecondJump bit 0, jumpSeconds
//!   -1 for an inserted second, timeOfNextJump the PTP second after it;
//! - no Daily Jam (6.13.3): timeOfNextJam 0, timeOfPreviousJam 0 and
//!   previousJamLocalOffset the current offset, the initialisation its
//!   Note 1 describes;
//! - no daylight saving: daylightSaving 0 and no daylight-saving jumps.
//!   A time zone with daylight saving needs a rule this does not have.

use std::fmt;

use crate::quality::State;

/// The PTP general-message port.
pub const GENERAL_PORT: u16 = 320;
/// The IPv4 group of every PTP message but peer delay (IEEE 1588-2008
/// Annex D).
pub const PTP_PRIMARY_IPV4: [u8; 4] = [224, 0, 1, 129];
/// The whole message: 48 octets before the TLV (Table 1), 52 of TLV.
pub const MESSAGE_LEN: usize = 100;
/// SMPTE's OUI, the TLV's organizationId (Table 2).
pub const SMPTE_OUI: [u8; 3] = [0x68, 0x97, 0xE8];
/// organizationSubType of this version of the TLV (Table 2).
pub const SUBTYPE: [u8; 3] = [0x00, 0x00, 0x01];
/// tlvType ORGANIZATION_EXTENSION.
pub const ORGANIZATION_EXTENSION: u16 = 0x0003;
/// Seconds from the NTP epoch (1900) to the Unix epoch (1970).
pub const NTP_TO_UNIX: i64 = 2_208_988_800;

/// A frame rate as a rational in lowest terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRate {
    /// Numerator.
    pub num: u32,
    /// Denominator.
    pub den: u32,
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

impl FrameRate {
    /// Reads "30000/1001" or "25", in lowest terms. Zero is refused.
    pub fn parse(text: &str) -> Option<FrameRate> {
        let (n, d) = match text.split_once('/') {
            Some((n, d)) => (n.trim().parse().ok()?, d.trim().parse().ok()?),
            None => (text.trim().parse().ok()?, 1),
        };
        if n == 0 || d == 0 {
            return None;
        }
        let g = gcd(n, d);
        Some(FrameRate {
            num: n / g,
            den: d / g,
        })
    }
}

impl fmt::Display for FrameRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.num, self.den)
    }
}

/// The `[st2059]` settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct St2059 {
    /// Send the SM TLV while leading under the `st2059-2` timing. Off by
    /// default: a linuxptp follower answers each one with a multicast
    /// MANAGEMENT_ERROR_STATUS (measured on linuxptp 4.4), one reply per
    /// follower per second.
    pub sm_tlv: bool,
    /// defaultSystemFrameRate.
    pub frame_rate: FrameRate,
    /// Local Time less UTC, seconds (a fixed offset; no daylight saving).
    pub local_offset_s: i32,
    /// startingBoundaryHops (and boundaryHops) of the message.
    pub boundary_hops: u8,
}

impl Default for St2059 {
    fn default() -> Self {
        St2059 {
            sm_tlv: false,
            frame_rate: FrameRate {
                num: 30000,
                den: 1001,
            },
            local_offset_s: 0,
            boundary_hops: 1,
        }
    }
}

/// The entries of a leap-seconds.list (IERS/NIST format): from each NTP
/// time on, TAI less UTC.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LeapTable {
    /// (Unix seconds, TAI-UTC), in file order.
    pub entries: Vec<(i64, i16)>,
    /// When the file stops being valid (its `#@` line), Unix seconds.
    pub expires: Option<i64>,
}

impl LeapTable {
    /// Reads the file's text; comment lines (`#`) are skipped.
    pub fn parse(text: &str) -> LeapTable {
        let mut entries: Vec<(i64, i16)> = text
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter_map(|l| {
                let mut w = l.split_whitespace();
                let ntp: i64 = w.next()?.parse().ok()?;
                let off: i16 = w.next()?.parse().ok()?;
                Some((ntp - NTP_TO_UNIX, off))
            })
            .collect();
        entries.sort_by_key(|e| e.0);
        let expires = text.lines().find_map(|l| {
            let rest = l.trim_start().strip_prefix("#@")?;
            let ntp: i64 = rest.split_whitespace().next()?.parse().ok()?;
            Some(ntp - NTP_TO_UNIX)
        });
        LeapTable { entries, expires }
    }

    /// True when the file states an expiry and `unix` is past it: a leap
    /// second announced after it was written may be missing.
    pub fn expired(&self, unix: i64) -> bool {
        self.expires.is_some_and(|e| unix > e)
    }

    /// True when the file states an expiry that comes within `window`
    /// seconds after `unix` and has not passed yet.
    pub fn expires_within(&self, unix: i64, window: i64) -> bool {
        self.expires
            .is_some_and(|e| e >= unix && e - unix <= window)
    }

    /// TAI less UTC at `unix` seconds (None before the first entry or
    /// with no entries).
    pub fn offset_at(&self, unix: i64) -> Option<i16> {
        self.entries
            .iter()
            .rev()
            .find(|(t, _)| *t <= unix)
            .map(|(_, o)| *o)
    }

    /// What the table gives timePropertiesDS at `unix`: the UTC offset and
    /// the leap flags. A flag is up from 12 hours before the midnight
    /// (UTC) at which its leap second falls until that midnight (IEEE
    /// 1588-2019 9.4). Nothing is known from an expired table, or before
    /// its first entry: no offset, no flags.
    pub fn utc_properties(&self, unix: i64) -> UtcProperties {
        let Some(offset) = self.offset_at(unix).filter(|_| !self.expired(unix)) else {
            return UtcProperties::default();
        };
        let (mut leap61, mut leap59) = (false, false);
        if let Some((at, before, after)) = self.next_after(unix) {
            if at - unix <= LEAP_NOTICE_S {
                leap61 = after > before;
                leap59 = after < before;
            }
        }
        UtcProperties {
            offset: Some(offset),
            leap61,
            leap59,
        }
    }

    /// The next change after `unix`: (Unix seconds it takes effect, the
    /// offset before, the offset after).
    pub fn next_after(&self, unix: i64) -> Option<(i64, i16, i16)> {
        let before = self.offset_at(unix)?;
        self.entries
            .iter()
            .find(|(t, o)| *t > unix && *o != before)
            .map(|(t, o)| (*t, before, *o))
    }
}

/// How long before a leap second its flag is announced: 12 hours (IEEE
/// 1588-2019 9.4).
pub const LEAP_NOTICE_S: i64 = 12 * 3600;

/// The UTC part of timePropertiesDS, from a leap table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UtcProperties {
    /// TAI less UTC, seconds; None when the table does not say.
    pub offset: Option<i16>,
    /// The last minute of this UTC day has 61 seconds.
    pub leap61: bool,
    /// The last minute of this UTC day has 59 seconds.
    pub leap59: bool,
}

/// A PTP port identity: clockIdentity and portNumber.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortIdentity {
    /// clockIdentity.
    pub clock: [u8; 8],
    /// portNumber.
    pub port: u16,
}

impl PortIdentity {
    /// Reads pmc's form, `0a0000.fffe.000001-1`.
    pub fn parse(text: &str) -> Option<PortIdentity> {
        let (clock, port) = text.trim().rsplit_once('-')?;
        let hex: String = clock.chars().filter(|c| *c != '.').collect();
        if hex.len() != 16 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let mut id = [0u8; 8];
        for (i, b) in id.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
        }
        Some(PortIdentity {
            clock: id,
            port: port.parse().ok()?,
        })
    }
}

/// gmLockingStatus for a state (Table 2): 4 locked to GNSS, else 1.
pub fn locking_status(state: State) -> u8 {
    match state {
        State::Locked => 4,
        _ => 1,
    }
}

/// The TLV's values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metadata {
    /// defaultSystemFrameRate.
    pub frame_rate: FrameRate,
    /// gmLockingStatus.
    pub locking_status: u8,
    /// timeAddressFlags (drop frame, colour frame): 0.
    pub time_address_flags: u8,
    /// currentLocalOffset, seconds.
    pub current_local_offset: i32,
    /// jumpSeconds.
    pub jump_seconds: i32,
    /// timeOfNextJump, PTP seconds (48 bits).
    pub time_of_next_jump: u64,
    /// timeOfNextJam (48 bits); 0: no Daily Jam.
    pub time_of_next_jam: u64,
    /// timeOfPreviousJam (48 bits).
    pub time_of_previous_jam: u64,
    /// previousJamLocalOffset.
    pub previous_jam_local_offset: i32,
    /// daylightSaving bits.
    pub daylight_saving: u8,
    /// leapSecondJump bits.
    pub leap_second_jump: u8,
}

impl Metadata {
    /// The values at `unix_now` (UTC seconds) for `state`. None without a
    /// leap table that covers now, or with one past its `#@` expiry:
    /// currentLocalOffset depends on TAI-UTC, and a guessed one, or a
    /// coming leap second the file may not know, is not sent.
    ///
    /// ST 2059-2 6.13.2 changes the values once the grandmaster's PTP
    /// seconds are *greater* than timeOfNextJump, the PTP second after the
    /// leap, which is the change's Unix second plus the new offset. So at
    /// the change's own Unix second the old offset and the jump are still
    /// sent, and from the next second the new offset with no jump: the
    /// table is read at `unix_now - 1`.
    pub fn at(st: &St2059, state: State, leaps: &LeapTable, unix_now: i64) -> Option<Metadata> {
        if leaps.expired(unix_now) {
            return None;
        }
        let passed = unix_now - 1;
        let tai_utc = leaps.offset_at(passed)?;
        let current = st.local_offset_s - i32::from(tai_utc);
        let (jump, next_jump, leap_bit) = match leaps.next_after(passed) {
            // An inserted second raises TAI-UTC by one and lowers
            // currentLocalOffset by one: jumpSeconds -1 (6.13.2). The PTP
            // second after it is the change's Unix time plus the new
            // offset.
            Some((t, before, after)) => (
                i32::from(before) - i32::from(after),
                (t + i64::from(after)).max(0) as u64,
                1,
            ),
            None => (0, 0, 0),
        };
        Some(Metadata {
            frame_rate: st.frame_rate,
            locking_status: locking_status(state),
            time_address_flags: 0,
            current_local_offset: current,
            jump_seconds: jump,
            time_of_next_jump: next_jump,
            time_of_next_jam: 0,
            time_of_previous_jam: 0,
            previous_jam_local_offset: current,
            daylight_saving: 0,
            leap_second_jump: leap_bit,
        })
    }
}

fn put48(out: &mut [u8], v: u64) {
    out.copy_from_slice(&v.to_be_bytes()[2..8]);
}

/// The whole management message (Table 1) with the SM TLV (Table 2).
pub fn encode(
    md: &Metadata,
    source: &PortIdentity,
    domain: u8,
    sequence: u16,
    boundary_hops: u8,
) -> [u8; MESSAGE_LEN] {
    let mut m = [0u8; MESSAGE_LEN];
    // Common header (IEEE 1588-2008 13.3).
    m[0] = 0x0D; // transportSpecific 0, messageType 13 (management)
    m[1] = 0x02; // versionPTP 2
    m[2..4].copy_from_slice(&(MESSAGE_LEN as u16).to_be_bytes());
    m[4] = domain;
    // 5 reserved; 6-7 flagField 0 (multicast); 8-15 correctionField 0;
    // 16-19 reserved.
    m[20..28].copy_from_slice(&source.clock);
    m[28..30].copy_from_slice(&source.port.to_be_bytes());
    m[30..32].copy_from_slice(&sequence.to_be_bytes());
    m[32] = 0x04; // controlField: management
    m[33] = 0x7F; // logMessageInterval: management
                  // Management fields (Table 1).
    m[34..44].fill(0xFF); // targetPortIdentity: all ones
    m[44] = boundary_hops;
    m[45] = boundary_hops;
    m[46] = 0x03; // actionField COMMAND
                  // 47 reserved.
                  // The SM TLV (Table 2), from offset 48.
    let t = &mut m[48..];
    t[0..2].copy_from_slice(&ORGANIZATION_EXTENSION.to_be_bytes());
    t[2..4].copy_from_slice(&48u16.to_be_bytes());
    t[4..7].copy_from_slice(&SMPTE_OUI);
    t[7..10].copy_from_slice(&SUBTYPE);
    t[10..14].copy_from_slice(&md.frame_rate.num.to_be_bytes());
    t[14..18].copy_from_slice(&md.frame_rate.den.to_be_bytes());
    t[18] = md.locking_status;
    t[19] = md.time_address_flags;
    t[20..24].copy_from_slice(&md.current_local_offset.to_be_bytes());
    t[24..28].copy_from_slice(&md.jump_seconds.to_be_bytes());
    put48(&mut t[28..34], md.time_of_next_jump);
    put48(&mut t[34..40], md.time_of_next_jam);
    put48(&mut t[40..46], md.time_of_previous_jam);
    t[46..50].copy_from_slice(&md.previous_jam_local_offset.to_be_bytes());
    t[50] = md.daylight_saving;
    t[51] = md.leap_second_jump;
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_leap_flags_are_up_for_the_twelve_hours_before_a_leap() {
        // A made-up table: 37 s, then a positive leap at the end of
        // 2027-06-30 (Unix 1814400000 is 2027-07-01 00:00:00 UTC), then a
        // negative one a year on. Valid until 2030.
        let leap = 1_814_400_000i64;
        let next = leap + 365 * 86_400;
        let text = format!(
            "#@\t{}\n3692217600\t37\n{}\t38\n{}\t37\n",
            1_893_456_000i64 + NTP_TO_UNIX,
            leap + NTP_TO_UNIX,
            next + NTP_TO_UNIX
        );
        let t = LeapTable::parse(&text);
        let p = |unix| t.utc_properties(unix);
        // A day before: nothing yet.
        assert_eq!(
            p(leap - 86_400),
            UtcProperties {
                offset: Some(37),
                leap61: false,
                leap59: false
            }
        );
        // More than 12 h before: not yet (IEEE 1588-2019 9.4).
        assert!(!p(leap - 43_201).leap61);
        // From 12 h before to the last second: leap61, offset still 37.
        assert_eq!(
            p(leap - 43_200),
            UtcProperties {
                offset: Some(37),
                leap61: true,
                leap59: false
            }
        );
        assert_eq!(
            p(leap - 1),
            UtcProperties {
                offset: Some(37),
                leap61: true,
                leap59: false
            }
        );
        // At the new day: the new offset, the flag down.
        assert_eq!(
            p(leap),
            UtcProperties {
                offset: Some(38),
                leap61: false,
                leap59: false
            }
        );
        // A negative leap second raises leap59.
        assert_eq!(
            p(next - 3600),
            UtcProperties {
                offset: Some(38),
                leap61: false,
                leap59: true
            }
        );
        assert_eq!(
            p(next),
            UtcProperties {
                offset: Some(37),
                leap61: false,
                leap59: false
            }
        );
        // Past the file's expiry, or before its first entry, or with no
        // table: nothing is known, and nothing is claimed.
        let none = UtcProperties {
            offset: None,
            leap61: false,
            leap59: false,
        };
        assert_eq!(p(1_893_456_001), none);
        assert_eq!(p(0), none);
        assert_eq!(LeapTable::default().utc_properties(leap - 10), none);
        // An expired table says nothing of a leap it lists.
        let expired = LeapTable::parse(&format!(
            "#@\t{}\n3692217600\t37\n{}\t38\n",
            leap - 50_000 + NTP_TO_UNIX,
            leap + NTP_TO_UNIX
        ));
        assert_eq!(expired.utc_properties(leap - 10), none);
    }
    use std::time::Duration;

    const LEAPS: &str =
        "#$\t 3676924800\n2272060800\t10\t# 1 Jan 1972\n3692217600\t37\t# 1 Jan 2017\n";

    #[test]
    fn frame_rates_in_lowest_terms() {
        assert_eq!(
            FrameRate::parse("30000/1001"),
            Some(FrameRate {
                num: 30000,
                den: 1001
            })
        );
        assert_eq!(
            FrameRate::parse("50/2"),
            Some(FrameRate { num: 25, den: 1 })
        );
        assert_eq!(FrameRate::parse("25"), Some(FrameRate { num: 25, den: 1 }));
        assert_eq!(FrameRate::parse("0/1"), None);
        assert_eq!(FrameRate::parse("25/0"), None);
        assert_eq!(FrameRate::parse("x"), None);
        assert_eq!(
            FrameRate::parse("60000/1001").unwrap().to_string(),
            "60000/1001"
        );
    }

    #[test]
    fn port_identities_from_pmc() {
        let p = PortIdentity::parse("0a0000.fffe.000001-1").unwrap();
        assert_eq!(p.clock, [0x0a, 0, 0, 0xff, 0xfe, 0, 0, 0x01]);
        assert_eq!(p.port, 1);
        assert_eq!(PortIdentity::parse("0a0000.fffe.00001-1"), None);
        assert_eq!(PortIdentity::parse("0a0000.fffe.000001"), None);
        assert_eq!(PortIdentity::parse("0a0000.fffe.00000g-1"), None);
    }

    #[test]
    fn the_leap_table() {
        let l = LeapTable::parse(LEAPS);
        let jan_2027 = 1_798_761_600; // 2027-01-01 00:00 UTC, Unix
        assert_eq!(l.offset_at(jan_2027), Some(37));
        assert_eq!(l.offset_at(0), None);
        assert_eq!(l.next_after(jan_2027), None);
        // A made-up future leap second, to test the jump.
        let future = format!("{LEAPS}4102444800\t38\t# made up\n");
        let l = LeapTable::parse(&future);
        let t = 4_102_444_800 - NTP_TO_UNIX;
        assert_eq!(l.next_after(jan_2027), Some((t, 37, 38)));
        assert_eq!(l.offset_at(t), Some(38));
        assert_eq!(l.offset_at(t - 1), Some(37));
    }

    #[test]
    fn metadata_values() {
        let st = St2059 {
            local_offset_s: -5 * 3600,
            ..St2059::default()
        };
        let now = 1_798_761_600;
        let l = LeapTable::parse(LEAPS);
        let md = Metadata::at(&st, State::Locked, &l, now).unwrap();
        // The standard's own form: Local Time UTC-5 with TAI-UTC 37.
        assert_eq!(md.current_local_offset, -18037);
        assert_eq!(md.previous_jam_local_offset, -18037);
        assert_eq!(md.locking_status, 4);
        assert_eq!(
            (md.jump_seconds, md.time_of_next_jump, md.leap_second_jump),
            (0, 0, 0)
        );
        let h = Metadata::at(&st, State::Holdover(Duration::from_secs(5)), &l, now).unwrap();
        assert_eq!(h.locking_status, 1);
        assert_eq!(locking_status(State::FreeRunning), 1);
        assert_eq!(locking_status(State::Degraded(Duration::ZERO)), 1);
        // A leap second ahead: jumpSeconds -1 and the PTP second after it.
        let l2 = LeapTable::parse(&format!("{LEAPS}4102444800\t38\n"));
        let md = Metadata::at(&st, State::Locked, &l2, now).unwrap();
        assert_eq!(md.jump_seconds, -1);
        assert_eq!(md.leap_second_jump, 1);
        assert_eq!(
            md.time_of_next_jump,
            (4_102_444_800 - NTP_TO_UNIX + 38) as u64
        );
        // At the change's own Unix second (PTP second == timeOfNextJump):
        // not yet passed, the old values still go out.
        let t = 4_102_444_800 - NTP_TO_UNIX;
        let at_t = Metadata::at(&st, State::Locked, &l2, t).unwrap();
        assert_eq!((at_t.current_local_offset, at_t.jump_seconds), (-18037, -1));
        assert_eq!(at_t.time_of_next_jump, (t + 38) as u64);
        // One second later (PTP seconds greater than timeOfNextJump): moved.
        let after_t = Metadata::at(&st, State::Locked, &l2, t + 1).unwrap();
        assert_eq!(
            (after_t.current_local_offset, after_t.jump_seconds),
            (-18038, 0)
        );
        assert_eq!(after_t.leap_second_jump, 0);
        // Past it: the offset has moved and nothing is signalled.
        let after = 4_102_444_800 - NTP_TO_UNIX + 10;
        let md = Metadata::at(&st, State::Locked, &l2, after).unwrap();
        assert_eq!(md.current_local_offset, -18038);
        assert_eq!(md.jump_seconds, 0);
        // An expired file (its #@ line, NTP 3960057600 = 2025-06-28): not
        // trusted, not sent.
        let expiring = LeapTable::parse(&format!("#@\t3960057600\n{LEAPS}"));
        assert_eq!(expiring.expires, Some(3_960_057_600 - NTP_TO_UNIX));
        assert!(expiring.expired(now));
        assert!(Metadata::at(&st, State::Locked, &expiring, now).is_none());
        let fresh = LeapTable::parse(&format!("#@\t4102444800\n{LEAPS}"));
        assert!(!fresh.expired(now));
        assert!(Metadata::at(&st, State::Locked, &fresh, now).is_some());
        // No leap table: not sent.
        assert!(Metadata::at(&st, State::Locked, &LeapTable::default(), now).is_none());
    }

    #[test]
    fn the_message_layout_of_tables_1_and_2() {
        let st = St2059::default();
        let l = LeapTable::parse(&format!("{LEAPS}4102444800\t38\n"));
        let md = Metadata::at(&st, State::Locked, &l, 1_798_761_600).unwrap();
        let src = PortIdentity::parse("0a0000.fffe.000001-1").unwrap();
        let m = encode(&md, &src, 127, 0x1234, 1);
        assert_eq!(m.len(), 100);
        assert_eq!(m[0] & 0x0F, 13);
        assert_eq!(m[1] & 0x0F, 2);
        assert_eq!(u16::from_be_bytes([m[2], m[3]]), 100);
        assert_eq!(m[4], 127);
        assert_eq!(&m[20..30], &[0x0a, 0, 0, 0xff, 0xfe, 0, 0, 1, 0, 1]);
        assert_eq!(u16::from_be_bytes([m[30], m[31]]), 0x1234);
        assert_eq!((m[32], m[33]), (0x04, 0x7F));
        assert!(m[34..44].iter().all(|b| *b == 0xFF));
        assert_eq!((m[44], m[45], m[46] & 0x0F, m[47]), (1, 1, 3, 0));
        // The TLV: type, length 48, SMPTE OUI (also the "managementId"
        // octets 0x6897 that Note 1 warns of), subtype 1.
        let t = &m[48..];
        assert_eq!(&t[0..4], &[0x00, 0x03, 0x00, 48]);
        assert_eq!(&t[4..10], &[0x68, 0x97, 0xE8, 0x00, 0x00, 0x01]);
        // The standard's example coding of 30000/1001.
        assert_eq!(&t[10..18], &[0, 0, 0x75, 0x30, 0, 0, 0x03, 0xe9]);
        assert_eq!(t[18], 4);
        assert_eq!(i32::from_be_bytes([t[20], t[21], t[22], t[23]]), -37);
        assert_eq!(i32::from_be_bytes([t[24], t[25], t[26], t[27]]), -1);
        let mut j = [0u8; 8];
        j[2..].copy_from_slice(&t[28..34]);
        assert_eq!(u64::from_be_bytes(j), md.time_of_next_jump);
        assert!(t[34..46].iter().all(|b| *b == 0));
        assert_eq!(i32::from_be_bytes([t[46], t[47], t[48], t[49]]), -37);
        assert_eq!((t[50], t[51]), (0, 1));
        // 4 octets of type and length, then lengthField's 48.
        assert_eq!(t.len(), 52);
    }
}
