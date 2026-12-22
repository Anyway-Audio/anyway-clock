// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Reference clocks the daemon reads itself: a network card's clock
//! (`/dev/ptpN`) and a pulse per second (`/dev/ppsN`).
//!
//! Each is read on a thread of its own, which holds nothing while it
//! reads: a driver may keep a reading waiting for as long as it likes. A
//! device that does not open or stops working is tried again every
//! [`RETRY_S`]; the rest of the daemon goes on without it, and the clock
//! is a candidate no longer once it has been silent for eight intervals.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use anyway_ntp::packet::ReferenceId;

/// How long after a failure a device is opened again, s.
pub const RETRY_S: u64 = 10;

/// A device to read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Device {
    /// A PHC.
    Phc {
        /// `/dev/ptpN`, or a link to it.
        path: PathBuf,
        /// Readings each sample is the best of.
        samples: usize,
        /// Whether the card's clock is on TAI (else on UTC).
        tai: bool,
    },
    /// A kernel PPS source.
    Pps {
        /// `/dev/ppsN`, or a link to it.
        path: PathBuf,
        /// Whether the "clear" edge marks the second (else "assert").
        clear: bool,
    },
}

/// A reference clock read here.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceConfig {
    /// The reference clock it feeds.
    pub reference_id: ReferenceId,
    /// What to read.
    pub device: Device,
    /// How far the reference itself may be from UTC, s: whoever sets the
    /// daemon up answers for it, since reading the device does not show it.
    pub error_s: f64,
    /// Seconds between readings (a pulse comes when it comes).
    pub interval_s: f64,
}

/// One thing read, against the system clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    /// A full time.
    Time {
        /// The system clock, ns since 1970.
        sys_ns: i64,
        /// The reference at the same instant, ns since 1970.
        ref_ns: i64,
        /// Whether that is on TAI.
        tai: bool,
        /// The width of the reading, ns: the two may be half of it apart.
        window_ns: i64,
    },
    /// The start of a second.
    Pulse {
        /// The system clock at it, ns since 1970.
        sys_ns: i64,
    },
}

/// Takes one reading; `None` when none came in time.
pub type Read = Box<dyn FnMut() -> io::Result<Option<Taken>> + Send>;

/// How long a pulse is waited for: two seconds less a little, so that one
/// missing is noticed.
const PULSE_WAIT: Duration = Duration::from_millis(1_900);

/// Opens `device`.
#[cfg(target_os = "linux")]
pub fn open(device: &Device) -> io::Result<Read> {
    use anyway_clock_discipline::phc::PhcReader;
    use anyway_clock_discipline::pps::{Edge, PpsReader};
    match device {
        Device::Phc { path, samples, tai } => {
            let mut reader = PhcReader::open(path, *samples)?;
            let tai = *tai;
            Ok(Box::new(move || {
                let r = reader.read()?;
                Ok(Some(Taken::Time {
                    sys_ns: r.sys_ns,
                    ref_ns: r.phc_ns,
                    tai,
                    window_ns: r.window_ns,
                }))
            }))
        }
        Device::Pps { path, clear } => {
            let edge = if *clear { Edge::Clear } else { Edge::Assert };
            let mut reader = PpsReader::open(path, edge)?;
            Ok(Box::new(move || {
                let pulse = reader.next(PULSE_WAIT)?;
                Ok(pulse.map(|p| Taken::Pulse { sys_ns: p.sys_ns }))
            }))
        }
    }
}

/// Opens `device`.
#[cfg(not(target_os = "linux"))]
pub fn open(_device: &Device) -> io::Result<Read> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "a refclock's device: Linux only",
    ))
}
