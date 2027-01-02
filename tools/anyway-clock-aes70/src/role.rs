// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Having a role kept. This program may not write the role file, nor speak
//! to ptp4l's read-write socket: it asks `anyway-clock pin --request`, which
//! anyway-clock-role.socket starts as another user, and `anyway-clock serve`
//! applies what was kept by its own rule.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyway_clock_core::pin::Role;

/// How long the answer may take. The server waits meanwhile, as it does for
/// any device that saves before it answers.
const WAIT: Duration = Duration::from_secs(2);

/// Asks for `role` and returns once it is kept on disk.
pub fn ask(socket: &Path, role: Role) -> Result<(), String> {
    let said = (|| {
        let mut s = UnixStream::connect(socket)?;
        s.set_read_timeout(Some(WAIT))?;
        s.set_write_timeout(Some(WAIT))?;
        s.write_all(format!("{role}\n").as_bytes())?;
        let mut answer = String::new();
        s.take(512).read_to_string(&mut answer)?;
        Ok::<_, std::io::Error>(answer)
    })()
    .map_err(|e| format!("{}: {e}", socket.display()))?;
    if said == format!("kept {role}\n") {
        Ok(())
    } else {
        Err(format!("{}: answered {:?}", socket.display(), said.trim()))
    }
}
