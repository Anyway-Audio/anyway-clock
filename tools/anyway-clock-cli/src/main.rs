// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway-clock`: set-up, health and control for a Raspberry Pi PTP
//! grandmaster run by linuxptp, chrony and gpsd.

mod clock;
mod http;
mod serve;
mod smtx;
mod survey;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyway_clock_core::lock::Hold;
use anyway_clock_core::pin::{self, Action, Role};
use anyway_clock_core::pmc::{Management, Pmc};
use anyway_clock_core::render;
use anyway_clock_core::settings::Settings;
use anyway_clock_core::status::{self, Programs};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_CONFIG: &str = "/etc/anyway-clock/clock.toml";
const DEFAULT_STATE: &str = "/var/lib/anyway-clock";
const DEFAULT_RUNTIME: &str = "/run/anyway-clock";

const USAGE: &str = "\
anyway-clock: set-up, health and control for a linuxptp grandmaster

Usage:
  anyway-clock status [--config FILE]
      One honest summary: what ptp4l announces, what the clock can show
      (GNSS lock, holdover, oscillator), chrony and gpsd. Exit 0 pass,
      1 warn, 2 fail.
  anyway-clock config [--config FILE] [--out DIR]
      Render ptp4l.conf, ts2phc.conf (timehat) and chrony.conf. Without
      --out, print them.
  anyway-clock pin primary|backup|auto [--config FILE]
      Keep the role and apply it now if allowed: a higher rank (priority1 1
      or 2) is taken only once the clock is locked; a lower one at once.
      `serve` applies a waiting role when the lock comes.
  anyway-clock pin --request [--state DIR]
      Read one line from standard input (primary, backup or auto), keep that
      role and answer `kept ROLE` or `refused WHY`. `serve` applies it, by
      the same rule. For anyway-clock-role.socket (docs/aes70-face.md).
  anyway-clock serve [--config FILE] [--metrics ADDR:PORT] [--apply-quality]
                     [--metrics-identities] [--interval SECONDS]
                     [--without-failsafe]
      Run: check every pass, apply the role, and with --apply-quality
      announce the quality the clock can show. --metrics serves Prometheus
      text at http://ADDR:PORT/metrics, read-only, to the local subnet.
      Nothing above class 248 is announced unless the fail-safe timer
      (anyway-clock-failsafe.timer) is active: it takes the class back
      when serve is gone. --without-failsafe, for a bench with no
      systemd, announces it anyway.
  anyway-clock survey [--seconds N]
      Average gpsd's 3D fixes for N seconds (default 600) and print the
      [gnss.survey] block for clock.toml, which the GNSS sanity check
      compares every fix with. Needs gpsd to have the receiver.
  anyway-clock version

Common options:
  --config FILE   the settings (default /etc/anyway-clock/clock.toml)
  --state DIR     the kept role (default /var/lib/anyway-clock)
  --runtime DIR   the last GNSS lock time (default /run/anyway-clock)
";

/// Options common to the commands.
struct Common {
    config: PathBuf,
    state: PathBuf,
    runtime: PathBuf,
}

impl Common {
    fn role_path(&self) -> PathBuf {
        self.state.join("role")
    }
    fn last_lock_path(&self) -> PathBuf {
        self.runtime.join("last-lock")
    }
    fn settings(&self) -> Result<Settings, String> {
        Settings::load(&self.config).map_err(|e| e.to_string())
    }
}

fn pmc_for(s: &Settings) -> Pmc {
    Pmc {
        program: s.linuxptp.pmc.clone(),
        uds_ro: s.linuxptp.uds_ro.clone(),
        uds: s.linuxptp.uds.clone(),
        domain: s.domain,
        timeout: Duration::from_secs(3),
    }
}

/// How long ago GNSS was last locked, from the file `serve` keeps.
fn since_lock(path: &Path) -> Option<Duration> {
    let text = std::fs::read_to_string(path).ok()?;
    let at: u64 = text.trim().parse().ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    now.checked_sub(at).map(Duration::from_secs)
}

fn status(common: &Common) -> Result<ExitCode, String> {
    let s = common.settings()?;
    let pmc = pmc_for(&s);
    let programs = clock::programs();
    let mut readings = status::read(&s, &pmc, &programs);
    readings.ntp = status::read_ntp(&s, &programs);
    readings.leaps = Some(status::read_leaps(&status::leapfile_path(&s)));
    let role = pin::read_role(&common.role_path()).unwrap_or(Role::Auto);
    // The alarms `serve` holds, so one pass agrees with it.
    let mut tracker = anyway_clock_core::sanity::Tracker::default();
    if let Ok(text) = std::fs::read_to_string(common.runtime.join("sanity-held")) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        tracker.restore(
            Duration::ZERO,
            anyway_clock_core::sanity::decode_held(&text, now, s.sanity.hold),
        );
    }
    // What `serve` says about the lock, so that one look at the clock goes
    // by the same rule.
    let since = since_lock(&common.last_lock_path());
    tracker.lock = std::fs::read_to_string(common.runtime.join("lock-state"))
        .ok()
        .and_then(|t| Hold::decode(&t))
        .unwrap_or_else(|| Hold::once(since));
    let report = status::assess_with(&s, readings, role, since, &mut tracker, Duration::ZERO);
    print!("{}", status::summary(&s, &report));
    // The guard, as serve sees it: without it serve announces class 248.
    match serve::guard_state("systemctl", Duration::from_secs(3)) {
        serve::Guard::Active => {
            println!("Fail-safe active (class 248 and no stratum 1 when serve is gone)")
        }
        serve::Guard::Missing(why) => {
            println!("Fail-safe MISSING, serve announces class 248 only: {why}")
        }
        serve::Guard::Unknown(why) => println!("Fail-safe not known: {why}"),
    }
    Ok(ExitCode::from(report.exit_code() as u8))
}

fn config(common: &Common, out: Option<PathBuf>) -> Result<ExitCode, String> {
    let s = common.settings()?;
    let env = render::LeapEnv::detect(&s);
    let files = render::files(&s, &env);
    if let render::LeapChoice::Neither(_) = env.choose(&s) {
        eprintln!(
            "anyway-clock: no leap seconds known here: {} is missing and chrony{} read it; chrony.conf gets leapsectz {}, which is not there either. Install tzdata and render again.",
            s.chrony.leapseclist,
            match env.chrony {
                Some(_) => " cannot",
                None => " may not",
            },
            s.chrony.leapsectz
        );
    }
    match out {
        None => {
            for f in &files {
                println!("==> {} <==", f.name);
                print!("{}", f.text);
                println!();
            }
        }
        Some(dir) => {
            std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            for f in &files {
                let path = dir.join(f.name);
                // Whole or not at all: a service restarted mid-write
                // must not read half a config.
                anyway_clock_core::files::write_atomic(&path, &f.text, true)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                println!("wrote {}", path.display());
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn pin_command(common: &Common, role: Role) -> Result<ExitCode, String> {
    let s = common.settings()?;
    pin::write_role(&common.role_path(), role)?;
    println!("role kept: {role} ({})", common.role_path().display());
    let pmc = pmc_for(&s);
    let readings = status::read(&s, &pmc, &clock::programs());
    let report = status::assess(&s, readings, role, since_lock(&common.last_lock_path()));
    match report.action {
        None => {
            println!(
                "ptp4l does not answer: the role is taken when `anyway-clock serve` next sees it."
            );
            Ok(ExitCode::from(1))
        }
        Some(Action::Keep) => {
            println!("priority1 is already {}", role.priority1(s.priority1));
            Ok(ExitCode::SUCCESS)
        }
        Some(Action::Set(v)) => {
            pmc.set_priority1(v).map_err(|e| e.to_string())?;
            println!("priority1 set to {v} ({})", report.lock.reason);
            Ok(ExitCode::SUCCESS)
        }
        Some(Action::Wait { want, reason }) => {
            println!(
                "not locked yet ({reason}): priority1 stays until then; `anyway-clock serve` sets {want} once locked"
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// `pin --request`: keeps the role that the one line of `from` names, and
/// answers on `to`. ptp4l is not touched: `serve` does that, by the rule it
/// has for every kept role.
fn pin_request(
    role_path: &Path,
    from: impl std::io::Read,
    mut to: impl std::io::Write,
) -> Result<ExitCode, String> {
    use std::io::BufRead;
    let mut line = String::new();
    // The longest role and its line end, with room to see that it is longer.
    let read = std::io::BufReader::new(from.take(16)).read_line(&mut line);
    let kept = match read {
        Err(e) => Err(format!("the request did not read: {e}")),
        Ok(_) => match line.strip_suffix('\n').and_then(Role::parse) {
            None => Err("not auto, primary or backup".to_string()),
            Some(role) => pin::write_role(role_path, role).map(|()| role),
        },
    };
    let (answer, code) = match kept {
        Ok(role) => (format!("kept {role}"), ExitCode::SUCCESS),
        Err(why) => (format!("refused {why}"), ExitCode::from(1)),
    };
    eprintln!("anyway-clock: role asked for: {answer}");
    writeln!(to, "{answer}").map_err(|e| format!("the answer could not be given: {e}"))?;
    Ok(code)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("anyway-clock: {e}");
            ExitCode::from(2)
        }
    }
}

fn run(args: &[String]) -> Result<ExitCode, String> {
    let Some(command) = args.first() else {
        print!("{USAGE}");
        return Ok(ExitCode::from(2));
    };
    let mut common = Common {
        config: PathBuf::from(DEFAULT_CONFIG),
        state: PathBuf::from(DEFAULT_STATE),
        runtime: PathBuf::from(DEFAULT_RUNTIME),
    };
    let mut out = None;
    let mut role = None;
    let mut request = false;
    let mut serve_opts = serve::Options::default();
    let mut survey_secs = 600u64;
    let mut i = 1;
    let value = |i: &mut usize, name: &str| -> Result<String, String> {
        *i += 1;
        args.get(*i)
            .cloned()
            .ok_or_else(|| format!("{name} needs a value"))
    };
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--config" => common.config = PathBuf::from(value(&mut i, a)?),
            "--state" => common.state = PathBuf::from(value(&mut i, a)?),
            "--runtime" => common.runtime = PathBuf::from(value(&mut i, a)?),
            "--out" if command == "config" => out = Some(PathBuf::from(value(&mut i, a)?)),
            "--metrics" if command == "serve" => {
                let v = value(&mut i, a)?;
                serve_opts.metrics = Some(
                    v.parse::<SocketAddr>()
                        .map_err(|_| format!("--metrics {v:?}: give ADDR:PORT"))?,
                );
            }
            "--apply-quality" if command == "serve" => serve_opts.apply_quality = true,
            "--without-failsafe" if command == "serve" => serve_opts.without_failsafe = true,
            "--metrics-identities" if command == "serve" => serve_opts.identities = true,
            "--interval" if command == "serve" => {
                let v = value(&mut i, a)?;
                let secs: u64 = v
                    .parse()
                    .ok()
                    .filter(|s| (1..=60).contains(s))
                    .ok_or_else(|| format!("--interval {v:?}: 1 to 60 seconds"))?;
                serve_opts.interval = Duration::from_secs(secs);
            }
            "--seconds" if command == "survey" => {
                let v = value(&mut i, a)?;
                survey_secs = v
                    .parse()
                    .ok()
                    .filter(|s| (10..=86_400).contains(s))
                    .ok_or_else(|| format!("--seconds {v:?}: 10 to 86400"))?;
            }
            "--request" if command == "pin" && role.is_none() => request = true,
            r if command == "pin" && !request && role.is_none() && !r.starts_with('-') => {
                role =
                    Some(Role::parse(r).ok_or_else(|| format!("{r:?}: primary, backup or auto"))?);
            }
            other => return Err(format!("{command}: unknown option {other:?} (see --help)")),
        }
        i += 1;
    }
    match command.as_str() {
        "status" => status(&common),
        "config" => config(&common, out),
        "pin" if request => pin_request(
            &common.role_path(),
            std::io::stdin().lock(),
            std::io::stdout().lock(),
        ),
        "pin" => pin_command(&common, role.ok_or("pin: give primary, backup or auto")?),
        "serve" => {
            let s = common.settings()?;
            serve_opts.rendered = common.config.parent().map(Path::to_path_buf);
            serve::run(
                &s,
                &serve_opts,
                &common.role_path(),
                &common.last_lock_path(),
                VERSION,
            )
        }
        "survey" => {
            let gpsd = Programs::default().gpsd;
            eprintln!("anyway-clock: reading gpsd at {gpsd} for {survey_secs} s");
            let fixes =
                anyway_clock_core::gpsd::watch_positions(gpsd, Duration::from_secs(survey_secs))
                    .map_err(|e| format!("gpsd at {gpsd}: {e}"))?;
            let (m, spread) = survey::mean(&fixes).ok_or(
                "no 3D fix from gpsd: does gpsd have the receiver, and the antenna the sky?",
            )?;
            print!("{}", survey::block(&m, fixes.len(), spread));
            Ok(ExitCode::SUCCESS)
        }
        "version" | "--version" | "-V" => {
            println!("anyway-clock {VERSION}");
            Ok(ExitCode::SUCCESS)
        }
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown command {other:?} (see --help)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options_are_checked_before_anything_runs() {
        assert!(run(&args(&["serve", "--interval", "0"])).is_err());
        assert!(run(&args(&["serve", "--metrics", "9101"])).is_err());
        assert!(run(&args(&["pin", "leader"])).is_err());
        assert!(run(&args(&["pin"])).is_err());
        assert!(run(&args(&["status", "--out", "x"])).is_err());
        assert!(run(&args(&["frobnicate"])).is_err());
        assert!(run(&args(&["status", "--config"])).is_err());
        assert!(run(&args(&["survey", "--seconds", "1"])).is_err());
        assert!(run(&args(&["status", "--seconds", "60"])).is_err());
    }

    #[test]
    fn a_role_asked_for_is_kept_or_refused_with_the_old_one_left() {
        let dir = std::env::temp_dir().join(format!("anyway-clock-ask-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("role");
        let ask = |text: &str| {
            let mut out = Vec::new();
            let _ = pin_request(&path, text.as_bytes(), &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(ask("primary\n"), "kept primary\n");
        assert_eq!(pin::read_role(&path), Ok(Role::Primary));
        // No line end: a request cut short is no request.
        for bad in ["", "backup", "leader\n", "\n", "backup and more\n"] {
            assert!(ask(bad).starts_with("refused "), "{bad:?}");
            assert_eq!(pin::read_role(&path), Ok(Role::Primary), "{bad:?}");
        }
        assert_eq!(ask("auto\n"), "kept auto\n");
        assert_eq!(pin::read_role(&path), Ok(Role::Auto));
        assert!(run(&args(&["pin", "--request", "primary"])).is_err());
        assert!(run(&args(&["pin", "primary", "--request"])).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_renders_an_example_to_a_folder() {
        let dir = std::env::temp_dir().join(format!("anyway-clock-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/timehat.toml");
        let code = run(&args(&[
            "config",
            "--config",
            example,
            "--out",
            dir.to_str().unwrap(),
        ]))
        .unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        for f in ["ptp4l.conf", "ts2phc.conf", "chrony.conf", "ntp-allow.txt"] {
            assert!(dir.join(f).is_file(), "{f}");
        }
        // Nothing but the four files: no temporary file is left.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_last_lock_file() {
        let dir = std::env::temp_dir().join(format!("anyway-clock-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("last-lock");
        assert_eq!(since_lock(&p), None);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::write(&p, format!("{}\n", now - 30)).unwrap();
        let d = since_lock(&p).unwrap();
        assert!((30..=32).contains(&d.as_secs()), "{d:?}");
        std::fs::write(&p, "garbage").unwrap();
        assert_eq!(since_lock(&p), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
