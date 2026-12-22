// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The `anyway-ntpd` program.

use std::path::PathBuf;
use std::process::ExitCode;

use anyway_ntpd::config::{Config, DEFAULT_CONTROL};
use anyway_ntpd::control::{self, Request};
use anyway_ntpd::daemon::Daemon;

const USAGE: &str = "\
anyway-ntpd: Anyway's NTP server and client

Usage:
  anyway-ntpd run [--config FILE]
      Answer NTP on the settings' listen addresses, to the allowed
      networks, rate-limited, and with a [client], follow its servers,
      pools and reference clocks. Not synchronised until an offer arrives
      on the control socket or, steering the system clock, the client
      has an update. Default settings: /etc/anyway-ntpd/ntpd.toml.
  anyway-ntpd serverstats|clients|state|sources|tracking [--control PATH]
      Ask the running daemon; prints JSON. Default control socket:
      /run/anyway-ntpd/control.
  anyway-ntpd version
";

fn value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("run") => {
            let path =
                value(&args, "--config").unwrap_or_else(|| "/etc/anyway-ntpd/ntpd.toml".into());
            let cfg = match std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|t| Config::parse(&t))
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("anyway-ntpd: {path}: {e}");
                    return ExitCode::from(2);
                }
            };
            match Daemon::bind(&cfg) {
                Ok(d) => {
                    eprintln!("anyway-ntpd: answering on {:?}", d.local_addrs());
                    d.spawn().wait();
                    ExitCode::from(1)
                }
                Err(e) => {
                    eprintln!("anyway-ntpd: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Some(cmd @ ("serverstats" | "clients" | "state" | "sources" | "tracking")) => {
            let path =
                PathBuf::from(value(&args, "--control").unwrap_or_else(|| DEFAULT_CONTROL.into()));
            let req = match cmd {
                "serverstats" => Request::Serverstats,
                "clients" => Request::Clients,
                "sources" => Request::Sources,
                "tracking" => Request::Tracking,
                _ => Request::State,
            };
            match control::ask(&path, &req) {
                Ok(v) => {
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    if v["ok"] == true {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::from(1)
                    }
                }
                Err(e) => {
                    eprintln!("anyway-ntpd: {}: {e}", path.display());
                    ExitCode::from(1)
                }
            }
        }
        Some("version") => {
            println!("anyway-ntpd {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
