// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! gpsd, over its JSON protocol on TCP port 2947: whether a receiver is
//! attached, its fix mode, its position and how many satellites it uses.
//!
//! On the TimeHAT profile `ts2phc` reads the receiver's serial port itself,
//! so gpsd sees no device there; gpsd is then a second opinion only, and its
//! absence is reported, not counted against the clock.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use serde::Deserialize;

/// What gpsd said within the reading window.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    /// gpsd's release, from its VERSION line.
    pub release: Option<String>,
    /// How many devices gpsd has (None until a DEVICES line came).
    pub devices: Option<usize>,
    /// The last fix mode: 0 unknown, 1 no fix, 2 2D, 3 3D.
    pub mode: Option<u8>,
    /// Satellites used in the fix (SKY uSat, or counted from its list).
    pub satellites_used: Option<u32>,
    /// Satellites seen (SKY nSat, or the list's length).
    pub satellites_seen: Option<u32>,
    /// The last fix's latitude, degrees (TPV lat).
    pub lat_deg: Option<f64>,
    /// Its longitude, degrees (TPV lon).
    pub lon_deg: Option<f64>,
    /// Its height above the WGS 84 ellipsoid, metres (TPV altHAE; older
    /// gpsd's alt when altHAE is missing).
    pub alt_hae_m: Option<f64>,
}

impl Report {
    /// True when gpsd reports a 2D or 3D fix.
    pub fn has_fix(&self) -> bool {
        self.mode.is_some_and(|m| m >= 2)
    }

    /// The fix's position: with a 2D or 3D fix, the height only with 3D.
    pub fn position(&self) -> Option<crate::sanity::Position> {
        if !self.has_fix() {
            return None;
        }
        let (lat, lon) = (self.lat_deg?, self.lon_deg?);
        if !lat.is_finite() || !lon.is_finite() || lat.abs() > 90.0 || lon.abs() > 180.0 {
            return None;
        }
        Some(crate::sanity::Position {
            lat_deg: lat,
            lon_deg: lon,
            alt_m: self
                .alt_hae_m
                .filter(|a| a.is_finite() && self.mode == Some(3)),
        })
    }
}

#[derive(Deserialize)]
struct Line {
    class: String,
    #[serde(default)]
    release: Option<String>,
    #[serde(default)]
    devices: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    mode: Option<u8>,
    #[serde(default, rename = "uSat")]
    u_sat: Option<u32>,
    #[serde(default, rename = "nSat")]
    n_sat: Option<u32>,
    #[serde(default)]
    satellites: Option<Vec<Satellite>>,
    #[serde(default)]
    lat: Option<f64>,
    #[serde(default)]
    lon: Option<f64>,
    #[serde(default, rename = "altHAE")]
    alt_hae: Option<f64>,
    #[serde(default)]
    alt: Option<f64>,
}

#[derive(Deserialize)]
struct Satellite {
    #[serde(default)]
    used: bool,
}

/// Folds one JSON line into the report. Lines that are not JSON, or of a
/// class not read here, change nothing.
pub fn read_line(report: &mut Report, line: &str) {
    let Ok(l) = serde_json::from_str::<Line>(line) else {
        return;
    };
    match l.class.as_str() {
        "VERSION" => report.release = l.release,
        "DEVICES" => report.devices = l.devices.map(|d| d.len()),
        "TPV" => {
            if l.mode.is_some() {
                report.mode = l.mode;
                report.lat_deg = l.lat;
                report.lon_deg = l.lon;
                report.alt_hae_m = l.alt_hae.or(l.alt);
            }
        }
        "SKY" => {
            if let Some(sats) = &l.satellites {
                report.satellites_seen = Some(sats.len() as u32);
                report.satellites_used = Some(sats.iter().filter(|s| s.used).count() as u32);
            }
            if l.n_sat.is_some() {
                report.satellites_seen = l.n_sat;
            }
            if l.u_sat.is_some() {
                report.satellites_used = l.u_sat;
            }
        }
        _ => {}
    }
}

/// Reads every line of `text`.
pub fn parse(text: &str) -> Report {
    let mut r = Report::default();
    for line in text.lines() {
        read_line(&mut r, line);
    }
    r
}

/// Asks gpsd at `addr` to watch, and reads for up to `window`, or until a
/// TPV arrives after the device list (or the list is empty).
pub fn read(addr: SocketAddr, window: Duration) -> std::io::Result<Report> {
    let mut stream = TcpStream::connect_timeout(&addr, window)?;
    stream.set_read_timeout(Some(Duration::from_millis(250)))?;
    stream.write_all(b"?WATCH={\"enable\":true,\"json\":true};\n")?;
    let mut reader = BufReader::new(stream);
    let mut report = Report::default();
    let start = Instant::now();
    let mut line = String::new();
    while start.elapsed() < window {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                read_line(&mut report, line.trim());
                if report.devices == Some(0) || (report.devices.is_some() && report.mode.is_some())
                {
                    // A SKY often follows a TPV within the second; give it
                    // a short moment, then stop.
                    if report.satellites_used.is_some() || report.devices == Some(0) {
                        break;
                    }
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => return Err(e),
        }
    }
    Ok(report)
}

/// Watches gpsd at `addr` for `window` and returns every 3D fix's
/// position (for a survey).
pub fn watch_positions(
    addr: SocketAddr,
    window: Duration,
) -> std::io::Result<Vec<crate::sanity::Position>> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.write_all(b"?WATCH={\"enable\":true,\"json\":true};\n")?;
    let mut reader = BufReader::new(stream);
    let mut out = Vec::new();
    let start = Instant::now();
    let mut line = String::new();
    while start.elapsed() < window {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let mut r = Report::default();
                read_line(&mut r, line.trim());
                if r.mode == Some(3) {
                    if let Some(p) = r.position().filter(|p| p.alt_m.is_some()) {
                        out.push(p);
                    }
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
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
    fn no_device() {
        let r = parse(&fixture("gpsd-no-device.jsonl"));
        assert_eq!(r.release.as_deref(), Some("3.25"));
        assert_eq!(r.devices, Some(0));
        assert_eq!(r.mode, None);
        assert!(!r.has_fix());
    }

    #[test]
    fn a_3d_fix_with_counts() {
        let r = parse(&fixture("gpsd-3d-fix.jsonl"));
        assert_eq!(r.devices, Some(1));
        assert_eq!(r.mode, Some(3));
        assert_eq!(r.satellites_used, Some(14));
        assert_eq!(r.satellites_seen, Some(21));
        assert!(r.has_fix());
        let p = r.position().unwrap();
        assert_eq!((p.lat_deg, p.lon_deg, p.alt_m), (0.5, -30.25, Some(12.5)));
    }

    #[test]
    fn a_2d_fix_has_no_height_and_no_fix_no_position() {
        let mut r = Report::default();
        read_line(
            &mut r,
            r#"{"class":"TPV","mode":2,"lat":1.0,"lon":2.0,"alt":30.0}"#,
        );
        let p = r.position().unwrap();
        assert_eq!(p.alt_m, None);
        read_line(&mut r, r#"{"class":"TPV","mode":1}"#);
        assert_eq!(r.position(), None);
        read_line(&mut r, r#"{"class":"TPV","mode":3,"lat":91.0,"lon":2.0}"#);
        assert_eq!(r.position(), None);
    }

    #[test]
    fn no_fix_counts_from_the_satellite_list() {
        let r = parse(&fixture("gpsd-no-fix.jsonl"));
        assert_eq!(r.mode, Some(1));
        assert!(!r.has_fix());
        assert_eq!(r.satellites_used, Some(1));
        assert_eq!(r.satellites_seen, Some(2));
    }

    #[test]
    fn junk_lines_change_nothing() {
        let mut r = Report::default();
        read_line(&mut r, "not json");
        read_line(&mut r, "{\"class\":\"PPS\",\"device\":\"/dev/pps0\"}");
        read_line(&mut r, "{\"no_class\":1}");
        assert_eq!(r, Report::default());
    }

    #[test]
    fn a_fake_gpsd_on_loopback() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = fixture("gpsd-3d-fix.jsonl");
        let t = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let n = s.read(&mut buf).unwrap();
            assert!(std::str::from_utf8(&buf[..n])
                .unwrap()
                .starts_with("?WATCH="));
            s.write_all(body.as_bytes()).unwrap();
        });
        let r = read(addr, Duration::from_secs(3)).unwrap();
        t.join().unwrap();
        assert_eq!(r.mode, Some(3));
        assert_eq!(r.satellites_used, Some(14));
    }
}
