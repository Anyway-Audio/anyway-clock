// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway-clock-aes70`: the clock on Anyway Route's routing page. A program
//! of its own, so that `anyway-clock serve`, which keeps the clock honest,
//! neither listens to the network for it nor carries its dependencies.
//!
//! It holds no right over the clock: it reads ptp4l's read-only socket, and
//! asks for a role through anyway-clock-role.socket (see [`role`]).

mod clock;
mod host;
mod role;

use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyway_clock_core::pmc::{Management, Pmc};
use anyway_clock_core::settings::Settings;
use anyway_control_device::model::{object_numbers, oca_subscription_manager};
use anyway_control_device::{
    Access, Authorizer, AuthzRequest, Decision, Device, DeviceInfo, Limits, Refusal, RoleAuthorizer,
};
use anyway_control_discovery::net::anyway_dns::driver::MdnsConfig;
use anyway_control_discovery::net::{
    announce_server, Announcement, AnywayEngine, ServerAnnounceOptions,
};
use anyway_control_discovery::AnywayKeys;
use anyway_control_face::id::device_id_from_eui48;
use anyway_control_face::numbers::ORGANISATION_ID;
use anyway_control_face::{FaceOptions, MutexCell};
use anyway_control_net::device::{DeviceHandle, Server};
use anyway_control_net::web::WebOptions;
use tokio::signal::unix::{signal, SignalKind};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MODEL: &str = "Anyway Clock";

/// How often ptp4l is asked: one pmc run.
const LOOK: Duration = Duration::from_secs(1);

const USAGE: &str = "\
anyway-clock-aes70: the clock on Anyway Route's routing page (AES70)

Usage:
  anyway-clock-aes70 run [options]
      Serve and announce the clock. Ends at once, with 0, unless the
      settings say `[aes70] enabled = true`.
  anyway-clock-aes70 version

Options:
  --config FILE         the settings (default /etc/anyway-clock/clock.toml)
  --state DIR           where the role is kept, read only
                        (default /var/lib/anyway-clock)
  --role-socket PATH    who keeps a role (default /run/anyway-clock-role.sock)
  --tcp ADDR:PORT       OCP.1 over TCP (default 0.0.0.0:65000)
  --websocket ADDR:PORT OCP.1 over WebSocket (default 0.0.0.0:65001)
  --no-announce         no DNS-SD

Connections from outside the local subnets are refused.
";

struct Options {
    config: PathBuf,
    paths: host::Paths,
    tcp: SocketAddr,
    websocket: SocketAddr,
    announce: bool,
}

fn options(args: &[String]) -> Result<Options, String> {
    let any = |port| SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
    let mut o = Options {
        config: "/etc/anyway-clock/clock.toml".into(),
        paths: host::Paths {
            role: "/var/lib/anyway-clock/role".into(),
            role_socket: "/run/anyway-clock-role.sock".into(),
        },
        tcp: any(65000),
        websocket: any(65001),
        announce: true,
    };
    let mut args = args.iter();
    while let Some(a) = args.next() {
        if a == "--no-announce" {
            o.announce = false;
            continue;
        }
        let mut value = || args.next().ok_or_else(|| format!("{a} needs a value"));
        let address = |v: &String| {
            v.parse::<SocketAddr>()
                .map_err(|_| format!("{a} {v:?}: give ADDR:PORT"))
        };
        match a.as_str() {
            "--config" => o.config = value()?.into(),
            "--state" => o.paths.role = Path::new(value()?).join("role"),
            "--role-socket" => o.paths.role_socket = value()?.into(),
            "--tcp" => o.tcp = address(value()?)?,
            "--websocket" => o.websocket = address(value()?)?,
            other => return Err(format!("unknown option {other:?} (see --help)")),
        }
    }
    Ok(o)
}

/// The network interface's hardware address.
fn mac(interface: &str) -> Result<[u8; 6], String> {
    let path = format!("/sys/class/net/{interface}/address");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    let bytes: Vec<u8> = text
        .trim()
        .split(':')
        .map_while(|b| u8::from_str_radix(b, 16).ok())
        .collect();
    <[u8; 6]>::try_from(bytes).map_err(|_| format!("{path}: no hardware address"))
}

/// 16 bytes from the system's random source, which tell this run from the
/// next (the device core's GetInstance).
fn instance() -> Option<[u8; 16]> {
    let mut b = [0; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .ok()
        .map(|()| b)
}

fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|n| n.trim().to_string())
        .ok()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| MODEL.into())
}

/// The engines' rule (Anyway Route's docs/aes70.md): no session may turn
/// the notifications off for every other (OcaSubscriptionManager's
/// DisableNotifications).
struct NoQuiet;

impl Authorizer for NoQuiet {
    fn decide(&self, req: &AuthzRequest<'_>) -> Decision {
        if req.ono == object_numbers::SUBSCRIPTION_MANAGER
            && req.method == oca_subscription_manager::DISABLE_NOTIFICATIONS
        {
            return Decision::Deny(Refusal::PermissionDenied);
        }
        RoleAuthorizer.decide(req)
    }
}

/// Announces the device until the returned announcement is dropped.
fn announce(server: &Server, handle: &DeviceHandle, aid: [u8; 16]) -> Result<Announcement, String> {
    let engine = AnywayEngine::start(MdnsConfig::default()).map_err(|e| format!("DNS-SD: {e}"))?;
    let mut o = ServerAnnounceOptions::default();
    // `fw`: major.minor.build, the build 0 (the full version is the
    // device manager's).
    let firmware = format!(
        "{}.{}.0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR")
    );
    o.anyway = Some(AnywayKeys::new(aid, 0, 0, firmware));
    Ok(announce_server(&engine, server, handle, o))
}

async fn serve(o: Options, settings: Settings) -> Result<(), String> {
    let pmc = Pmc {
        program: settings.linuxptp.pmc.clone(),
        uds_ro: settings.linuxptp.uds_ro.clone(),
        uds: settings.linuxptp.uds.clone(),
        domain: settings.domain,
        timeout: Duration::from_secs(3),
    };
    let aid = device_id_from_eui48(mac(&settings.interface)?);
    let name = settings.aes70.name.clone().unwrap_or_else(host_name);
    let read_only = settings.aes70.read_only;
    let mut info = DeviceInfo::default();
    info.model = MODEL.into();
    info.manufacturer = "Anyway Audio".into();
    info.name = name.clone();
    info.version = VERSION.into();
    info.organization_id = ORGANISATION_ID;
    let mut clock = host::Clock::new(settings, name, aid, instance(), o.paths);
    clock.look(&pmc.snapshot());
    let cell = MutexCell::new(clock);

    let mut device = Device::new(info, Limits::default());
    device.set_authorizer(NoQuiet);
    let face = anyway_control_face::build(&mut device, cell.clone(), FaceOptions::default())
        .map_err(|e| format!("the face could not be built: {e}"))?;
    // The peer filter's default: loopback and the local subnets.
    let mut builder = Server::open_to_everyone(device)
        .tcp(o.tcp)
        .web(o.websocket, WebOptions::device_core());
    if read_only {
        builder = builder.network_access(Access::ReadOnly);
    }
    let (server, handle) = builder
        .start()
        .await
        .map_err(|e| format!("cannot listen on {} and {}: {e}", o.tcp, o.websocket))?;
    for b in server.bound() {
        eprintln!("anyway-clock-aes70: serving {:?} on {}", b.kind, b.addr);
    }
    if read_only {
        eprintln!("anyway-clock-aes70: read only: no other machine sets the role");
    } else {
        eprintln!("anyway-clock-aes70: open: any machine of the local subnets may set the role");
    }
    let mut announcement = match o.announce {
        true => Some(announce(&server, &handle, aid)?),
        false => None,
    };

    // pmc is a program to wait for: on a thread, so that no session waits.
    let wake = Arc::new(tokio::sync::Notify::new());
    wake.notify_one();
    let (looked, told) = (cell.clone(), wake.clone());
    std::thread::spawn(move || loop {
        std::thread::sleep(LOOK);
        let snapshot = pmc.snapshot();
        if looked.lock().look(&snapshot) {
            told.notify_one();
        }
    });
    let teller = handle.clone();
    tokio::spawn(async move {
        loop {
            wake.notified().await;
            let cell = cell.clone();
            let told = teller
                .with(move |d| anyway_control_face::announce(d, &face, &cell))
                .await;
            if told.is_none() {
                break;
            }
        }
    });

    let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut int = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    let ended = tokio::select! {
        _ = term.recv() => Ok(()),
        _ = int.recv() => Ok(()),
        why = unannounced(announcement.as_mut()) => Err(why),
        r = server.run() => Err(format!("the server ended: {r:?}")),
    };
    // Withdrawn with a goodbye, so that the page drops the clock at once.
    if let Some(a) = announcement {
        a.close();
    }
    ended
}

/// Says the name the clock is announced by, and returns when it no longer
/// is, which is then an error: systemd starts the program again.
async fn unannounced(announcement: Option<&mut Announcement>) -> String {
    let Some(a) = announcement else {
        return std::future::pending().await;
    };
    let mut live = None;
    loop {
        let s = a.state();
        if s.live && s.instance != live {
            let name = s.instance.as_deref().unwrap_or_default();
            eprintln!("anyway-clock-aes70: announced as {name:?}");
            live = s.instance.clone();
        }
        if s.stopped || !a.changed().await {
            return format!("no longer announced: {:?}", s.ended);
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let o = options(args)?;
    let settings = Settings::load(&o.config).map_err(|e| e.to_string())?;
    if !settings.aes70.enabled {
        eprintln!(
            "anyway-clock-aes70: off: {} has no `enabled = true` in [aes70]",
            o.config.display()
        );
        return Ok(());
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(serve(o, settings))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let done = match args.first().map(String::as_str) {
        Some("run") => run(&args[1..]),
        Some("version" | "--version" | "-V") => {
            println!("anyway-clock-aes70 {VERSION}");
            Ok(())
        }
        Some("help" | "--help" | "-h") => {
            print!("{USAGE}");
            Ok(())
        }
        _ => Err(format!("what to do?\n\n{USAGE}")),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("anyway-clock-aes70: {e}");
            ExitCode::from(2)
        }
    }
}
