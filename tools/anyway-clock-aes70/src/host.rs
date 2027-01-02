// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The clock as the device core's host: an Anyway device with no stream and
//! no port, whose one setting is its clock role.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyway_clock_core::pin::{self, Role};
use anyway_clock_core::pmc::Snapshot;
use anyway_clock_core::settings::Settings;
use anyway_control_device::model::OcaTime;
use anyway_control_face::numbers::source_kind;
use anyway_control_face::wire::ClockEntry;
use anyway_control_face::{
    Applied, Change, ChangeSource, ClockSettings, ClockStatus, DeviceFacts, DeviceLimits,
    DeviceState, EndpointId, FaceTime, History, Host, Latency, Notice, Ports, ReceiverConfig,
    ReceiverStatus, Refused, SenderConfig, SenderStatus, Source, StreamFacts, TimeSource,
};

use crate::{clock, role};

/// The history kept, in memory: changes of the role and the clock's state.
const HISTORY: usize = 100;

/// At most this many roles are kept in [`BURST_TIME`]: each is a program
/// started and a write to the card, and systemd stops a socket that is
/// asked too often.
const BURST: usize = 5;
const BURST_TIME: Duration = Duration::from_secs(5);

/// Where things are.
#[derive(Debug, Clone)]
pub struct Paths {
    /// The role file `anyway-clock serve` reads.
    pub role: PathBuf,
    /// anyway-clock-role.socket.
    pub role_socket: PathBuf,
}

/// The clock.
pub struct Clock {
    aid: [u8; 16],
    instance: Option<[u8; 16]>,
    name: String,
    paths: Paths,
    settings: Settings,
    started: Instant,
    role: Role,
    role_error: Option<String>,
    entry: ClockEntry,
    said: String,
    asked: VecDeque<Instant>,
    history: History,
    notices: Vec<Notice>,
}

impl Clock {
    /// A clock that has not been looked at yet.
    pub fn new(
        settings: Settings,
        name: String,
        aid: [u8; 16],
        instance: Option<[u8; 16]>,
        paths: Paths,
    ) -> Clock {
        let entry = ClockEntry {
            domain: settings.domain,
            ..ClockEntry::default()
        };
        Clock {
            aid,
            instance,
            name,
            paths,
            settings,
            started: Instant::now(),
            role: Role::Auto,
            role_error: None,
            entry,
            said: String::new(),
            asked: VecDeque::new(),
            history: History::new(HISTORY),
            notices: Vec::new(),
        }
    }

    /// Takes what ptp4l said and reads the role kept. True when there is
    /// something to tell the controllers.
    pub fn look(&mut self, snapshot: &Snapshot) -> bool {
        let first = self.said.is_empty();
        let entry = clock::entry(
            snapshot,
            self.settings.domain,
            self.settings.policy.lock_limit_ns,
        );
        if clock::differ(&entry, &self.entry) {
            self.notices.push(Notice::Clock);
        }
        self.entry = entry;
        self.look_at_role(first);
        let line = clock::line(&self.entry);
        if line != self.said {
            self.note(line.clone(), Source::device());
            self.said = line;
        }
        !self.notices.is_empty()
    }

    /// The role kept, read again. `first`: nothing was known to differ from.
    fn look_at_role(&mut self, first: bool) {
        let role = match pin::read_role(&self.paths.role) {
            Ok(r) => {
                self.role_error = None;
                r
            }
            Err(e) => {
                if self.role_error.as_ref() != Some(&e) {
                    eprintln!("anyway-clock-aes70: the role kept did not read, the priority1 announced stands for it: {e}");
                    self.role_error = Some(e);
                }
                clock::role_of(self.entry.own_priority1).unwrap_or(Role::Auto)
            }
        };
        if role != self.role {
            if !first {
                self.note_role(role, Source::device());
            }
            self.role = role;
            self.notices.push(Notice::Clock);
        }
    }

    fn note(&mut self, line: String, source: Source) {
        // The journal says who; the history's readers are told by their role.
        let by = match (&source.peer[..], source.kind) {
            ("", source_kind::DEVICE) => String::new(),
            ("", _) => " (from this machine)".into(),
            (peer, _) => format!(" (from {peer})"),
        };
        eprintln!("anyway-clock-aes70: {line}{by}");
        let now = self.now();
        self.history.push(now, 0, line, source);
        self.notices.push(Notice::History);
    }

    fn note_role(&mut self, to: Role, source: Source) {
        self.note(
            format!(
                "clock role set to {}, was {}",
                clock::role_text(to),
                clock::role_text(self.role)
            ),
            source,
        );
    }

    fn kept(&self) -> ClockSettings {
        ClockSettings {
            domain: self.entry.domain,
            priority1: clock::setting(self.role),
            priority2: self.settings.priority2,
            never_lead: false,
        }
    }

    fn set_clock(&mut self, src: &ChangeSource, want: ClockSettings) -> Result<Applied, Refused> {
        // What is kept now, not at the last look: the machine itself may have
        // changed it since, and "done" is said only for a role that is kept.
        self.look_at_role(self.said.is_empty());
        // The role is all there is to set: the rest must be as it is.
        let kept = self.kept();
        let role = clock::role_of(want.priority1).ok_or(Refused::OutOfRange)?;
        if (ClockSettings {
            priority1: kept.priority1,
            ..want
        }) != kept
        {
            return Err(Refused::OutOfRange);
        }
        if role == self.role && self.role_error.is_none() {
            return Ok(Applied::Done);
        }
        let now = Instant::now();
        while self
            .asked
            .front()
            .is_some_and(|t| now.duration_since(*t) >= BURST_TIME)
        {
            self.asked.pop_front();
        }
        if self.asked.len() >= BURST {
            return Err(Refused::NotYet);
        }
        self.asked.push_back(now);
        role::ask(&self.paths.role_socket, role).map_err(|e| {
            eprintln!("anyway-clock-aes70: the role {role} was not kept: {e}");
            Refused::NotSaved
        })?;
        if role != self.role {
            self.note_role(role, src.source());
            self.role = role;
            self.notices.push(Notice::Clock);
        }
        Ok(Applied::Done)
    }
}

impl Host for Clock {
    fn info(&self) -> DeviceFacts {
        DeviceFacts {
            aid: self.aid,
            caps: 0,
            state: 0,
            boot_counter: 0,
            restart_count: 0,
            uptime_s: self.started.elapsed().as_secs(),
            limits: DeviceLimits {
                max_senders: 0,
                max_receivers: 0,
                max_channels_per_send: 0,
                max_channels_per_receive: 0,
                history_size: HISTORY as u16,
            },
            updating: false,
        }
    }

    fn now(&self) -> FaceTime {
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        FaceTime {
            mono_ms: self.started.elapsed().as_millis() as u64,
            time: OcaTime {
                negative: false,
                seconds: unix.as_secs(),
                nanoseconds: unix.subsec_nanos(),
            },
            source: TimeSource::System,
        }
    }

    fn instance(&self) -> Option<[u8; 16]> {
        self.instance
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn receivers(&self, _: &mut dyn FnMut(EndpointId, &ReceiverConfig, Option<&ReceiverStatus>)) {}

    fn senders(&self, _: &mut dyn FnMut(EndpointId, &SenderConfig, Option<&SenderStatus>)) {}

    fn ports(&self) -> Ports<'_> {
        Ports {
            outputs: &[],
            inputs: &[],
        }
    }

    fn device_states(&self) -> &[DeviceState] {
        &[]
    }

    fn clock(&self) -> Option<ClockStatus> {
        Some(ClockStatus {
            entry: self.entry.clone(),
            settings: self.kept(),
        })
    }

    fn latencies(&self, _: &mut dyn FnMut(EndpointId, Latency)) {}

    fn stream_facts(&self, _: &str) -> Option<StreamFacts> {
        None
    }

    fn apply(
        &mut self,
        _: FaceTime,
        src: &ChangeSource,
        change: Change,
    ) -> Result<Applied, Refused> {
        match change {
            Change::SetClock(want) => self.set_clock(src, want),
            // The name is clock.toml's, and there is nothing else to edit.
            _ => Err(Refused::NotImplemented),
        }
    }

    fn take_notices(&mut self, out: &mut Vec<Notice>) {
        out.append(&mut self.notices);
    }

    fn history(&self) -> &History {
        &self.history
    }
}
