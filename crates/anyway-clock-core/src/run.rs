// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Running the helper programs (pmc, chronyc, journalctl) with a time limit.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// One program run: its standard output, or why there is none.
#[derive(Debug, Clone)]
pub struct Command<'a> {
    program: &'a str,
    args: &'a [String],
    timeout: Duration,
}

impl<'a> Command<'a> {
    /// A run of `program` with `args`, killed after `timeout`.
    pub fn new(program: &'a str, args: &'a [String], timeout: Duration) -> Self {
        Command {
            program,
            args,
            timeout,
        }
    }

    /// Runs it and returns its standard output (standard error is
    /// dropped). A non-zero exit is an error carrying the first line of
    /// standard error.
    pub fn output(&self) -> std::io::Result<String> {
        let mut child = std::process::Command::new(self.program)
            .args(self.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // Read both pipes on threads, so a full pipe cannot stall the child.
        let mut out = child.stdout.take().expect("piped");
        let mut err = child.stderr.take().expect("piped");
        let out_thread = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = out.read_to_string(&mut s);
            s
        });
        let err_thread = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = err.read_to_string(&mut s);
            s
        });
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if start.elapsed() >= self.timeout {
                let _ = child.kill();
                let _ = child.wait();
                // The reader threads are left to end on their own, on
                // purpose: they end when the pipes close, and a child of
                // the killed program may still hold them open. Joining
                // here could wait past the time limit this enforces.
                drop(out_thread);
                drop(err_thread);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("{} did not finish in {:?}", self.program, self.timeout),
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let stdout = out_thread.join().unwrap_or_default();
        let stderr = err_thread.join().unwrap_or_default();
        if status.success() {
            Ok(stdout)
        } else {
            Err(std::io::Error::other(format!(
                "{} exited with {}: {}",
                self.program,
                status,
                stderr.lines().next().unwrap_or("").trim()
            )))
        }
    }
}

/// A place for a client's own Unix socket (pmc binds one, and ptp4l
/// answers to it): a path inside a folder made for this one run, removed
/// with the socket when dropped.
///
/// The folder is new (creating it fails on an existing name, so nobody
/// can put the name there first) and open to its owner and group only
/// (0750: ptp4l, run in this program's group and without the power to
/// pass file permissions, still reaches the socket).
#[derive(Debug)]
pub struct ClientSocket {
    dir: PathBuf,
    path: PathBuf,
}

/// Where a client socket may go, best first: beside `near` (ptp4l's own
/// socket: a ptp4l confined by its unit sees its runtime folder, but not
/// /tmp or a user's folder), then `runtime` (`$XDG_RUNTIME_DIR`, which
/// `serve`'s unit sets to its own folder), then the temporary folder (an
/// unconfined ptp4l only).
pub fn candidates(near: &Path, runtime: Option<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = near.parent().filter(|d| !d.as_os_str().is_empty()) {
        out.push(dir.to_path_buf());
    }
    out.extend(runtime);
    out.push(std::env::temp_dir());
    out
}

impl ClientSocket {
    /// A socket path for a client of the server whose socket is `near`.
    pub fn create(prefix: &str, near: &Path) -> std::io::Result<ClientSocket> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        ClientSocket::create_in(prefix, &candidates(near, runtime))
    }

    /// A socket path in the first of `bases` that takes a new folder.
    pub fn create_in(prefix: &str, bases: &[PathBuf]) -> std::io::Result<ClientSocket> {
        use std::os::unix::fs::DirBuilderExt;
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let mut last = std::io::Error::other("no folder for a client socket");
        for base in bases {
            // A few names: one that exists already is passed over.
            for _ in 0..8 {
                let n = NEXT.fetch_add(1, Ordering::Relaxed);
                let dir = base.join(format!("anyway-clock-{prefix}.{}.{n}", std::process::id()));
                match std::fs::DirBuilder::new().mode(0o750).create(&dir) {
                    Ok(()) => {
                        // The mode asked for, whatever the umask took off.
                        // Left alone when it is right: a base with the
                        // set-group-ID bit (anyway-clock-aes70's) hands its
                        // group and the bit on, and a chmod by a user
                        // outside that group would clear it (chmod(2)).
                        use std::os::unix::fs::PermissionsExt;
                        let mode = std::fs::metadata(&dir).map(|m| m.permissions().mode());
                        if !mode.is_ok_and(|m| m & 0o777 == 0o750) {
                            let _ = std::fs::set_permissions(
                                &dir,
                                std::fs::Permissions::from_mode(0o750),
                            );
                        }
                        let path = dir.join("s");
                        return Ok(ClientSocket { dir, path });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = e,
                    Err(e) => {
                        last = e;
                        break;
                    }
                }
            }
        }
        Err(last)
    }

    /// The socket's path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ClientSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_failure_and_time_limit() {
        let none: Vec<String> = vec![];
        assert_eq!(
            Command::new("true", &none, Duration::from_secs(5))
                .output()
                .unwrap(),
            ""
        );
        let args = vec![
            "-c".to_string(),
            "echo hi; echo oops >&2; exit 3".to_string(),
        ];
        let e = Command::new("sh", &args, Duration::from_secs(5))
            .output()
            .unwrap_err();
        assert!(e.to_string().contains("oops"), "{e}");
        let args = vec!["5".to_string()];
        let e = Command::new("sleep", &args, Duration::from_millis(100))
            .output()
            .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            Command::new("/no/such/program", &none, Duration::from_secs(1))
                .output()
                .is_err()
        );
    }

    #[test]
    fn a_client_socket_gets_a_folder_of_its_own() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("anyway-clock-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let missing = base.join("missing");
        // The first place that takes a new folder is used.
        let a = ClientSocket::create_in("pmc", &[missing.clone(), base.clone()]).unwrap();
        let b = ClientSocket::create_in("pmc", &[missing.clone(), base.clone()]).unwrap();
        assert_ne!(a.path(), b.path());
        let dir = a.path().parent().unwrap().to_path_buf();
        assert_eq!(dir.parent().unwrap(), base);
        // Made by this call, for the owner and its group only: nobody else
        // can put a name in it first.
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750, "{mode:o}");
        // Dropped: the socket (had pmc made one) and the folder go.
        std::fs::write(a.path(), "").unwrap();
        drop(a);
        assert!(!dir.exists());
        drop(b);
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 0);
        // Nowhere to make one: an error, not a guessable name.
        assert!(ClientSocket::create_in("pmc", &[missing]).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_name_someone_made_first_is_never_used() {
        // M5: a local user who creates the expected name beforehand gets
        // nothing: create fails on an existing name, and the next is tried.
        let base = std::env::temp_dir().join(format!("anyway-clock-run2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let first = ClientSocket::create_in("pmc", std::slice::from_ref(&base)).unwrap();
        let taken = first.path().parent().unwrap().to_path_buf();
        drop(first);
        // Pre-create every name the next few calls would pick.
        let stem = taken.file_name().unwrap().to_str().unwrap();
        let (head, n) = stem.rsplit_once('.').unwrap();
        let n: u32 = n.parse().unwrap();
        for k in 1..=3 {
            std::fs::create_dir(base.join(format!("{head}.{}", n + k))).unwrap();
        }
        let c = ClientSocket::create_in("pmc", std::slice::from_ref(&base)).unwrap();
        let got = c
            .path()
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let got_n: u32 = got.rsplit_once('.').unwrap().1.parse().unwrap();
        assert!(got_n > n + 3, "{got}");
        drop(c);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn where_a_client_socket_may_go() {
        let near = std::path::Path::new("/run/anyway-ptp4l/ptp4l-ro");
        let c = candidates(near, Some("/run/anyway-clock".into()));
        assert_eq!(c[0], std::path::Path::new("/run/anyway-ptp4l"));
        assert_eq!(c[1], std::path::Path::new("/run/anyway-clock"));
        assert_eq!(c.last().unwrap(), &std::env::temp_dir());
        assert_eq!(candidates(near, None).len(), 2);
    }
}
