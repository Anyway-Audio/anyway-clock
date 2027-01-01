// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Sends the ST 2059-2 SM TLV management message (see
//! [`anyway_clock_core::sm`]) beside ptp4l: once a pass (one second by
//! default) while the timing is `st2059-2`, `[st2059] sm_tlv` is on (it
//! is off by default) and
//! ptp4l's port leads.
//!
//! It goes to 224.0.1.129, UDP port 320, out of the PTP interface, with
//! the TTL ptp4l uses (1), the settings' DSCP, and multicast loopback off
//! so this host's own ptp4l does not receive it. The UDP source port is an
//! ephemeral one: ptp4l holds 320. Followers that check the source port
//! of management messages (none known; UNVERIFIED) would not take it.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};

use anyway_clock_core::settings::{Settings, Timing};
use anyway_clock_core::sm::{self, LeapTable, Metadata, PortIdentity};
use anyway_clock_core::status::Report;

/// Why no message goes out on a pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skip {
    /// Not the `st2059-2` timing, or `sm_tlv = false`.
    Off,
    /// ptp4l's port does not lead (or ptp4l does not answer).
    NotLeading,
    /// ptp4l's port identity could not be read.
    NoIdentity(String),
    /// No leap-seconds entry covers now: currentLocalOffset is not known.
    NoLeapTable,
}

impl std::fmt::Display for Skip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Skip::Off => f.write_str("off"),
            Skip::NotLeading => f.write_str("not leading"),
            Skip::NoIdentity(t) => write!(f, "cannot read ptp4l's port identity {t:?}"),
            Skip::NoLeapTable => f.write_str("no leap-seconds entry covers now"),
        }
    }
}

/// Whether the settings ask for the SM TLV at all.
pub fn wanted(settings: &Settings) -> bool {
    settings.timing == Timing::St2059 && settings.st2059.sm_tlv
}

/// The message to send on this pass, or why none.
pub fn message(
    settings: &Settings,
    report: &Report,
    leaps: &LeapTable,
    unix_now: i64,
    sequence: u16,
) -> Result<[u8; sm::MESSAGE_LEN], Skip> {
    if !wanted(settings) {
        return Err(Skip::Off);
    }
    let pmc = &report.readings.pmc;
    let port = match (&pmc.port, pmc.leading()) {
        (Ok(p), Some(true)) if p.state.leads() => p,
        _ => return Err(Skip::NotLeading),
    };
    let id = PortIdentity::parse(&port.port_identity)
        .ok_or_else(|| Skip::NoIdentity(port.port_identity.clone()))?;
    let md =
        Metadata::at(&settings.st2059, report.state, leaps, unix_now).ok_or(Skip::NoLeapTable)?;
    Ok(sm::encode(
        &md,
        &id,
        settings.domain,
        sequence,
        settings.st2059.boundary_hops,
    ))
}

/// The IPv4 address of `interface`, for IP_MULTICAST_IF.
pub fn interface_v4(interface: &str) -> Option<Ipv4Addr> {
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find_map(|i| match (i.name == interface, i.addr) {
            (true, if_addrs::IfAddr::V4(v4)) => Some(v4.ip),
            _ => None,
        })
}

/// A socket for the messages: out of `via`, TTL 1, the DSCP, no loopback.
pub fn socket(via: Ipv4Addr, dscp: u8) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_multicast_if_v4(&via)?;
    s.set_multicast_ttl_v4(1)?;
    s.set_multicast_loop_v4(false)?;
    s.set_tos_v4(u32::from(dscp) << 2)?;
    s.bind(&SocketAddr::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).into())?;
    Ok(s.into())
}

/// Where the messages go: the PTP primary group, port 320.
pub fn destination() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::from(sm::PTP_PRIMARY_IPV4), sm::GENERAL_PORT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyway_clock_core::pin::Role;
    use anyway_clock_core::pmc::{parse, Snapshot};
    use anyway_clock_core::status::{assess, Readings};
    use anyway_clock_core::{chrony, gpsd, ts2phc};

    const LEAPS: &str = "2272060800\t10\n3692217600\t37\n";
    const JAN_2027: i64 = 1_798_761_600;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/../../crates/anyway-clock-core/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn report(settings: &Settings, pmc: &str) -> Report {
        let readings = Readings {
            pmc: Snapshot::from_reply(&parse(&fixture(pmc))),
            ts2phc: Some(Ok(ts2phc::last_sample(&fixture("ts2phc-journal.txt")))),
            gpsd: Ok(gpsd::parse(&fixture("gpsd-no-device.jsonl"))),
            chrony: Ok(chrony::parse_tracking(&fixture("chronyc-tracking-phc.csv")).unwrap()),
            chrony_sources: Ok(chrony::parse_sources(&fixture("chronyc-sources.csv")).unwrap()),
            leaps: None,
            chrony_leap: None,
            ts2phc_recent: None,
            igc_patched: None,
            leaps_refused: None,
            unix_now: 1_798_761_600,
            ntp: None,
            uptime: None,
        };
        assess(settings, readings, Role::Auto, None)
    }

    fn st2059() -> Settings {
        Settings::parse(
            "profile = \"timehat\"\ninterface = \"eth1\"\ntiming = \"st2059-2\"\ndomain = 110\n[st2059]\nsm_tlv = true\n",
        )
        .unwrap()
    }

    #[test]
    fn sent_only_when_leading_under_st2059() {
        let leaps = LeapTable::parse(LEAPS);
        let s = st2059();
        let r = report(&s, "pmc-leading.txt");
        let m = message(&s, &r, &leaps, JAN_2027, 7).unwrap();
        assert_eq!(m[0] & 0x0F, 13);
        assert_eq!(m[4], 110);
        assert_eq!(u16::from_be_bytes([m[30], m[31]]), 7);
        // Locked to GNSS in the fixtures: gmLockingStatus 4.
        assert_eq!(m[48 + 18], 4);
        // The port identity is ptp4l's own.
        let pmc_id = r.readings.pmc.port.as_ref().unwrap().port_identity.clone();
        assert_eq!(
            PortIdentity::parse(&pmc_id).unwrap().clock,
            <[u8; 8]>::try_from(&m[20..28]).unwrap()
        );
        // Following: nothing.
        let f = report(&s, "pmc-following.txt");
        assert_eq!(message(&s, &f, &leaps, JAN_2027, 0), Err(Skip::NotLeading));
        // No ptp4l: nothing.
        let n = report(&s, "pmc-no-answer.txt");
        assert_eq!(message(&s, &n, &leaps, JAN_2027, 0), Err(Skip::NotLeading));
        // No leap table: nothing, rather than a guessed local offset.
        assert_eq!(
            message(&s, &r, &LeapTable::default(), JAN_2027, 0),
            Err(Skip::NoLeapTable)
        );
        // The media timing, or switched off: nothing.
        let media = Settings::parse("profile = \"timehat\"\ninterface = \"eth1\"\n").unwrap();
        assert_eq!(message(&media, &r, &leaps, JAN_2027, 0), Err(Skip::Off));
        for extra in ["", "[st2059]\nsm_tlv = false\n"] {
            let off = Settings::parse(&format!(
                "profile = \"timehat\"\ninterface = \"eth1\"\ntiming = \"st2059-2\"\n{extra}"
            ))
            .unwrap();
            assert_eq!(message(&off, &r, &leaps, JAN_2027, 0), Err(Skip::Off));
        }
    }

    #[test]
    fn a_message_crosses_loopback_whole() {
        // Unicast on loopback only: no multicast, no PTP domain on a
        // network.
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let s = st2059();
        let r = report(&s, "pmc-leading.txt");
        let m = message(&s, &r, &LeapTable::parse(LEAPS), JAN_2027, 1).unwrap();
        let tx = socket(Ipv4Addr::LOCALHOST, 46).unwrap();
        tx.send_to(&m, rx.local_addr().unwrap()).unwrap();
        let mut buf = [0u8; 200];
        let (n, _) = rx.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], &m[..]);
        assert_eq!(destination().to_string(), "224.0.1.129:320");
    }
}
