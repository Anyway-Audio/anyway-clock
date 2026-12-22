// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A datagram from the network: read, written back and read again; and
//! the whole server over it.
#![no_main]

use anyway_ntp::access::AllowList;
use anyway_ntp::packet::Packet;
use anyway_ntp::ratelimit::RateLimit;
use anyway_ntp::service::{ClockReading, Outcome, Service};
use anyway_ntp::time::Timestamp;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(p) = Packet::decode(data)
        && let Ok(bytes) = p.encode()
    {
        assert_eq!(Packet::decode(&bytes).as_ref(), Ok(&p));
    }
    let mut s = Service::new(
        AllowList::parse(&["192.0.2.0/24"]).unwrap(),
        RateLimit::default(),
        4,
    );
    let now = ClockReading {
        boot_s: 1.0,
        wall_minus_boot_ns: 1_797_900_000_000_000_000,
        suspended_ns: 0,
        spread_ns: 0,
    };
    let from = "192.0.2.1".parse().unwrap();
    if let Outcome::Answer(p) | Outcome::Kiss(p) =
        s.handle(data, from, Timestamp::from_bits(1), &now, 0)
    {
        // An answer is never longer than what asked for it.
        assert!(p.encode().unwrap().len() <= data.len());
        assert_eq!(p.header.stratum, 0, "no offer was made");
    }
});
