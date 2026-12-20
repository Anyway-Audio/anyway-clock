// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Running the helper programs (pmc, chronyc, journalctl) with a time limit.

use std::io::Read;
use std::path::PathBuf;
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

/// A fresh path for a client's own Unix socket (pmc binds one): in
/// `$XDG_RUNTIME_DIR` when set, else the temporary folder; unique per
/// process and call.
pub fn client_socket_path(prefix: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    dir.join(format!("anyway-clock-{prefix}.{}.{n}", std::process::id()))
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
    fn client_paths_differ_per_call() {
        assert_ne!(client_socket_path("pmc"), client_socket_path("pmc"));
    }
}
