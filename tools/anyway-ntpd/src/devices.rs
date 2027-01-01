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
use std::sync::Mutex;
use std::time::{Duration, Instant};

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

/// How long an open or a read may take before the log says so, s.
pub const HUNG_S: u64 = 10;

/// When the read (or open) of a device that is under way began. The thread
/// that reads cannot say itself that it hangs.
#[derive(Default)]
pub struct Under(Mutex<(Option<Instant>, bool)>);

impl Under {
    fn state(&self) -> std::sync::MutexGuard<'_, (Option<Instant>, bool)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `read`, timed.
    pub fn way<T>(&self, read: impl FnOnce() -> T) -> T {
        self.state().0 = Some(Instant::now());
        let r = read();
        self.state().0 = None;
        r
    }

    /// What to log at `now`: once when it has taken [`HUNG_S`], and once
    /// when it is back.
    pub fn news(&self, now: Instant) -> Option<String> {
        let mut s = self.state();
        let hung =
            s.0.is_some_and(|t| now.saturating_duration_since(t).as_secs() >= HUNG_S);
        if hung == s.1 {
            return None;
        }
        s.1 = hung;
        Some(if hung {
            format!("the device has not answered for {HUNG_S} s: the read hangs in its driver")
        } else {
            "the device answers again".into()
        })
    }
}

/// What the kernel calls the device: a card's clock by its driver
/// (`clock_name`), a pulse by its source (`name`); and where it is on the
/// bus, if it is on one, since two cards of a kind have the same name.
#[cfg(target_os = "linux")]
pub fn name(device: &Device) -> Option<String> {
    let (path, class, file) = match device {
        Device::Phc { path, .. } => (path, "ptp", "clock_name"),
        Device::Pps { path, .. } => (path, "pps", "name"),
    };
    let node = std::fs::canonicalize(path).ok()?;
    let node = node.file_name()?.to_str()?;
    let dir = std::path::Path::new("/sys/class").join(class).join(node);
    let name = std::fs::read_to_string(dir.join(file)).ok()?;
    let at = std::fs::canonicalize(dir.join("device")).ok();
    let at = at.as_ref().and_then(|p| p.file_name()?.to_str());
    Some(named(name.trim(), at))
}

/// A name, and the place on the bus.
fn named(name: &str, at: Option<&str>) -> String {
    at.map_or_else(|| name.to_string(), |at| format!("{name}, {at}"))
}

/// What the kernel calls the device.
#[cfg(not(target_os = "linux"))]
pub fn name(_device: &Device) -> Option<String> {
    None
}

/// What to log of a device that was opened: it is trusted by its path, and
/// `/dev/ptp0` may be another card after a driver was loaded again.
pub fn opened(device: &Device, before: Option<&str>, now: &str) -> Option<String> {
    let (Device::Phc { path, .. } | Device::Pps { path, .. }) = device;
    let path = path.display();
    match before {
        Some(b) if b == now => None,
        None => Some(format!("{path} is \"{now}\"")),
        Some(b) => Some(format!(
            "WARNING: {path} is \"{now}\" now, and was \"{b}\". If that is not the \
             reference, give a link that stays with the device"
        )),
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_that_is_another_one_is_said() {
        let d = Device::Phc {
            path: "/dev/ptp0".into(),
            samples: 5,
            tai: true,
        };
        assert_eq!(opened(&d, None, "igc").unwrap(), "/dev/ptp0 is \"igc\"");
        assert_eq!(opened(&d, Some("igc"), "igc"), None);
        let said = opened(&d, Some("igc"), "KVM virtual PTP").unwrap();
        assert!(said.starts_with("WARNING"), "{said}");
    }

    #[test]
    fn two_cards_of_a_kind_are_told_apart() {
        let (a, b) = (
            named("igc", Some("0000:01:00.0")),
            named("igc", Some("0000:02:00.0")),
        );
        assert_ne!(a, b);
        assert_eq!(a, "igc, 0000:01:00.0");
        assert_eq!(named("KVM virtual PTP", None), "KVM virtual PTP");
    }

    #[test]
    fn a_read_that_hangs_is_said_once_and_so_is_its_end() {
        let u = Under::default();
        let t = Instant::now();
        let later = |s| Instant::now() + Duration::from_secs(s);
        assert_eq!(u.news(later(60)), None, "nothing under way");
        u.way(|| {
            assert_eq!(u.news(t), None);
            assert_eq!(u.news(later(HUNG_S - 1)), None);
            assert!(u.news(later(HUNG_S)).unwrap().contains("hangs"));
            assert_eq!(u.news(later(60)), None);
        });
        assert!(u.news(later(61)).unwrap().contains("again"));
        assert_eq!(u.news(later(62)), None);
    }
}
