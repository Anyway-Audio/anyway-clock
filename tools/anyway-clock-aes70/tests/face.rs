// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The program as a controller meets it, on loopback and never announced:
//! pmc is a script that prints a recorded answer, and a thread stands in for
//! anyway-clock-role.socket, running the real `anyway-clock pin --request`.

use std::io::{BufRead, BufReader};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyway_control_client::model::OcaStatus;
use anyway_control_client::ocp1::{Decode, Reader};
use anyway_control_client::{Call, Caller, Error};
use anyway_control_face::numbers::{clock_role, device as d, objects};
use anyway_control_face::wire::{DeviceClockEntry, HistoryEntry};
use anyway_control_net::controller::{connect_tcp, Client};

struct Face {
    dir: PathBuf,
    child: Child,
    tcp: String,
    web: String,
}

impl Drop for Face {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/anyway-clock-core/tests/fixtures")
        .join(name)
}

/// The program `anyway-clock`, built beside this package's own.
fn anyway_clock() -> PathBuf {
    let p = Path::new(env!("CARGO_BIN_EXE_anyway-clock-aes70")).with_file_name("anyway-clock");
    assert!(
        p.exists(),
        "{} is not built: cargo test --workspace, or cargo build -p anyway-clock-cli first",
        p.display()
    );
    p
}

impl Face {
    fn command(dir: &Path) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_anyway-clock-aes70"));
        c.args(["run", "--no-announce", "--tcp", "127.0.0.1:0"]);
        c.args(["--websocket", "127.0.0.1:0", "--config"]);
        c.arg(dir.join("clock.toml"));
        c.arg("--state").arg(dir);
        c.arg("--role-socket").arg(dir.join("role.sock"));
        // No need of a place beside ptp4l's socket.
        c.env("XDG_RUNTIME_DIR", dir);
        c.stderr(Stdio::piped());
        c
    }

    fn folder(name: &str, aes70: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("anyway-clock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pmc = dir.join("pmc");
        std::fs::write(&pmc, format!("#!/bin/sh\ncat {}/said\n", dir.display())).unwrap();
        std::fs::set_permissions(&pmc, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            dir.join("clock.toml"),
            format!(
                "profile = \"timehat\"\ninterface = \"lo\"\n[linuxptp]\npmc = \"{}\"\n{aes70}",
                pmc.display()
            ),
        )
        .unwrap();
        dir
    }

    fn start(name: &str, aes70: &str) -> Face {
        let dir = Face::folder(name, aes70);
        std::fs::copy(fixture("pmc-leading-gnss.txt"), dir.join("said")).unwrap();
        let mut child = Face::command(&dir).spawn().unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut bound = Vec::new();
        while bound.len() < 2 {
            let line = lines.next().expect("it ended").unwrap();
            if let Some((_, addr)) = line.split_once(" on 127") {
                bound.push(format!("127{addr}"));
            }
        }
        std::thread::spawn(move || lines.for_each(drop));
        let web = bound.pop().unwrap();
        let tcp = bound.pop().unwrap();
        Face {
            dir,
            child,
            tcp,
            web,
        }
    }

    /// What systemd does for anyway-clock-role.socket: a program for each
    /// connection, its standard input and output the socket.
    fn keep_roles(&self) {
        let listener = UnixListener::bind(self.dir.join("role.sock")).unwrap();
        let state = self.dir.clone();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let s = OwnedFd::from(s.unwrap());
                let _ = Command::new(anyway_clock())
                    .args(["pin", "--request", "--state"])
                    .arg(&state)
                    .stdin(s.try_clone().unwrap())
                    .stdout(s)
                    .status();
            }
        });
    }

    fn says(&self, name: &str) {
        let new = self.dir.join("said.new");
        std::fs::copy(fixture(name), &new).unwrap();
        std::fs::rename(new, self.dir.join("said")).unwrap();
    }

    fn role(&self) -> String {
        std::fs::read_to_string(self.dir.join("role")).unwrap_or_default()
    }
}

async fn clock(c: &Client) -> DeviceClockEntry {
    c.call(Call::new(objects::DEVICE, d::GET_CLOCK, &(), |_, b| {
        DeviceClockEntry::decode(&mut Reader::new(b))
    }))
    .await
    .unwrap()
}

async fn set(c: &Client, domain: u8, p1: u8, p2: u8, never: bool) -> Result<(), Error> {
    let p = (domain, p1, p2, never);
    c.call(Call::new(
        objects::DEVICE,
        d::SET_CLOCK_SETTINGS,
        &p,
        |_, _| Ok(()),
    ))
    .await
}

#[track_caller]
fn refused(r: Result<(), Error>, with: OcaStatus) {
    match r {
        Err(Error::Status(s)) if s == with => {}
        other => panic!("{other:?}, not {with:?}"),
    }
}

fn on_one_thread(f: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f);
}

async fn until(c: &Client, what: &str, ok: impl Fn(&DeviceClockEntry) -> bool) -> DeviceClockEntry {
    let since = Instant::now();
    loop {
        let e = clock(c).await;
        if ok(&e) {
            return e;
        }
        assert!(since.elapsed() < Duration::from_secs(10), "{what}: {e:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[test]
fn a_controller_reads_the_clock_and_has_its_role_kept() {
    let face = Face::start(
        "aes70-role",
        "[aes70]\nenabled = true\nname = \"Roof clock\"\n",
    );
    on_one_thread(async {
        let c = connect_tcp(face.tcp.as_str(), Default::default())
            .await
            .unwrap();
        let e = clock(&c).await;
        assert_eq!(e.clock.role, clock_role::LEADING);
        assert_eq!((e.clock.own_class, e.clock.own_accuracy), (6, 0x21));
        // Automatic reads 250 in the settings, as an engine's.
        assert_eq!((e.priority1, e.priority2, e.never_lead), (250, 128, false));
        let domain = e.clock.domain;

        // Nobody there to keep it: an error, and nothing changed.
        refused(set(&c, domain, 1, 128, false).await, OcaStatus::DeviceError);
        assert_eq!(clock(&c).await.priority1, 250);

        face.keep_roles();
        set(&c, domain, 1, 128, false).await.unwrap();
        assert_eq!(face.role(), "primary\n");
        let e = clock(&c).await;
        assert_eq!(e.priority1, 1);
        // Kept, and not yet taken: what ptp4l announces is said as it is.
        assert_ne!(e.clock.own_priority1, 1);

        // Nothing but a role, and in the clock's own domain.
        for (dom, p1, p2, never) in [
            (domain, 0, 128, false),
            (domain, 3, 128, false),
            (domain, 128, 128, false),
            (domain, 2, 1, false),
            (domain, 2, 128, true),
            (domain + 1, 2, 128, false),
        ] {
            refused(
                set(&c, dom, p1, p2, never).await,
                OcaStatus::ParameterOutOfRange,
            );
        }
        assert_eq!(face.role(), "primary\n");

        set(&c, domain, 2, 128, false).await.unwrap();
        assert_eq!(face.role(), "backup\n");
        // A role set at the machine itself shows too.
        std::fs::write(face.dir.join("role"), "auto\n").unwrap();
        until(&c, "the role set by hand", |e| e.priority1 == 250).await;

        let lines: Vec<HistoryEntry> = c
            .call(Call::new(
                objects::DEVICE,
                d::GET_HISTORY,
                &(20u16,),
                |_, b| Vec::decode(&mut Reader::new(b)),
            ))
            .await
            .unwrap();
        let lines: Vec<&str> = lines.iter().map(|l| l.line.as_str()).collect();
        assert_eq!(
            lines[..3],
            [
                "clock role set to automatic (by quality), was pinned backup (priority1 2)",
                "clock role set to pinned backup (priority1 2), was pinned primary (priority1 1)",
                "clock role set to pinned primary (priority1 1), was automatic (by quality)",
            ]
        );
        assert!(lines[3].contains("(GNSS)"), "{lines:?}");

        // ptp4l gone: no clock, and none of its last good words.
        face.says("pmc-no-answer.txt");
        let e = until(&c, "ptp4l gone", |e| e.clock.role == clock_role::NONE).await;
        assert_eq!((e.clock.known, e.clock.own_class), (0, 0));
        face.says("pmc-following.txt");
        until(&c, "following", |e| e.clock.role == clock_role::FOLLOWING).await;
    });
}

/// "Done" only for a role that is kept: one changed at the machine since the
/// last look is not taken for the one asked for.
#[test]
fn a_role_changed_at_the_machine_a_moment_ago_is_set_again() {
    let face = Face::start("aes70-since", "[aes70]\nenabled = true\n");
    face.keep_roles();
    on_one_thread(async {
        let c = connect_tcp(face.tcp.as_str(), Default::default())
            .await
            .unwrap();
        let domain = clock(&c).await.clock.domain;
        set(&c, domain, 2, 128, false).await.unwrap();
        std::fs::write(face.dir.join("role"), "primary\n").unwrap();
        set(&c, domain, 2, 128, false).await.unwrap();
        assert_eq!(face.role(), "backup\n");
    });
}

#[test]
fn a_controller_that_hurries_is_told_not_yet() {
    let face = Face::start("aes70-burst", "[aes70]\nenabled = true\n");
    face.keep_roles();
    on_one_thread(async {
        let c = connect_tcp(face.tcp.as_str(), Default::default())
            .await
            .unwrap();
        let domain = clock(&c).await.clock.domain;
        for i in 0..5 {
            set(&c, domain, 1 + i % 2, 128, false).await.unwrap();
        }
        refused(
            set(&c, domain, 2, 128, false).await,
            OcaStatus::ProcessingFailed,
        );
        // The same role again is no change, and is not asked for.
        set(&c, domain, 1, 128, false).await.unwrap();
        assert_eq!(face.role(), "primary\n");
    });
}

#[test]
fn the_page_s_way_in_is_a_websocket_for_pages_of_this_network() {
    use std::io::{Read, Write};
    let face = Face::start("aes70-web", "[aes70]\nenabled = true\n");
    let answer = |origin: &str| {
        let mut s = std::net::TcpStream::connect(&face.web).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "GET / HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: AES70-OCP.1\r\nOrigin: {origin}\r\n\r\n",
            face.web
        )
        .unwrap();
        let mut b = [0; 12];
        s.read_exact(&mut b).unwrap();
        String::from_utf8_lossy(&b).into_owned()
    };
    assert_eq!(answer("http://127.0.0.1:8080"), "HTTP/1.1 101");
    assert_ne!(answer("http://example.com"), "HTTP/1.1 101");
}

#[test]
fn off_unless_asked_for() {
    for aes70 in ["", "[aes70]\nname = \"Roof clock\"\n"] {
        let dir = Face::folder("aes70-off", aes70);
        let out = Face::command(&dir).output().unwrap();
        assert!(out.status.success());
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(said.contains(": off: "), "{said}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
