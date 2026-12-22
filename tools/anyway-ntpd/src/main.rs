// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The `anyway-ntpd` program.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyway_ntpd::config::{Config, DEFAULT_CONTROL};
use anyway_ntpd::control::{self, Made, OfferRequest, Request};
use anyway_ntpd::daemon::Daemon;
use nix::sys::signal::{SigSet, Signal};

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
  anyway-ntpd offer --refid ID --stratum N --root-dispersion S [--control PATH]
      For the bench: offer the system clock's state once, as of now, for
      90 s. The figures are the caller's to answer for.
  anyway-ntpd withdraw [--control PATH]
      Not synchronised from now.
  anyway-ntpd version
";

fn value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

/// A flag that SIGTERM or SIGINT sets.
fn on_signal() -> nix::Result<Arc<AtomicBool>> {
    let mut set = SigSet::empty();
    set.add(Signal::SIGTERM);
    set.add(Signal::SIGINT);
    set.thread_block()?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        if set.wait().is_ok() {
            flag.store(true, Ordering::Relaxed);
        }
    });
    Ok(stop)
}

fn offer(args: &[String]) -> Result<OfferRequest, String> {
    let need = |flag: &str| value(args, flag).ok_or(format!("{flag} is needed"));
    Ok(OfferRequest {
        made: Made::now().map_err(|e| e.to_string())?,
        leap: "none".into(),
        stratum: need("--stratum")?
            .parse()
            .map_err(|e| format!("--stratum: {e}"))?,
        precision: anyway_ntp::net::measure_precision(),
        root_delay_s: 0.0,
        root_dispersion_s: need("--root-dispersion")?
            .parse()
            .map_err(|e| format!("--root-dispersion: {e}"))?,
        reference_id: need("--refid")?,
        reference_age_s: 0.0,
        dispersion_rate: anyway_ntp::PHI,
        valid_for_s: anyway_ntp::service::MAX_OFFER_S,
    })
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
            // systemd stops it with SIGTERM: the clock is then left at a
            // frequency it can run on. Blocked before any thread starts, so
            // that every one has it blocked, and only the waiter takes it.
            let stop = match on_signal() {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("anyway-ntpd: signals: {e}");
                    return ExitCode::from(1);
                }
            };
            match Daemon::bind(&cfg) {
                Ok(d) => {
                    eprintln!("anyway-ntpd: answering on {:?}", d.local_addrs());
                    d.spawn().wait(&stop);
                    if stop.load(Ordering::Relaxed) {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::from(1)
                    }
                }
                Err(e) => {
                    eprintln!("anyway-ntpd: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Some(
            cmd @ ("serverstats" | "clients" | "state" | "sources" | "tracking" | "offer"
            | "withdraw"),
        ) => {
            let path =
                PathBuf::from(value(&args, "--control").unwrap_or_else(|| DEFAULT_CONTROL.into()));
            let req = match cmd {
                "serverstats" => Request::Serverstats,
                "clients" => Request::Clients,
                "sources" => Request::Sources,
                "tracking" => Request::Tracking,
                "withdraw" => Request::Withdraw,
                "offer" => match offer(&args) {
                    Ok(o) => Request::Offer(o),
                    Err(e) => {
                        eprintln!("anyway-ntpd: offer: {e}");
                        return ExitCode::from(2);
                    }
                },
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
