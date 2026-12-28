// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! linuxptp's management client, `pmc`: its text output parsed into the
//! data sets this crate reads, and the one SET it makes (priority1).
//!
//! `pmc` prints each response as a header line
//! (`<port identity> seq N RESPONSE MANAGEMENT <ID>`) and then one
//! `name value` field per line, indented by two tabs. A refused request is
//! `RESPONSE MANAGEMENT_ERROR_STATUS`. When nobody answers, pmc still exits
//! 0 and prints only `sending: ...`, so a missing response is an error here,
//! not an empty answer.

use std::fmt;

use crate::run::{self, Command};

/// One management response: its management ID and its fields in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// The management ID, e.g. `PARENT_DATA_SET`.
    pub id: String,
    /// `(name, value)` pairs, values as printed.
    pub fields: Vec<(String, String)>,
}

impl Response {
    /// The value of the field `name`, if present.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn need(&self, name: &str) -> Result<&str, Error> {
        self.get(name).ok_or_else(|| Error::MissingField {
            id: self.id.clone(),
            field: name.to_string(),
        })
    }

    fn need_u8(&self, name: &str) -> Result<u8, Error> {
        let v = self.need(name)?;
        parse_uint(v)
            .and_then(|n| u8::try_from(n).ok())
            .ok_or_else(|| self.bad(name, v))
    }

    fn need_u16(&self, name: &str) -> Result<u16, Error> {
        let v = self.need(name)?;
        parse_uint(v)
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| self.bad(name, v))
    }

    fn need_i64(&self, name: &str) -> Result<i64, Error> {
        let v = self.need(name)?;
        v.parse::<i64>().map_err(|_| self.bad(name, v))
    }

    fn need_i8(&self, name: &str) -> Result<i8, Error> {
        let v = self.need(name)?;
        v.parse::<i8>().map_err(|_| self.bad(name, v))
    }

    fn need_bool(&self, name: &str) -> Result<bool, Error> {
        match self.need(name)? {
            "true" | "1" => Ok(true),
            "false" | "0" => Ok(false),
            v => Err(self.bad(name, v)),
        }
    }

    fn bad(&self, name: &str, value: &str) -> Error {
        Error::BadField {
            id: self.id.clone(),
            field: name.to_string(),
            value: value.to_string(),
        }
    }
}

/// A decimal or `0x` hexadecimal unsigned number, as pmc prints them.
pub fn parse_uint(text: &str) -> Option<u64> {
    let t = text.trim();
    match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => t.parse().ok(),
    }
}

/// What can go wrong reading pmc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// pmc could not be run, or did not finish in time.
    Run(String),
    /// No response came for a request: ptp4l is not running, or the socket
    /// is wrong, or the domain does not match.
    NoAnswer(String),
    /// ptp4l refused the request (MANAGEMENT_ERROR_STATUS): a SET on the
    /// read-only socket, or a value out of range.
    Refused(String),
    /// A field the data set must carry is missing.
    MissingField {
        /// The management ID.
        id: String,
        /// The field.
        field: String,
    },
    /// A field could not be read as its type.
    BadField {
        /// The management ID.
        id: String,
        /// The field.
        field: String,
        /// Its text.
        value: String,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Run(e) => write!(f, "pmc: {e}"),
            Error::NoAnswer(id) => write!(
                f,
                "no answer from ptp4l to {id} (is ptp4l running, and are the socket and domain right?)"
            ),
            Error::Refused(id) => write!(
                f,
                "ptp4l refused {id} (a SET needs the read-write socket and root)"
            ),
            Error::MissingField { id, field } => write!(f, "{id} has no {field}"),
            Error::BadField { id, field, value } => {
                write!(f, "{id} {field}: cannot read {value:?}")
            }
        }
    }
}

impl std::error::Error for Error {}

/// A parsed reply: the responses, and the IDs that came back refused.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reply {
    /// The responses, in order.
    pub responses: Vec<Response>,
    /// How many MANAGEMENT_ERROR_STATUS responses came back.
    pub refused: usize,
    /// The requests pmc says it sent (`sending: GET X` gives `GET X`).
    pub sent: Vec<String>,
}

impl Reply {
    /// The first response with management ID `id`.
    pub fn find(&self, id: &str) -> Option<&Response> {
        self.responses.iter().find(|r| r.id == id)
    }
}

/// Parses pmc's output.
pub fn parse(text: &str) -> Reply {
    let mut reply = Reply::default();
    let mut current: Option<Response> = None;
    for line in text.lines() {
        if let Some(sent) = line.strip_prefix("sending: ") {
            reply.sent.push(sent.trim().to_string());
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        if let Some(pos) = words.iter().position(|w| *w == "RESPONSE") {
            if let Some(r) = current.take() {
                reply.responses.push(r);
            }
            match words.get(pos + 1) {
                Some(&"MANAGEMENT") => {
                    if let Some(id) = words.get(pos + 2) {
                        current = Some(Response {
                            id: (*id).to_string(),
                            fields: Vec::new(),
                        });
                    }
                }
                Some(&"MANAGEMENT_ERROR_STATUS") => reply.refused += 1,
                _ => {}
            }
            continue;
        }
        // A field line: indented, a name and a value.
        if line.starts_with('\t') || line.starts_with(' ') {
            if let (Some(r), [name, rest @ ..]) = (current.as_mut(), words.as_slice()) {
                if !rest.is_empty() {
                    r.fields.push(((*name).to_string(), rest.join(" ")));
                }
            }
        }
    }
    if let Some(r) = current.take() {
        reply.responses.push(r);
    }
    reply
}

/// A port state, as ptp4l names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortState {
    /// INITIALIZING
    Initializing,
    /// FAULTY
    Faulty,
    /// DISABLED
    Disabled,
    /// LISTENING
    Listening,
    /// PRE_TIME_TRANSMITTER
    PreLeader,
    /// TIME_TRANSMITTER
    Leader,
    /// PASSIVE
    Passive,
    /// UNCALIBRATED
    Uncalibrated,
    /// TIME_RECEIVER
    Follower,
    /// GRAND_MASTER (ptp4l's name when it leads as the only port)
    GrandMaster,
}

impl PortState {
    /// Every state, in metric order.
    pub const ALL: [PortState; 10] = [
        PortState::Initializing,
        PortState::Faulty,
        PortState::Disabled,
        PortState::Listening,
        PortState::PreLeader,
        PortState::Leader,
        PortState::Passive,
        PortState::Uncalibrated,
        PortState::Follower,
        PortState::GrandMaster,
    ];

    /// Reads ptp4l's name, old or new terms.
    pub fn parse(text: &str) -> Option<PortState> {
        Some(match text {
            "INITIALIZING" => PortState::Initializing,
            "FAULTY" => PortState::Faulty,
            "DISABLED" => PortState::Disabled,
            "LISTENING" => PortState::Listening,
            "PRE_MASTER" | "PRE_TIME_TRANSMITTER" => PortState::PreLeader,
            "MASTER" | "TIME_TRANSMITTER" => PortState::Leader,
            "PASSIVE" => PortState::Passive,
            "UNCALIBRATED" => PortState::Uncalibrated,
            "SLAVE" | "TIME_RECEIVER" => PortState::Follower,
            "GRAND_MASTER" => PortState::GrandMaster,
            _ => return None,
        })
    }

    /// A lower-case name for labels.
    pub fn label(self) -> &'static str {
        match self {
            PortState::Initializing => "initializing",
            PortState::Faulty => "faulty",
            PortState::Disabled => "disabled",
            PortState::Listening => "listening",
            PortState::PreLeader => "pre_leader",
            PortState::Leader => "leader",
            PortState::Passive => "passive",
            PortState::Uncalibrated => "uncalibrated",
            PortState::Follower => "follower",
            PortState::GrandMaster => "grandmaster",
        }
    }

    /// True when the port sends time (TIME_TRANSMITTER, GRAND_MASTER).
    pub fn leads(self) -> bool {
        matches!(self, PortState::Leader | PortState::GrandMaster)
    }
}

impl fmt::Display for PortState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A clock quality and priorities as a data set carries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockQuality {
    /// clockClass
    pub class: u8,
    /// clockAccuracy
    pub accuracy: u8,
    /// offsetScaledLogVariance
    pub variance: u16,
}

/// PARENT_DATA_SET: the leader this clock follows (itself while it leads).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentDataSet {
    /// parentPortIdentity
    pub parent_port: String,
    /// grandmasterIdentity
    pub gm_identity: String,
    /// grandmasterPriority1
    pub gm_priority1: u8,
    /// grandmasterPriority2
    pub gm_priority2: u8,
    /// gm.ClockClass, gm.ClockAccuracy, gm.OffsetScaledLogVariance
    pub gm_quality: ClockQuality,
}

impl ParentDataSet {
    /// Reads the response.
    pub fn from_response(r: &Response) -> Result<Self, Error> {
        Ok(ParentDataSet {
            parent_port: r.need("parentPortIdentity")?.to_string(),
            gm_identity: r.need("grandmasterIdentity")?.to_string(),
            gm_priority1: r.need_u8("grandmasterPriority1")?,
            gm_priority2: r.need_u8("grandmasterPriority2")?,
            gm_quality: ClockQuality {
                class: r.need_u8("gm.ClockClass")?,
                accuracy: r.need_u8("gm.ClockAccuracy")?,
                variance: r.need_u16("gm.OffsetScaledLogVariance")?,
            },
        })
    }
}

/// TIME_STATUS_NP: linuxptp's view of the offset to the leader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeStatus {
    /// The offset, nanoseconds (`master_offset` in linuxptp's answer): this
    /// clock less the leader's.
    pub leader_offset_ns: i64,
    /// gmPresent: a leader other than this clock is followed.
    pub gm_present: bool,
    /// gmIdentity
    pub gm_identity: String,
}

impl TimeStatus {
    /// Reads the response.
    pub fn from_response(r: &Response) -> Result<Self, Error> {
        Ok(TimeStatus {
            leader_offset_ns: r.need_i64("master_offset")?,
            gm_present: r.need_bool("gmPresent")?,
            gm_identity: r.need("gmIdentity")?.to_string(),
        })
    }
}

/// PORT_DATA_SET of the first port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortDataSet {
    /// portIdentity
    pub port_identity: String,
    /// portState
    pub state: PortState,
    /// logAnnounceInterval
    pub log_announce_interval: i8,
    /// logSyncInterval
    pub log_sync_interval: i8,
    /// logMinDelayReqInterval
    pub log_min_delay_req_interval: i8,
    /// announceReceiptTimeout
    pub announce_receipt_timeout: u8,
    /// delayMechanism (1 E2E, 2 P2P)
    pub delay_mechanism: u8,
}

impl PortDataSet {
    /// Reads the response.
    pub fn from_response(r: &Response) -> Result<Self, Error> {
        let state_text = r.need("portState")?;
        Ok(PortDataSet {
            port_identity: r.need("portIdentity")?.to_string(),
            state: PortState::parse(state_text).ok_or_else(|| r.bad("portState", state_text))?,
            log_announce_interval: r.need_i8("logAnnounceInterval")?,
            log_sync_interval: r.need_i8("logSyncInterval")?,
            log_min_delay_req_interval: r.need_i8("logMinDelayReqInterval")?,
            announce_receipt_timeout: r.need_u8("announceReceiptTimeout")?,
            delay_mechanism: r.need_u8("delayMechanism")?,
        })
    }
}

/// DEFAULT_DATA_SET: this clock's own announced dataset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultDataSet {
    /// clockIdentity
    pub clock_identity: String,
    /// domainNumber
    pub domain: u8,
    /// priority1 in force
    pub priority1: u8,
    /// priority2 in force
    pub priority2: u8,
    /// The quality announced
    pub quality: ClockQuality,
    /// Whether the clock only follows (linuxptp's `slaveOnly` key)
    pub follow_only: bool,
}

impl DefaultDataSet {
    /// Reads the response.
    pub fn from_response(r: &Response) -> Result<Self, Error> {
        Ok(DefaultDataSet {
            clock_identity: r.need("clockIdentity")?.to_string(),
            domain: r.need_u8("domainNumber")?,
            priority1: r.need_u8("priority1")?,
            priority2: r.need_u8("priority2")?,
            quality: ClockQuality {
                class: r.need_u8("clockClass")?,
                accuracy: r.need_u8("clockAccuracy")?,
                variance: r.need_u16("offsetScaledLogVariance")?,
            },
            follow_only: r.need_bool("slaveOnly")?,
        })
    }
}

/// The data sets `status` reads, each on its own so one bad data set
/// does not hide the others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// PARENT_DATA_SET
    pub parent: Result<ParentDataSet, Error>,
    /// TIME_STATUS_NP
    pub time: Result<TimeStatus, Error>,
    /// PORT_DATA_SET
    pub port: Result<PortDataSet, Error>,
    /// DEFAULT_DATA_SET
    pub default: Result<DefaultDataSet, Error>,
    /// GRANDMASTER_SETTINGS_NP: everything it announces as a grandmaster,
    /// the UTC offset and leap flags included.
    pub grandmaster: Result<GrandmasterSettings, Error>,
}

/// The management IDs a snapshot asks for, in order.
pub const SNAPSHOT_IDS: [&str; 5] = [
    "PARENT_DATA_SET",
    "TIME_STATUS_NP",
    "PORT_DATA_SET",
    "DEFAULT_DATA_SET",
    "GRANDMASTER_SETTINGS_NP",
];

impl Snapshot {
    /// Reads a snapshot from pmc's output for the GETs.
    pub fn from_reply(reply: &Reply) -> Snapshot {
        fn one<T>(
            reply: &Reply,
            id: &str,
            f: fn(&Response) -> Result<T, Error>,
        ) -> Result<T, Error> {
            match reply.find(id) {
                Some(r) => f(r),
                None => Err(Error::NoAnswer(id.to_string())),
            }
        }
        Snapshot {
            parent: one(reply, "PARENT_DATA_SET", ParentDataSet::from_response),
            time: one(reply, "TIME_STATUS_NP", TimeStatus::from_response),
            port: one(reply, "PORT_DATA_SET", PortDataSet::from_response),
            default: one(reply, "DEFAULT_DATA_SET", DefaultDataSet::from_response),
            grandmaster: one(
                reply,
                "GRANDMASTER_SETTINGS_NP",
                GrandmasterSettings::from_response,
            ),
        }
    }

    /// True when this clock leads: the grandmaster named is its own identity.
    pub fn leading(&self) -> Option<bool> {
        match (&self.parent, &self.default) {
            (Ok(p), Ok(d)) => Some(p.gm_identity == d.clock_identity),
            _ => None,
        }
    }
}

/// What talks to ptp4l. The real one runs pmc; tests use a recording fake.
pub trait Management {
    /// The GETs of a snapshot.
    fn snapshot(&self) -> Snapshot;
    /// `SET PRIORITY1 value`. Ok when ptp4l answered with the new value.
    fn set_priority1(&self, value: u8) -> Result<(), Error>;
    /// `SET GRANDMASTER_SETTINGS_NP ...`, the quality a grandmaster announces.
    fn set_grandmaster_settings(&self, settings: &GrandmasterSettings) -> Result<(), Error>;
}

/// GRANDMASTER_SETTINGS_NP, whole: what ptp4l announces as a grandmaster
/// (its clockQuality and timePropertiesDS, IEEE 1588-2019 8.2.1.3 and
/// 8.2.4). Read with GET and written with SET.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrandmasterSettings {
    /// The quality to announce.
    pub quality: ClockQuality,
    /// currentUtcOffset, seconds (TAI less UTC).
    pub utc_offset: i16,
    /// leap61: the last minute of this UTC day has 61 seconds.
    pub leap61: bool,
    /// leap59: the last minute of this UTC day has 59 seconds.
    pub leap59: bool,
    /// currentUtcOffsetValid
    pub utc_offset_valid: bool,
    /// ptpTimescale: the time is on the PTP timescale (TAI), not an
    /// arbitrary one.
    pub ptp_timescale: bool,
    /// timeTraceable
    pub time_traceable: bool,
    /// frequencyTraceable
    pub frequency_traceable: bool,
    /// timeSource (0x20 GNSS, 0xA0 internal oscillator)
    pub time_source: u8,
}

impl GrandmasterSettings {
    /// What a clock that can show nothing announces, and what ptp4l
    /// starts with from the rendered config: class 248, accuracy unknown,
    /// `variance` (the config's), an arbitrary timescale, nothing
    /// traceable, the UTC offset not valid, internal oscillator.
    pub fn startup(variance: u16) -> GrandmasterSettings {
        GrandmasterSettings {
            quality: ClockQuality {
                class: 248,
                accuracy: 0xfe,
                variance,
            },
            utc_offset: 37,
            leap61: false,
            leap59: false,
            utc_offset_valid: false,
            ptp_timescale: false,
            time_traceable: false,
            frequency_traceable: false,
            time_source: 0xa0,
        }
    }

    /// Reads a GET's or a SET's response.
    pub fn from_response(r: &Response) -> Result<Self, Error> {
        let offset = r.need("currentUtcOffset")?;
        Ok(GrandmasterSettings {
            quality: ClockQuality {
                class: r.need_u8("clockClass")?,
                accuracy: r.need_u8("clockAccuracy")?,
                variance: r.need_u16("offsetScaledLogVariance")?,
            },
            utc_offset: offset
                .parse::<i16>()
                .map_err(|_| r.bad("currentUtcOffset", offset))?,
            leap61: r.need_bool("leap61")?,
            leap59: r.need_bool("leap59")?,
            utc_offset_valid: r.need_bool("currentUtcOffsetValid")?,
            ptp_timescale: r.need_bool("ptpTimescale")?,
            time_traceable: r.need_bool("timeTraceable")?,
            frequency_traceable: r.need_bool("frequencyTraceable")?,
            time_source: r.need_u8("timeSource")?,
        })
    }

    /// The pmc command text.
    pub fn command(&self) -> String {
        format!(
            "SET GRANDMASTER_SETTINGS_NP clockClass {} clockAccuracy 0x{:02x} offsetScaledLogVariance 0x{:04x} currentUtcOffset {} leap61 {} leap59 {} currentUtcOffsetValid {} ptpTimescale {} timeTraceable {} frequencyTraceable {} timeSource 0x{:02x}",
            self.quality.class,
            self.quality.accuracy,
            self.quality.variance,
            self.utc_offset,
            u8::from(self.leap61),
            u8::from(self.leap59),
            u8::from(self.utc_offset_valid),
            u8::from(self.ptp_timescale),
            u8::from(self.time_traceable),
            u8::from(self.frequency_traceable),
            self.time_source,
        )
    }
}

/// Runs the `pmc` program over ptp4l's Unix domain sockets.
#[derive(Debug, Clone)]
pub struct Pmc {
    /// The pmc program.
    pub program: String,
    /// ptp4l's read-only socket (`uds_ro_address`), for GETs. Any user may
    /// use it.
    pub uds_ro: String,
    /// ptp4l's read-write socket (`uds_address`), for SETs. Root only.
    pub uds: String,
    /// The PTP domain ptp4l runs in.
    pub domain: u8,
    /// How long one pmc run may take.
    pub timeout: std::time::Duration,
}

impl Pmc {
    fn run(&self, socket: &str, commands: &[String]) -> Result<Reply, Error> {
        let client = run::ClientSocket::create("pmc", std::path::Path::new(socket))
            .map_err(|e| Error::Run(format!("no place for pmc's own socket: {e}")))?;
        let mut args: Vec<String> = vec![
            "-u".into(),
            "-b".into(),
            "0".into(),
            "-d".into(),
            self.domain.to_string(),
            "-s".into(),
            socket.to_string(),
            "-i".into(),
            client.path().display().to_string(),
        ];
        args.extend(commands.iter().cloned());
        let out = Command::new(&self.program, &args, self.timeout).output();
        drop(client);
        let out = out.map_err(|e| Error::Run(e.to_string()))?;
        Ok(parse(&out))
    }

    fn set(&self, command: String, id: &str) -> Result<(), Error> {
        let reply = self.run(&self.uds, &[command])?;
        if reply.refused > 0 {
            return Err(Error::Refused(id.to_string()));
        }
        if reply.find(id).is_none() {
            return Err(Error::NoAnswer(id.to_string()));
        }
        Ok(())
    }
}

impl Management for Pmc {
    fn snapshot(&self) -> Snapshot {
        let commands: Vec<String> = SNAPSHOT_IDS.iter().map(|id| format!("GET {id}")).collect();
        match self.run(&self.uds_ro, &commands) {
            Ok(reply) => Snapshot::from_reply(&reply),
            Err(e) => Snapshot {
                parent: Err(e.clone()),
                time: Err(e.clone()),
                port: Err(e.clone()),
                default: Err(e.clone()),
                grandmaster: Err(e),
            },
        }
    }

    fn set_priority1(&self, value: u8) -> Result<(), Error> {
        let reply = self.run(&self.uds, &[format!("SET PRIORITY1 {value}")])?;
        if reply.refused > 0 {
            return Err(Error::Refused("PRIORITY1".into()));
        }
        match reply.find("PRIORITY1").and_then(|r| r.get("priority1")) {
            Some(v) if parse_uint(v) == Some(u64::from(value)) => Ok(()),
            Some(v) => Err(Error::BadField {
                id: "PRIORITY1".into(),
                field: "priority1".into(),
                value: v.to_string(),
            }),
            None => Err(Error::NoAnswer("PRIORITY1".into())),
        }
    }

    fn set_grandmaster_settings(&self, settings: &GrandmasterSettings) -> Result<(), Error> {
        self.set(settings.command(), "GRANDMASTER_SETTINGS_NP")
    }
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
    fn a_leading_clock_reads_as_its_own_leader() {
        let s = Snapshot::from_reply(&parse(&fixture("pmc-leading.txt")));
        let parent = s.parent.as_ref().unwrap();
        assert_eq!(parent.gm_identity, "0a0000.fffe.000001");
        assert_eq!(parent.gm_priority1, 128);
        assert_eq!(
            parent.gm_quality,
            ClockQuality {
                class: 248,
                accuracy: 0xfe,
                variance: 0xffff
            }
        );
        let time = s.time.as_ref().unwrap();
        assert!(!time.gm_present);
        assert_eq!(time.leader_offset_ns, 0);
        let port = s.port.as_ref().unwrap();
        assert_eq!(port.state, PortState::Leader);
        assert_eq!(port.log_sync_interval, -3);
        assert_eq!(port.log_announce_interval, 0);
        assert_eq!(port.announce_receipt_timeout, 3);
        assert_eq!(port.delay_mechanism, 1);
        let d = s.default.as_ref().unwrap();
        assert_eq!(d.domain, 110);
        assert_eq!(d.priority1, 128);
        assert!(!d.follow_only);
        assert_eq!(s.leading(), Some(true));
    }

    #[test]
    fn a_following_clock_reads_its_leader_and_offset() {
        let s = Snapshot::from_reply(&parse(&fixture("pmc-following.txt")));
        assert_eq!(s.port.as_ref().unwrap().state, PortState::Follower);
        let t = s.time.as_ref().unwrap();
        assert!(t.gm_present);
        assert_eq!(t.leader_offset_ns, 42);
        assert_eq!(s.parent.as_ref().unwrap().gm_priority1, 249);
        assert_eq!(s.leading(), Some(false));
    }

    #[test]
    fn an_uncalibrated_port_and_a_negative_offset_are_read() {
        let s = Snapshot::from_reply(&parse(&fixture("pmc-uncalibrated.txt")));
        assert_eq!(s.port.as_ref().unwrap().state, PortState::Uncalibrated);
        assert_eq!(s.time.as_ref().unwrap().leader_offset_ns, -197);
        assert_eq!(s.default.as_ref().unwrap().priority1, 250);
    }

    #[test]
    fn no_answer_is_an_error_for_every_data_set() {
        let s = Snapshot::from_reply(&parse(&fixture("pmc-no-answer.txt")));
        assert_eq!(s.port, Err(Error::NoAnswer("PORT_DATA_SET".into())));
        assert!(s.parent.is_err() && s.time.is_err() && s.default.is_err());
        assert_eq!(s.leading(), None);
    }

    #[test]
    fn a_set_answered_and_a_set_refused() {
        let ok = parse(&fixture("pmc-set-priority1.txt"));
        assert_eq!(ok.refused, 0);
        assert_eq!(ok.find("PRIORITY1").unwrap().get("priority1"), Some("1"));
        assert_eq!(ok.sent, vec!["SET PRIORITY1".to_string()]);
        let gm = parse(&fixture("pmc-set-grandmaster.txt"));
        let r = gm.find("GRANDMASTER_SETTINGS_NP").unwrap();
        assert_eq!(r.get("clockClass"), Some("6"));
        assert_eq!(r.get("offsetScaledLogVariance"), Some("0x3bfa"));
        let refused = parse(&fixture("pmc-set-refused.txt"));
        assert_eq!(refused.refused, 1);
        assert!(refused.responses.is_empty());
    }

    #[test]
    fn hex_and_decimal_numbers() {
        assert_eq!(parse_uint("0xfe"), Some(254));
        assert_eq!(parse_uint("0XFFFF"), Some(65535));
        assert_eq!(parse_uint("248"), Some(248));
        assert_eq!(parse_uint("-1"), None);
        assert_eq!(parse_uint("0xzz"), None);
    }

    #[test]
    fn new_and_old_port_state_names() {
        assert_eq!(
            PortState::parse("TIME_TRANSMITTER"),
            Some(PortState::Leader)
        );
        assert_eq!(PortState::parse("TIME_RECEIVER"), Some(PortState::Follower));
        assert_eq!(PortState::parse("SLAVE"), Some(PortState::Follower));
        assert_eq!(PortState::parse("BOGUS"), None);
        assert!(PortState::GrandMaster.leads());
        assert!(!PortState::Passive.leads());
    }

    #[test]
    fn a_field_out_of_range_is_named() {
        let text = "\tx-0 seq 0 RESPONSE MANAGEMENT DEFAULT_DATA_SET \n\t\tpriority1 300\n";
        let reply = parse(text);
        let e = DefaultDataSet::from_response(reply.find("DEFAULT_DATA_SET").unwrap());
        assert!(matches!(e, Err(Error::MissingField { .. })));
        let r = &reply.responses[0];
        assert!(matches!(
            r.need_u8("priority1"),
            Err(Error::BadField { .. })
        ));
    }

    #[test]
    fn the_grandmaster_settings_are_read_back_whole() {
        let s = Snapshot::from_reply(&parse(&fixture("pmc-leading.txt")));
        assert_eq!(
            s.grandmaster,
            Ok(GrandmasterSettings {
                quality: ClockQuality {
                    class: 248,
                    accuracy: 0xfe,
                    variance: 0xffff
                },
                utc_offset: 37,
                leap61: false,
                leap59: false,
                utc_offset_valid: false,
                ptp_timescale: false,
                time_traceable: false,
                frequency_traceable: false,
                time_source: 0xa0,
            })
        );
        let g = Snapshot::from_reply(&parse(&fixture("pmc-leading-gnss.txt")))
            .grandmaster
            .unwrap();
        assert_eq!(g.quality.class, 6);
        assert!(g.utc_offset_valid && g.ptp_timescale && g.time_traceable);
        assert_eq!(g.time_source, 0x20);
        // What a SET answers reads the same way.
        let set = parse(&fixture("pmc-set-grandmaster.txt"));
        let g = GrandmasterSettings::from_response(set.find("GRANDMASTER_SETTINGS_NP").unwrap())
            .unwrap();
        assert_eq!(g.quality.variance, 0x3bfa);
        // A ptp4l that does not answer it: an error for this data set only.
        let s = Snapshot::from_reply(&parse(&fixture("pmc-following.txt")));
        assert_eq!(
            s.grandmaster,
            Err(Error::NoAnswer("GRANDMASTER_SETTINGS_NP".into()))
        );
        assert!(s.default.is_ok());
        assert_eq!(SNAPSHOT_IDS.len(), 5);
    }

    #[test]
    fn a_leap_second_is_written_into_the_command() {
        let mut s = GrandmasterSettings::startup(0xffff);
        assert_eq!(
            s.command(),
            "SET GRANDMASTER_SETTINGS_NP clockClass 248 clockAccuracy 0xfe offsetScaledLogVariance 0xffff currentUtcOffset 37 leap61 0 leap59 0 currentUtcOffsetValid 0 ptpTimescale 0 timeTraceable 0 frequencyTraceable 0 timeSource 0xa0"
        );
        s.leap61 = true;
        assert!(s.command().contains(" leap61 1 leap59 0 "));
        s.leap61 = false;
        s.leap59 = true;
        assert!(s.command().contains(" leap61 0 leap59 1 "));
    }

    #[test]
    fn the_grandmaster_settings_command_is_written_in_full() {
        let s = GrandmasterSettings {
            quality: ClockQuality {
                class: 6,
                accuracy: 0x21,
                variance: 0x3bfa,
            },
            utc_offset: 37,
            leap61: false,
            leap59: false,
            utc_offset_valid: true,
            ptp_timescale: true,
            time_traceable: true,
            frequency_traceable: true,
            time_source: 0x20,
        };
        assert_eq!(
            s.command(),
            "SET GRANDMASTER_SETTINGS_NP clockClass 6 clockAccuracy 0x21 offsetScaledLogVariance 0x3bfa currentUtcOffset 37 leap61 0 leap59 0 currentUtcOffsetValid 1 ptpTimescale 1 timeTraceable 1 frequencyTraceable 1 timeSource 0x20"
        );
    }
}
