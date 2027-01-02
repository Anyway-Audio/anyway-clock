// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway-clock pin --request` with a socket for standard input and
//! output, as anyway-clock-role.socket starts it. (This being a test of the
//! program also has `cargo test --workspace` build it, which
//! anyway-clock-aes70's tests need.)

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::Command;

#[test]
fn a_role_is_kept_over_a_socket() {
    let dir = std::env::temp_dir().join(format!("anyway-clock-request-{}", std::process::id()));
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let theirs = OwnedFd::from(theirs);
    let mut child = Command::new(env!("CARGO_BIN_EXE_anyway-clock"))
        .args(["pin", "--request", "--state"])
        .arg(&dir)
        .stdin(theirs.try_clone().unwrap())
        .stdout(theirs)
        .spawn()
        .unwrap();
    // The line is enough: the sender keeps its end open for the answer.
    ours.write_all(b"backup\n").unwrap();
    let mut answer = String::new();
    ours.read_to_string(&mut answer).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(answer, "kept backup\n");
    assert_eq!(std::fs::read(dir.join("role")).unwrap(), b"backup\n");
    std::fs::remove_dir_all(&dir).unwrap();
}
