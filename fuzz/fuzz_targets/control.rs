// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A line on the control socket; an offer in it is taken as far as the
//! state it would serve.
#![no_main]

use anyway_ntp::service::ClockReading;
use anyway_ntpd::control::{self, Request};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(Request::Offer(o)) = control::parse(text)
        && let Ok(offer) = o.to_offer()
    {
        for later in [0.0, 1.0, 90.0, 1e6] {
            let now = ClockReading {
                boot_s: offer.made.boot_s + later,
                ..offer.made
            };
            let s = offer.at(&now);
            assert!(s.stratum == 16 || (s.stratum < 16 && s.root_dispersion_s < 16.0));
        }
    }
});
