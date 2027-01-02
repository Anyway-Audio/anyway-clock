// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A controller for the tests and the bench: reads the clock of an Anyway
//! device over AES70 (OCP.1 over TCP), or sets its role first, as Anyway
//! Route's page does.
//!
//! `ask ADDR:PORT [primary|backup|auto]` prints one line, `key=value` pairs.

use anyway_control_client::ocp1::{Decode, Reader};
use anyway_control_client::{Call, Caller, Error};
use anyway_control_face::numbers::{device, objects};
use anyway_control_face::wire::DeviceClockEntry;
use anyway_control_net::controller::{connect_tcp, Client};

async fn clock(c: &Client) -> Result<DeviceClockEntry, Error> {
    c.call(Call::new(
        objects::DEVICE,
        device::GET_CLOCK,
        &(),
        |_, b| DeviceClockEntry::decode(&mut Reader::new(b)),
    ))
    .await
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let usage = "usage: ask ADDR:PORT [primary|backup|auto]";
    let c = connect_tcp(args.first().ok_or(usage)?.as_str(), Default::default()).await?;
    let now = clock(&c).await?;
    if let Some(role) = args.get(1) {
        let priority1: u8 = match role.as_str() {
            "primary" => 1,
            "backup" => 2,
            "auto" => 250,
            _ => return Err(usage.into()),
        };
        let to = (now.clock.domain, priority1, now.priority2, now.never_lead);
        c.call(Call::new(
            objects::DEVICE,
            device::SET_CLOCK_SETTINGS,
            &to,
            |_, _| Ok(()),
        ))
        .await?;
    }
    let DeviceClockEntry {
        clock: e,
        priority1,
        ..
    } = clock(&c).await?;
    println!(
        "kept={priority1} role={} locked={} domain={} own={} priority1={} class={} accuracy=0x{:02X} leader={} offset={}",
        e.role, e.locked, e.domain, e.own_identity, e.own_priority1, e.own_class, e.own_accuracy, e.leader_identity, e.offset_ns
    );
    Ok(())
}
