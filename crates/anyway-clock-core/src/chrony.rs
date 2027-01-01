// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! chrony, through `chronyc -c` (comma-separated output): the system
//! clock's state (`tracking`) and its sources (`sources`).

use std::fmt;
use std::time::Duration;

use crate::run::Command;

/// What `chronyc -c tracking` says.
#[derive(Debug, Clone, PartialEq)]
pub struct Tracking {
    /// The reference ID, as hex (`50484330` is "PHC0").
    pub reference_id: String,
    /// The reference's name or address (empty when none).
    pub reference: String,
    /// The system clock's stratum (0 when not synchronised).
    pub stratum: u8,
    /// The system clock's offset as chronyc's CSV gives it, in seconds.
    /// Positive means the system clock is behind (slow): chronyc's text
    /// form says "slow of NTP time" for a positive value.
    pub system_time_s: f64,
    /// The last measured offset, seconds.
    pub last_offset_s: f64,
    /// The RMS of recent offsets, seconds.
    pub rms_offset_s: f64,
    /// The frequency error of the system clock, ppm (positive: fast).
    pub frequency_ppm: f64,
    /// Skew, ppm.
    pub skew_ppm: f64,
    /// Root delay, seconds.
    pub root_delay_s: f64,
    /// Root dispersion, seconds.
    pub root_dispersion_s: f64,
    /// The leap status text: "Normal", "Insert second", "Delete second",
    /// "Not synchronised".
    pub leap_status: String,
}

impl Tracking {
    /// True when chrony has a reference and is synchronised.
    pub fn synchronised(&self) -> bool {
        self.leap_status != "Not synchronised" && self.stratum > 0
    }

    /// The system clock less its reference, seconds (negative: slow).
    pub fn system_offset_s(&self) -> f64 {
        -self.system_time_s
    }
}

/// A line chronyc printed that could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "chronyc: cannot read {:?}", self.0)
    }
}

impl std::error::Error for ParseError {}

fn num<T: std::str::FromStr>(field: Option<&str>, line: &str) -> Result<T, ParseError> {
    field
        .and_then(|f| f.trim().parse().ok())
        .ok_or_else(|| ParseError(line.to_string()))
}

/// Reads the first line of `chronyc -c tracking`.
pub fn parse_tracking(text: &str) -> Result<Tracking, ParseError> {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let f: Vec<&str> = line.split(',').collect();
    if f.len() < 14 {
        return Err(ParseError(line.to_string()));
    }
    Ok(Tracking {
        reference_id: f[0].to_string(),
        reference: f[1].to_string(),
        stratum: num(Some(f[2]), line)?,
        system_time_s: num(Some(f[4]), line)?,
        last_offset_s: num(Some(f[5]), line)?,
        rms_offset_s: num(Some(f[6]), line)?,
        frequency_ppm: num(Some(f[7]), line)?,
        skew_ppm: num(Some(f[9]), line)?,
        root_delay_s: num(Some(f[10]), line)?,
        root_dispersion_s: num(Some(f[11]), line)?,
        leap_status: f[13].trim().to_string(),
    })
}

/// One line of `chronyc -c sources`.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    /// `^` server, `=` peer, `#` reference clock.
    pub mode: char,
    /// `*` selected, `+` combined, `-` not combined, `?` unreachable,
    /// `x` a falseticker, `~` too variable.
    pub state: char,
    /// The name, address or reference ID (`PHC0`).
    pub name: String,
    /// Stratum.
    pub stratum: u8,
    /// Reachability register (octal in the text, a number here).
    pub reach: u16,
    /// The last sample's offset, corrected, seconds.
    pub offset_s: f64,
    /// Its error bound, seconds.
    pub error_s: f64,
}

impl Source {
    /// True for a reference clock (a PHC, PPS or gpsd socket).
    pub fn is_refclock(&self) -> bool {
        self.mode == '#'
    }
}

/// Reads `chronyc -c sources`.
pub fn parse_sources(text: &str) -> Result<Vec<Source>, ParseError> {
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let f: Vec<&str> = line.split(',').collect();
        if f.len() < 10 {
            return Err(ParseError(line.to_string()));
        }
        let ch = |s: &str| s.chars().next().ok_or_else(|| ParseError(line.to_string()));
        out.push(Source {
            mode: ch(f[0])?,
            state: ch(f[1])?,
            name: f[2].to_string(),
            stratum: num(Some(f[3]), line)?,
            reach: u16::from_str_radix(f[5].trim(), 8).map_err(|_| ParseError(line.to_string()))?,
            offset_s: num(Some(f[7]), line)?,
            error_s: num(Some(f[9]), line)?,
        });
    }
    Ok(out)
}

/// The selected source (`*`), if any.
pub fn selected(sources: &[Source]) -> Option<&Source> {
    sources.iter().find(|s| s.state == '*')
}

/// A reference clock by its refid (`GNSS`), if chrony lists it.
pub fn reference<'a>(sources: &'a [Source], refid: &str) -> Option<&'a Source> {
    sources.iter().find(|s| s.is_refclock() && s.name == refid)
}

/// What `chronyc -c serverstats` says (its first two fields).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerStats {
    /// NTP requests received since chronyd started.
    pub ntp_received: u64,
    /// NTP requests dropped (rate limit), since chronyd started.
    pub ntp_dropped: u64,
}

/// Reads `chronyc -c serverstats`.
pub fn parse_serverstats(text: &str) -> Result<ServerStats, ParseError> {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut f = line.split(',');
    Ok(ServerStats {
        ntp_received: num(f.next(), line)?,
        ntp_dropped: num(f.next(), line)?,
    })
}

/// One line of `chronyc -c -n clients`: a host chronyd keeps a record of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    /// Its address.
    pub address: String,
    /// NTP requests from it.
    pub ntp_hits: u64,
    /// Of those, dropped (rate limit).
    pub ntp_drops: u64,
    /// Seconds since its last NTP request (None: never).
    pub last_ntp_ago_s: Option<u32>,
}

/// Reads `chronyc -c -n clients`.
pub fn parse_clients(text: &str) -> Result<Vec<Client>, ParseError> {
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let f: Vec<&str> = line.split(',').collect();
        if f.len() < 6 {
            return Err(ParseError(line.to_string()));
        }
        let ago: u32 = num(Some(f[5]), line)?;
        out.push(Client {
            address: f[0].to_string(),
            ntp_hits: num(Some(f[1]), line)?,
            ntp_drops: num(Some(f[2]), line)?,
            last_ntp_ago_s: (ago != u32::MAX).then_some(ago),
        });
    }
    Ok(out)
}

/// The NTP clients in chronyd's records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClientCount {
    /// Hosts that sent at least one NTP request.
    pub seen: usize,
    /// Of those, the ones heard within the window.
    pub recent: usize,
    /// NTP requests dropped across them.
    pub dropped: u64,
}

/// Counts the NTP clients, and those heard within `window`.
pub fn ntp_clients(clients: &[Client], window: Duration) -> ClientCount {
    let mut n = ClientCount::default();
    for c in clients.iter().filter(|c| c.ntp_hits > 0) {
        n.seen += 1;
        n.dropped += c.ntp_drops;
        if c.last_ntp_ago_s
            .is_some_and(|a| u64::from(a) <= window.as_secs())
        {
            n.recent += 1;
        }
    }
    n
}

/// chronyc's arguments to make the reference clock `refid` selectable
/// (`-noselect`) or not (`+noselect`). chrony 4.4 or later.
pub fn selectopts_args(refid: &str, selectable: bool) -> [String; 3] {
    [
        "selectopts".into(),
        refid.into(),
        if selectable { "-noselect" } else { "+noselect" }.into(),
    ]
}

/// Runs `chronyc selectopts <refid> -noselect|+noselect` (root: it is a
/// command over chronyd's socket).
pub fn set_selectable(
    program: &str,
    refid: &str,
    selectable: bool,
    timeout: Duration,
) -> Result<(), String> {
    let args = selectopts_args(refid, selectable);
    Command::new(program, &args, timeout)
        .output()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Runs `chronyc -c serverstats` (root).
pub fn read_serverstats(program: &str, timeout: Duration) -> Result<ServerStats, String> {
    let args = vec!["-c".to_string(), "serverstats".to_string()];
    let out = Command::new(program, &args, timeout)
        .output()
        .map_err(|e| e.to_string())?;
    parse_serverstats(&out).map_err(|e| e.to_string())
}

/// Runs `chronyc -c -n clients` (root).
pub fn read_clients(program: &str, timeout: Duration) -> Result<Vec<Client>, String> {
    let args = vec!["-c".to_string(), "-n".to_string(), "clients".to_string()];
    let out = Command::new(program, &args, timeout)
        .output()
        .map_err(|e| e.to_string())?;
    parse_clients(&out).map_err(|e| e.to_string())
}

/// The leap seconds chronyd's configuration points at, and whether what it
/// points at is there. Without leap seconds chronyd cannot correct a TAI
/// clock such as the card's (`refclock ... tai`): it logs "failed leap
/// second check, ignoring" and takes no samples from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeapInUse {
    /// `leapseclist <path>`; `ok` when the file has entries.
    List {
        /// The path as written.
        path: String,
        /// The file is there and has entries.
        ok: bool,
    },
    /// `leapsectz <zone>`; `ok` when the zone file exists.
    Zone {
        /// The zone as written.
        name: String,
        /// Its file under the zone database.
        file: String,
        /// The zone file is there.
        ok: bool,
    },
    /// Neither directive.
    Unset,
}

impl LeapInUse {
    /// True when chronyd has leap seconds to read.
    pub fn usable(&self) -> bool {
        matches!(
            self,
            LeapInUse::List { ok: true, .. } | LeapInUse::Zone { ok: true, .. }
        )
    }

    /// What is missing, as a path.
    pub fn missing(&self) -> Option<String> {
        match self {
            LeapInUse::List { path, ok: false } => Some(path.clone()),
            LeapInUse::Zone {
                file, ok: false, ..
            } => Some(file.clone()),
            _ => None,
        }
    }
}

/// Reads chrony.conf's text: the last `leapseclist` or `leapsectz` line
/// counts. `zoneinfo` is the time zone database's folder.
pub fn leap_in_use(conf: &str, zoneinfo: &std::path::Path) -> LeapInUse {
    let mut found = LeapInUse::Unset;
    for line in conf.lines() {
        let mut w = line.split_whitespace();
        match (w.next(), w.next()) {
            (Some("leapseclist"), Some(path)) => {
                let ok = std::fs::read_to_string(path)
                    .is_ok_and(|t| !crate::sm::LeapTable::parse(&t).entries.is_empty());
                found = LeapInUse::List {
                    path: path.to_string(),
                    ok,
                };
            }
            (Some("leapsectz"), Some(name)) => {
                let file = zoneinfo.join(name);
                found = LeapInUse::Zone {
                    name: name.to_string(),
                    ok: file.is_file(),
                    file: file.display().to_string(),
                };
            }
            _ => {}
        }
    }
    found
}

/// Runs `chronyc -c tracking` (any user may).
pub fn read_tracking(program: &str, timeout: Duration) -> Result<Tracking, String> {
    let args = vec!["-c".to_string(), "-n".to_string(), "tracking".to_string()];
    let out = Command::new(program, &args, timeout)
        .output()
        .map_err(|e| e.to_string())?;
    parse_tracking(&out).map_err(|e| e.to_string())
}

/// Runs `chronyc -c -n sources` (any user may).
pub fn read_sources(program: &str, timeout: Duration) -> Result<Vec<Source>, String> {
    let args = vec!["-c".to_string(), "-n".to_string(), "sources".to_string()];
    let out = Command::new(program, &args, timeout)
        .output()
        .map_err(|e| e.to_string())?;
    parse_sources(&out).map_err(|e| e.to_string())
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
    fn the_leap_directive_chronyd_has_and_whether_it_is_there() {
        let dir = std::env::temp_dir().join(format!("anyway-leap-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("right")).unwrap();
        let list = dir.join("leap-seconds.list");
        std::fs::write(&list, "#@\t4023129600\n3692217600\t37\n").unwrap();
        let conf = |l: &str| format!("pool a iburst\n# leapsectz nope\n{l}\nmakestep 1 3\n");
        let l = list.display().to_string();
        let got = leap_in_use(&conf(&format!("leapseclist {l}")), &dir);
        assert_eq!(
            got,
            LeapInUse::List {
                path: l.clone(),
                ok: true
            }
        );
        assert!(got.usable());
        let got = leap_in_use(&conf("leapseclist /nonexistent/x.list"), &dir);
        assert!(!got.usable());
        assert_eq!(got.missing().as_deref(), Some("/nonexistent/x.list"));
        // A list without entries is no list.
        std::fs::write(dir.join("empty.list"), "# nothing\n").unwrap();
        let l2 = dir.join("empty.list").display().to_string();
        assert!(!leap_in_use(&conf(&format!("leapseclist {l2}")), &dir).usable());
        let got = leap_in_use(&conf("leapsectz right/UTC"), &dir);
        assert_eq!(
            got.missing(),
            Some(dir.join("right/UTC").display().to_string())
        );
        std::fs::write(dir.join("right/UTC"), "TZif").unwrap();
        assert!(leap_in_use(&conf("leapsectz right/UTC"), &dir).usable());
        // The last directive counts; none at all is Unset.
        let both = conf(&format!("leapsectz right/UTC\nleapseclist {l}"));
        assert!(matches!(leap_in_use(&both, &dir), LeapInUse::List { .. }));
        assert_eq!(leap_in_use("pool a iburst\n", &dir), LeapInUse::Unset);
        assert!(!LeapInUse::Unset.usable());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tracking_from_ntp() {
        let t = parse_tracking(&fixture("chronyc-tracking.csv")).unwrap();
        assert_eq!(t.reference, "203.0.113.45");
        assert_eq!(t.stratum, 3);
        assert!((t.system_time_s - 0.000191265).abs() < 1e-12);
        assert!((t.system_offset_s() + 0.000191265).abs() < 1e-12);
        assert!((t.rms_offset_s - 0.000188218).abs() < 1e-12);
        assert!((t.frequency_ppm - 14.12).abs() < 1e-9);
        assert_eq!(t.leap_status, "Normal");
        assert!(t.synchronised());
    }

    #[test]
    fn tracking_from_a_phc_and_unsynchronised() {
        let t = parse_tracking(&fixture("chronyc-tracking-phc.csv")).unwrap();
        assert_eq!(t.reference, "PHC0");
        assert_eq!(t.stratum, 1);
        assert!(t.synchronised());
        let u = parse_tracking(&fixture("chronyc-tracking-unsynced.csv")).unwrap();
        assert!(!u.synchronised());
        assert_eq!(u.stratum, 0);
    }

    #[test]
    fn sources_and_the_selected_one() {
        let s = parse_sources(&fixture("chronyc-sources.csv")).unwrap();
        assert_eq!(s.len(), 5);
        let sel = selected(&s).unwrap();
        assert_eq!(sel.name, "203.0.113.45");
        assert_eq!(sel.reach, 0o377);
        let phc = s.iter().find(|x| x.is_refclock()).unwrap();
        assert_eq!(phc.name, "PHC0");
        assert_eq!(phc.state, 'x');
    }

    #[test]
    fn server_statistics() {
        let s = parse_serverstats(&fixture("chronyc-serverstats.csv")).unwrap();
        assert_eq!(s.ntp_received, 1520);
        assert_eq!(s.ntp_dropped, 12);
        assert!(parse_serverstats("").is_err());
        assert!(parse_serverstats("1").is_err());
    }

    #[test]
    fn clients_and_the_recent_ones() {
        let c = parse_clients(&fixture("chronyc-clients.csv")).unwrap();
        assert_eq!(c.len(), 4);
        assert_eq!(c[0].address, "192.0.2.21");
        assert_eq!(c[0].ntp_hits, 840);
        assert_eq!(c[0].ntp_drops, 0);
        assert_eq!(c[0].last_ntp_ago_s, Some(12));
        // The local chronyc only: commands, no NTP.
        assert_eq!(c[3].ntp_hits, 0);
        assert_eq!(c[3].last_ntp_ago_s, None);
        let n = ntp_clients(&c, Duration::from_secs(3600));
        assert_eq!((n.seen, n.recent, n.dropped), (3, 2, 12));
        assert!(parse_clients("192.0.2.1,x").is_err());
    }

    #[test]
    fn the_gnss_reference_by_its_refid() {
        let s = parse_sources(&fixture("chronyc-sources.csv")).unwrap();
        assert!(reference(&s, "PHC0").is_some());
        assert!(reference(&s, "GNSS").is_none());
        assert_eq!(
            selectopts_args("GNSS", true),
            ["selectopts", "GNSS", "-noselect"]
        );
        assert_eq!(
            selectopts_args("GNSS", false),
            ["selectopts", "GNSS", "+noselect"]
        );
    }

    #[test]
    fn short_or_garbled_lines_are_errors() {
        assert!(parse_tracking("").is_err());
        assert!(parse_tracking("a,b,c").is_err());
        assert!(parse_tracking("0,x,notanumber,0,0,0,0,0,0,0,0,0,0,Normal").is_err());
        assert!(parse_sources("^,*,x").is_err());
        assert!(parse_sources("^,*,a,2,10,999,1,0,0,0").is_err());
    }
}
