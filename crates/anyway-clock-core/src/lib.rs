// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Anyway Clock's library: everything the `anyway-clock` program does,
//! without the program, so another face (an AES70 device, a test) can sit
//! on it.
//!
//! linuxptp, chrony and gpsd do the clock work; this crate reads them,
//! decides the clock's honest quality, renders their configs and applies a
//! pinned rank.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod chrony;
pub mod files;
pub mod gpsd;
pub mod lock;
pub mod metrics;
pub mod pin;
pub mod pmc;
pub mod quality;
pub mod render;
pub mod run;
pub mod sanity;
pub mod settings;
pub mod sm;
pub mod status;
pub mod ts2phc;
