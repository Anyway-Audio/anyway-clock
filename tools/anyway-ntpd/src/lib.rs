// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway-ntpd`: Anyway's NTP server (phase 2 of
//! `docs/design/ntp-daemon.md`). It answers the networks allowed, within
//! a rate limit, with the time the system clock keeps and the state its
//! maker offers over the control socket (Anyway Clock's `serve`, later the
//! daemon's own sources). With no live offer it says it is not
//! synchronised. It steers no clock.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod client;
pub mod clocks;
pub mod config;
pub mod control;
pub mod daemon;
pub mod devices;
pub mod discipline;
pub mod socket;
