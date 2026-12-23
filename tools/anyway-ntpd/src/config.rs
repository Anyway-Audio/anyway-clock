// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The daemon's settings file (TOML). Anyway Clock renders it from its own
//! settings (`[ntp] serve` and `allow`); by hand it looks like:
//!
//! ```toml
//! listen = ["0.0.0.0:123", "[::]:123"]
//! allow = ["192.0.2.0/24", "2001:db8::/32"]
//! control = "/run/anyway-ntpd/control"
//! control_mode = 0o660
//! clients = 4096
//!
//! [ratelimit]
//! interval = 3
//! burst = 8
//! leak = 2
//! kod = 0
//!
//! # The client (phase 3 and 4): optional. Without it the daemon only
//! # serves what is offered on the control socket.
//! [client]
//! servers = ["192.0.2.1", "ntp.example.com:123"]
//! pools = ["pool.example.com"]
//! pool_sources = 4
//! minpoll = 6
//! maxpoll = 10
//! min_sources = 1
//! servo = "kalman"        # or "pi"
//! # Which clock is steered. "system" is for the bench only, until a bench
//! # run has passed (B2 in docs/design/ntp-daemon.md): it is refused
//! # unless bench_steer_system = true stands beside it. It needs
//! # CAP_SYS_TIME, and that no other program steers the clock.
//! steer = "virtual"
//! bench_steer_system = false
//! # A first step of more than 1000 s needs a reference clock, or three
//! # servers within 125 ms of one another that are most of all that answer
//! # (heard in their last eight polls). Until they are most of all that are
//! # configured, it waits up to five minutes for the others. True: any
//! # source may ask for it (no RTC, and fewer than three servers).
//! first_step_any = false
//! leap_file = "/usr/share/zoneinfo/leap-seconds.list"
//! # Two departures from RFC 5905, on by default; the other value is the
//! # RFC's own rule (docs/design/ntp-daemon.md, "Departures").
//! steer_on = "newest"     # or "filter" (section 11.2.3; to compare: the
//!                         # servo is not tuned for it)
//! refresh_dispersion = true   # false: section 10 to the letter
//!
//! [[refclock]]
//! reference_id = "GNSS"
//! kind = "time"           # or "pps"
//! interval_s = 1
//! precision = -20
//! gated = true            # a candidate only while granted
//! # Where its samples come from: a device read here, one of
//! phc = "/dev/ptp0"       # a card's clock
//! # pps = "/dev/pps0"     # a pulse per second (kind "pps")
//! # and with either, how far the reference may be from UTC, s:
//! error_s = 1e-6
//! timescale = "tai"       # phc only; or "utc"
//! samples = 10            # phc only: the best of so many
//! # edge = "assert"       # pps only; or "clear"
//! ```
//!
//! Without `phc` or `pps` its samples come over the control socket.
//! `error_s` has no default: reading a clock does not show how right it is.
//! It is taken at its word while no server answers: a slow drift of a card
//! is not in the error stated then (2 ppm: up to 58 ms after 11 hours, in
//! simulation).
//! On TAI the leap-second table is needed, and one that has expired is not
//! used: the clock then gives no time until there is a newer one.
//!
//! `listen` may be empty only with a `[client]`.
//!
//! An IPv6 address is IPv6 only: list `0.0.0.0:123` too for IPv4. Unknown
//! keys are refused, so a misspelt one is not silently ignored.

use std::net::SocketAddr;
use std::path::PathBuf;

use crate::devices::{Device, DeviceConfig};
use anyway_clock_discipline::ServoKind;
use anyway_ntp::access::AllowList;
use anyway_ntp::packet::ReferenceId;
use anyway_ntp::peers::SteerOn;
use anyway_ntp::ratelimit::RateLimit;
use anyway_ntp::refclock::{RefclockConfig, RefclockKind};
use anyway_ntp::source::SourceConfig;
use serde::Deserialize;

/// The control socket's default path.
pub const DEFAULT_CONTROL: &str = "/run/anyway-ntpd/control";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    listen: Vec<String>,
    #[serde(default)]
    allow: Vec<String>,
    control: Option<PathBuf>,
    control_mode: Option<u32>,
    clients: Option<usize>,
    ratelimit: Option<RateLimitFile>,
    client: Option<ClientFile>,
    #[serde(default)]
    refclock: Vec<RefclockFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientFile {
    #[serde(default)]
    servers: Vec<String>,
    #[serde(default)]
    pools: Vec<String>,
    pool_sources: Option<usize>,
    minpoll: Option<i8>,
    maxpoll: Option<i8>,
    iburst: Option<bool>,
    min_sources: Option<usize>,
    servo: Option<String>,
    steer: Option<String>,
    bench_steer_system: Option<bool>,
    first_step_any: Option<bool>,
    leap_file: Option<PathBuf>,
    steer_on: Option<String>,
    refresh_dispersion: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefclockFile {
    reference_id: String,
    kind: Option<String>,
    interval_s: Option<f64>,
    precision: Option<i8>,
    gated: Option<bool>,
    phc: Option<PathBuf>,
    pps: Option<PathBuf>,
    error_s: Option<f64>,
    timescale: Option<String>,
    samples: Option<usize>,
    edge: Option<String>,
}

/// The device a `[[refclock]]` is read from, if any.
fn device_config(
    r: &RefclockFile,
    reference_id: ReferenceId,
    interval_s: f64,
) -> Result<Option<DeviceConfig>, String> {
    let bad = |what: &str| format!("refclock {:?}: {what}", r.reference_id);
    let only = |given: bool, key: &str, with: &str| {
        if given {
            Err(bad(&format!("{key} is for {with}")))
        } else {
            Ok(())
        }
    };
    if r.phc.is_none() {
        only(r.timescale.is_some(), "timescale", "phc")?;
        only(r.samples.is_some(), "samples", "phc")?;
    }
    if r.pps.is_none() {
        only(r.edge.is_some(), "edge", "pps")?;
    }
    let device = match (&r.phc, &r.pps) {
        (None, None) => {
            only(r.error_s.is_some(), "error_s", "phc or pps")?;
            return Ok(None);
        }
        (Some(_), Some(_)) => return Err(bad("phc or pps, not both")),
        (Some(path), None) => {
            if r.kind.as_deref().is_some_and(|k| k != "time") {
                return Err(bad("a phc is of kind \"time\""));
            }
            let samples = r.samples.unwrap_or(10);
            if !(1..=25).contains(&samples) {
                return Err(bad(&format!("samples {samples}: 1 to 25")));
            }
            let tai = match r.timescale.as_deref().unwrap_or("tai") {
                "tai" => true,
                "utc" => false,
                o => return Err(bad(&format!("timescale {o:?}: tai or utc"))),
            };
            Device::Phc {
                path: path.clone(),
                samples,
                tai,
            }
        }
        (None, Some(path)) => {
            if r.kind.as_deref().is_some_and(|k| k != "pps") {
                return Err(bad("a pps is of kind \"pps\""));
            }
            if interval_s != 1.0 {
                return Err(bad("a pulse per second has an interval_s of 1"));
            }
            let clear = match r.edge.as_deref().unwrap_or("assert") {
                "assert" => false,
                "clear" => true,
                o => return Err(bad(&format!("edge {o:?}: assert or clear"))),
            };
            Device::Pps {
                path: path.clone(),
                clear,
            }
        }
    };
    let Some(error_s) = r.error_s else {
        return Err(bad("error_s: say how far the reference may be from UTC, s"));
    };
    if !(error_s > 0.0 && error_s < 1.0) {
        return Err(bad(&format!(
            "error_s {error_s}: more than 0 and less than 1"
        )));
    }
    Ok(Some(DeviceConfig {
        reference_id,
        device,
        error_s,
        interval_s,
    }))
}

/// Which clock the client steers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Steer {
    /// A virtual clock: nothing real is touched, nothing is offered to
    /// the server (its answers carry the system clock's time).
    Virtual,
    /// The system clock (`CLOCK_REALTIME`); the client's state is offered
    /// to the server.
    System,
}

/// The client's settings.
#[derive(Clone, Debug)]
pub struct ClientConfig {
    /// Servers, `host` or `host:port`.
    pub servers: Vec<String>,
    /// Pool names.
    pub pools: Vec<String>,
    /// Sources kept per pool.
    pub pool_sources: usize,
    /// Each source's settings.
    pub source: SourceConfig,
    /// The fewest agreeing sources to set the clock from.
    pub min_sources: usize,
    /// The servo.
    pub servo: ServoKind,
    /// Which clock.
    pub steer: Steer,
    /// Whether the first step may pass the panic threshold.
    pub first_step_any: bool,
    /// The leap-second table (the IETF's `leap-seconds.list` format).
    pub leap_file: PathBuf,
    /// What the clock is steered on.
    pub steer_on: SteerOn,
    /// Reference clocks.
    pub refclocks: Vec<RefclockConfig>,
    /// Those of them read here, from their devices.
    pub devices: Vec<DeviceConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RateLimitFile {
    interval: Option<i8>,
    burst: Option<u8>,
    leak: Option<u8>,
    kod: Option<u8>,
}

/// The settings, checked.
#[derive(Clone, Debug)]
pub struct Config {
    /// The UDP addresses to answer on.
    pub listen: Vec<SocketAddr>,
    /// The client networks answered.
    pub allow: AllowList,
    /// The control socket's path.
    pub control: PathBuf,
    /// Its permission bits (owner and group: commands that change the
    /// state are open to whoever may connect).
    pub control_mode: u32,
    /// The most client records kept.
    pub clients: usize,
    /// The rate limit.
    pub ratelimit: RateLimit,
    /// The client, if any.
    pub client: Option<ClientConfig>,
}

impl Config {
    /// Reads and checks the text of a settings file.
    pub fn parse(text: &str) -> Result<Config, String> {
        let f: File = toml::from_str(text).map_err(|e| e.to_string())?;
        if f.listen.is_empty() && f.client.is_none() {
            return Err("listen: at least one address:port (or a [client])".into());
        }
        if !f.refclock.is_empty() && f.client.is_none() {
            return Err("refclock: needs a [client]".into());
        }
        let client = f
            .client
            .map(|c| client_config(c, &f.refclock))
            .transpose()?;
        let listen = f
            .listen
            .iter()
            .map(|a| {
                a.parse::<SocketAddr>()
                    .map_err(|_| format!("listen {a:?}: an address:port ([v6]:port for IPv6)"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let allow = AllowList::parse(&f.allow).map_err(|e| format!("allow {e}"))?;
        let d = RateLimit::default();
        let ratelimit = match f.ratelimit {
            None => d,
            Some(r) => RateLimit {
                interval: r.interval.unwrap_or(d.interval),
                burst: r.burst.unwrap_or(d.burst),
                leak: r.leak.unwrap_or(d.leak),
                kod: r.kod.unwrap_or(d.kod),
            },
        };
        ratelimit.check().map_err(|e| format!("ratelimit: {e}"))?;
        let control_mode = f.control_mode.unwrap_or(0o660);
        if control_mode & !0o777 != 0 || control_mode & 0o007 != 0 {
            return Err(format!(
                "control_mode {control_mode:#o}: permission bits for owner and group only"
            ));
        }
        let clients = f.clients.unwrap_or(4096);
        if !(1..=1_000_000).contains(&clients) {
            return Err(format!("clients {clients}: 1 to 1000000"));
        }
        Ok(Config {
            listen,
            allow,
            control: f.control.unwrap_or_else(|| DEFAULT_CONTROL.into()),
            control_mode,
            clients,
            ratelimit,
            client,
        })
    }
}

fn client_config(c: ClientFile, refclocks: &[RefclockFile]) -> Result<ClientConfig, String> {
    let d = SourceConfig::default();
    let source = SourceConfig {
        minpoll: c.minpoll.unwrap_or(d.minpoll),
        maxpoll: c.maxpoll.unwrap_or(d.maxpoll),
        iburst: c.iburst.unwrap_or(d.iburst),
        refresh_dispersion: c.refresh_dispersion.unwrap_or(d.refresh_dispersion),
    };
    source.check().map_err(|e| format!("client: {e}"))?;
    if c.servers.is_empty() && c.pools.is_empty() && refclocks.is_empty() {
        return Err("client: at least one server, pool or refclock".into());
    }
    for s in c.servers.iter().chain(&c.pools) {
        if s.is_empty() || s.contains(char::is_whitespace) {
            return Err(format!("client: {s:?} is not a host name or address"));
        }
    }
    let servo = match c.servo.as_deref().unwrap_or("kalman") {
        "kalman" => ServoKind::Kalman,
        "pi" => ServoKind::Pi,
        o => return Err(format!("client: servo {o:?}: kalman or pi")),
    };
    let steer = match c.steer.as_deref().unwrap_or("virtual") {
        "virtual" => Steer::Virtual,
        "system" => Steer::System,
        o => return Err(format!("client: steer {o:?}: virtual or system")),
    };
    if steer == Steer::System && c.bench_steer_system != Some(true) {
        return Err(
            "client: steer = \"system\" is for the bench only: no bench run has passed yet. On a \
             machine whose clock may go wrong, add bench_steer_system = true"
                .into(),
        );
    }
    let steer_on = match c.steer_on.as_deref().unwrap_or("newest") {
        "newest" => SteerOn::Newest,
        "filter" => SteerOn::Filter { paced: false },
        o => return Err(format!("client: steer_on {o:?}: newest or filter")),
    };
    let pool_sources = c.pool_sources.unwrap_or(anyway_ntp::pool::DEFAULT_WANT);
    if !(1..=16).contains(&pool_sources) {
        return Err(format!("client: pool_sources {pool_sources}: 1 to 16"));
    }
    let min_sources = c.min_sources.unwrap_or(1);
    if !(1..=16).contains(&min_sources) {
        return Err(format!("client: min_sources {min_sources}: 1 to 16"));
    }
    let mut seen = Vec::new();
    let mut devices: Vec<DeviceConfig> = Vec::new();
    let refclocks = refclocks
        .iter()
        .map(|r| {
            let reference_id = ReferenceId::from_ascii(&r.reference_id)
                .filter(|_| {
                    !r.reference_id.is_empty()
                        && r.reference_id
                            .chars()
                            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                })
                .ok_or_else(|| {
                    format!(
                        "refclock {:?}: one to four upper-case letters or digits (RFC 9748)",
                        r.reference_id
                    )
                })?;
            if seen.contains(&reference_id) {
                return Err(format!("refclock {:?}: named twice", r.reference_id));
            }
            seen.push(reference_id);
            let kind =
                match r
                    .kind
                    .as_deref()
                    .unwrap_or(if r.pps.is_some() { "pps" } else { "time" })
                {
                    "time" => RefclockKind::Time,
                    "pps" => RefclockKind::Pps,
                    o => {
                        return Err(format!(
                            "refclock {:?}: kind {o:?}: time or pps",
                            r.reference_id
                        ));
                    }
                };
            let interval_s = r.interval_s.unwrap_or(1.0);
            if !(interval_s.is_finite() && (0.0625..=64.0).contains(&interval_s)) {
                return Err(format!(
                    "refclock {:?}: interval_s {interval_s}: 0.0625 to 64",
                    r.reference_id
                ));
            }
            devices.extend(device_config(r, reference_id, interval_s)?);
            Ok(RefclockConfig {
                reference_id,
                kind,
                precision: r.precision.unwrap_or(-20),
                interval_s,
                gated: r.gated.unwrap_or(true),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(ClientConfig {
        servers: c.servers,
        pools: c.pools,
        pool_sources,
        source,
        min_sources,
        servo,
        steer,
        steer_on,
        first_step_any: c.first_step_any.unwrap_or(false),
        leap_file: c
            .leap_file
            .unwrap_or_else(|| anyway_clock_discipline::utc_offset::DEFAULT_LEAP_FILE.into()),
        refclocks,
        devices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_file() {
        let c = Config::parse(
            "listen = [\"0.0.0.0:123\", \"[::]:123\"]\nallow = [\"192.0.2.0/24\"]\ncontrol = \"/run/x/control\"\ncontrol_mode = 0o600\nclients = 10\n[ratelimit]\ninterval = 1\nburst = 16\nkod = 2\n",
        )
        .unwrap();
        assert_eq!(c.listen.len(), 2);
        assert!(c.allow.allows("192.0.2.9".parse().unwrap()));
        assert_eq!(c.control, PathBuf::from("/run/x/control"));
        assert_eq!((c.control_mode, c.clients), (0o600, 10));
        assert_eq!(
            c.ratelimit,
            RateLimit {
                interval: 1,
                burst: 16,
                leak: 2,
                kod: 2
            }
        );
    }

    #[test]
    fn defaults_are_todays_chrony_settings() {
        let c = Config::parse("listen = [\"127.0.0.1:123\"]\n").unwrap();
        assert_eq!(c.ratelimit, RateLimit::default());
        assert_eq!(c.control, PathBuf::from(DEFAULT_CONTROL));
        assert_eq!((c.control_mode, c.clients), (0o660, 4096));
        assert!(
            c.allow.networks().is_empty(),
            "nobody answered until listed"
        );
    }

    #[test]
    fn a_client() {
        let c = Config::parse(
            "[client]\nservers = [\"192.0.2.1\", \"ntp.example.com:123\"]\npools = [\"pool.example.com\"]\nmaxpoll = 9\nservo = \"pi\"\n[[refclock]]\nreference_id = \"GNSS\"\n[[refclock]]\nreference_id = \"PPS\"\nkind = \"pps\"\ngated = false\n",
        )
        .unwrap();
        assert!(c.listen.is_empty());
        let k = c.client.unwrap();
        assert_eq!(k.servers.len(), 2);
        assert_eq!(k.source.maxpoll, 9);
        assert_eq!(k.servo, ServoKind::Pi);
        assert_eq!(
            k.steer,
            Steer::Virtual,
            "never the system clock unless asked"
        );
        assert!(!k.first_step_any, "no single server may set any date");
        assert_eq!(k.steer_on, SteerOn::Newest);
        assert!(k.source.refresh_dispersion);
        assert_eq!(k.refclocks.len(), 2);
        assert!(k.refclocks[0].gated && !k.refclocks[1].gated);
        assert_eq!(k.refclocks[1].kind, RefclockKind::Pps);
    }

    #[test]
    fn reference_clocks_read_from_devices() {
        let of = |refclock: &str| {
            Config::parse(&format!(
                "[client]\n[[refclock]]\nreference_id = \"GNSS\"\n{refclock}"
            ))
            .map(|c| {
                let c = c.client.unwrap();
                (c.refclocks[0].kind, c.devices)
            })
        };
        let (kind, d) = of("phc = \"/dev/ptp-eth0\"\nerror_s = 1e-6\n").unwrap();
        assert_eq!(kind, RefclockKind::Time);
        assert_eq!((d[0].error_s, d[0].interval_s), (1e-6, 1.0));
        let phc = Device::Phc {
            path: "/dev/ptp-eth0".into(),
            samples: 10,
            tai: true,
        };
        assert_eq!(d[0].device, phc, "a card's clock is on TAI unless said");
        let (kind, d) = of("pps = \"/dev/pps0\"\nerror_s = 1e-5\nedge = \"clear\"\n").unwrap();
        assert_eq!(kind, RefclockKind::Pps);
        let pps = Device::Pps {
            path: "/dev/pps0".into(),
            clear: true,
        };
        assert_eq!(d[0].device, pps);
        assert!(of("").unwrap().1.is_empty(), "over the control socket");
        for bad in [
            // Nobody has said how good it is.
            "phc = \"/dev/ptp0\"\n",
            "phc = \"/dev/ptp0\"\nerror_s = 0.0\n",
            "phc = \"/dev/ptp0\"\nerror_s = nan\n",
            "phc = \"/dev/ptp0\"\npps = \"/dev/pps0\"\nerror_s = 1e-6\n",
            "phc = \"/dev/ptp0\"\nerror_s = 1e-6\nkind = \"pps\"\n",
            "phc = \"/dev/ptp0\"\nerror_s = 1e-6\ntimescale = \"gps\"\n",
            "phc = \"/dev/ptp0\"\nerror_s = 1e-6\nsamples = 26\n",
            "phc = \"/dev/ptp0\"\nerror_s = 1e-6\nedge = \"clear\"\n",
            "pps = \"/dev/pps0\"\nerror_s = 1e-6\nkind = \"time\"\n",
            "pps = \"/dev/pps0\"\nerror_s = 1e-6\ninterval_s = 2\n",
            "pps = \"/dev/pps0\"\nerror_s = 1e-6\nsamples = 4\n",
            "error_s = 1e-6\n",
        ] {
            assert!(of(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn client_mistakes_are_refused() {
        for bad in [
            "[client]\n",
            "[client]\nservers = [\"a b\"]\n",
            "[client]\nservers = [\"x\"]\nminpoll = 3\n",
            "[client]\nservers = [\"x\"]\nmaxpoll = 18\n",
            "[client]\nservers = [\"x\"]\nsteer = \"wall\"\n",
            "[client]\nservers = [\"x\"]\nsteer = \"system\"\n",
            "[client]\nservers = [\"x\"]\nsteer = \"system\"\nbench_steer_system = false\n",
            "[client]\nservers = [\"x\"]\nsteer_on = \"oldest\"\n",
            "[client]\nservers = [\"x\"]\nserver = [\"y\"]\n",
            "[client]\nservers = [\"x\"]\n[[refclock]]\nreference_id = \"gnss\"\n",
            "[client]\nservers = [\"x\"]\n[[refclock]]\nreference_id = \"GNSS\"\n[[refclock]]\nreference_id = \"GNSS\"\n",
            "[client]\nservers = [\"x\"]\n[[refclock]]\nreference_id = \"GNSS\"\ninterval_s = 0\n",
            "listen = [\"127.0.0.1:123\"]\n[[refclock]]\nreference_id = \"GNSS\"\n",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn mistakes_are_refused() {
        for bad in [
            "listen = []\n",
            "listen = [\"localhost:123\"]\n",
            "listen = [\"127.0.0.1\"]\n",
            "listen = [\"127.0.0.1:123\"]\nallow = [\"0.0.0.0/0\"]\n",
            "listen = [\"127.0.0.1:123\"]\n[ratelimit]\nleak = 9\n",
            "listen = [\"127.0.0.1:123\"]\ncontrol_mode = 0o666\n",
            "listen = [\"127.0.0.1:123\"]\nclients = 0\n",
            "listen = [\"127.0.0.1:123\"]\nalow = [\"192.0.2.0/24\"]\n",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }
}
