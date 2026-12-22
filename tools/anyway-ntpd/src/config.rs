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
//! ```
//!
//! An IPv6 address is IPv6 only: list `0.0.0.0:123` too for IPv4. Unknown
//! keys are refused, so a misspelt one is not silently ignored.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyway_ntp::access::AllowList;
use anyway_ntp::ratelimit::RateLimit;
use serde::Deserialize;

/// The control socket's default path.
pub const DEFAULT_CONTROL: &str = "/run/anyway-ntpd/control";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    listen: Vec<String>,
    #[serde(default)]
    allow: Vec<String>,
    control: Option<PathBuf>,
    control_mode: Option<u32>,
    clients: Option<usize>,
    ratelimit: Option<RateLimitFile>,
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
}

impl Config {
    /// Reads and checks the text of a settings file.
    pub fn parse(text: &str) -> Result<Config, String> {
        let f: File = toml::from_str(text).map_err(|e| e.to_string())?;
        if f.listen.is_empty() {
            return Err("listen: at least one address:port".into());
        }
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
        })
    }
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
