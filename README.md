# Anyway Clock

Set-up, health and control for a Raspberry Pi PTP grandmaster.

Part of [Anyway Audio](https://anyway.audio):
[Stream](https://github.com/Anyway-Audio/anyway-stream) (AES67),
[Control](https://github.com/Anyway-Audio/anyway-control) (AES70),
[Route](https://github.com/Anyway-Audio/anyway-route) (patching),
**Clock** (this one).

## What it is

linuxptp, chrony and gpsd keep the time. `anyway-clock` sets them up, says
how good the clock really is, and pins its rank.

| Command | Does |
|---|---|
| `anyway-clock config` | Renders ptp4l, ts2phc and chrony configs from one small TOML file. |
| `anyway-clock status` | One honest summary: what ptp4l announces against what the clock can show. Exit 0, 1, 2. |
| `anyway-clock pin primary\|backup\|auto` | Forces a rank through priority1 (1, 2, or automatic). A higher rank is taken only once locked. |
| `anyway-clock serve` | Applies the pin each second, optionally announces the honest quality, serves `/metrics`. |

## The rule

Every clock tells the truth: clockClass, clockAccuracy and
offsetScaledLogVariance come from what it can show (GNSS lock, holdover
time, the oscillator's stated stability), never from a wish. Rank is forced
only with priority1, which IEEE 1588-2019 9.3.4 compares first.

| State | clockClass | clockAccuracy |
|---|---|---|
| Locked to GNSS, no GNSS sanity alarm | 6 | lock limit plus the receiver's stated error, else unknown |
| Holdover, within its specification | 7 | that plus stated drift, else unknown |
| Out of holdover specification, after a lock | 187 (or AES67 150/158/166 by choice) | as holdover |
| GNSS doubted by a sanity alarm, after a lock | 187 (or 150/158/166, as above) | unknown (0xFE) |
| Free running, never locked (or doubted and never locked) | 248 | unknown (0xFE) |

Holdover's specification is AES67's: the drift budget (lock limit plus the
stated holdover drift times the time since the lock) within ±5 % of a
96 kHz period, about 521 ns, and at most `holdover_s`. With no stated
drift the clock may use the one it measured in the last minute, for 10 s
at most. It must have been locked for a minute, and once lost, class 6 (and
NTP's stratum 1) waits until the lock has stood for two minutes. A GNSS sanity alarm (the fix moved from its survey, satellites
falling sharply, GNSS time against NTP time) withholds class 6 and 7:
ts2phc still steers from the doubted GNSS, so the clock is not holding
over either ([docs/design.md](docs/design.md)).

**TODO (oscillator figures):** this README states no figures for the
TimeHAT's TCXO or the Raspberry Pi's crystal. Needed for each, from its
data sheet: the part number, the frequency tolerance over temperature and
ageing (for `oscillator.tolerance_ppm`), the holdover drift (for
`oscillator.holdover_drift_ppb`), and the Allan deviation with its τ (for
`oscillator.adev` and `adev_tau`). Until they are set in clock.toml the
clock announces these as unknown, and claims class 7 for 10 s at most.

It can serve NTP from the same clock (`[ntp]`, off by default): stratum 1
only while GNSS is locked, otherwise the stratum its NTP sources give, and
only to the networks listed.

A TCXO or OCXO appliance announces priority1 128 locked or not: it is a
better clock than an AVIO (249). A plain-crystal Pi takes 250.

## Hardware

| Profile | Board | Time source |
|---|---|---|
| `timehat` | Raspberry Pi 5 + TimeHAT (Intel i226, GNSS, TCXO) | GNSS pulse into the i226 (ts2phc) |
| `plain-pi` | A Pi whose port has a PTP clock (Pi 5, CM4, CM5; `ethtool -T`) | its own crystal |

## Quick start

```sh
cargo build --release              # Rust 1.95 or later
sudo install -m 755 target/release/anyway-clock /usr/local/bin/
sudo install -D -m 644 examples/timehat.toml /etc/anyway-clock/clock.toml
sudo $EDITOR /etc/anyway-clock/clock.toml
anyway-clock config --out /tmp/anyway-clock   # read them, then install them
sudo anyway-clock status    # root reads ts2phc's journal
```

[docs/getting-started.md](docs/getting-started.md) has the whole path by
hand; [docs/provisioning.md](docs/provisioning.md) scripts it, from a fresh
Raspberry Pi OS to the running services (`sudo ./provision/provision.sh`),
and [docs/proving.md](docs/proving.md) is the acceptance procedure before
the clock leads a network.

## Status

Alpha. Parsers, quality rules, config rendering and the pin rule are tested
against recorded output and a ptp4l in a private network namespace.

- **Not yet run on a TimeHAT:** the GNSS path is untested on hardware.
- **plain-pi:** nothing yet sets the card's clock to TAI (no phc2sys
  unit), so a leading plain-pi serves the card's own idea of the time,
  honestly marked class 248.
- Crates not published.

## Docs

- [docs/getting-started.md](docs/getting-started.md): install and first run
- [docs/provisioning.md](docs/provisioning.md): the scripted install, and keeping a site's settings in a private repository
- [docs/proving.md](docs/proving.md): five steps before it leads a network
- [docs/design.md](docs/design.md): why a companion now, what would justify a Rust servo later
- [docs/metrics.md](docs/metrics.md): every metric
- [docs/aes70-face.md](docs/aes70-face.md): the next step, a clock on the routing page
- [Wiki](https://github.com/Anyway-Audio/anyway-clock/wiki)

## Credits

Ideas from Jeff Geerling's [Time Pi](https://github.com/geerlingguy/time-pi)
and the Time Appliances Project's
[TimeHAT](https://github.com/Time-Appliances-Project/TimeHAT). No code or
text from either: see [NOTICE](NOTICE).

## Licence

AGPL-3.0-or-later ([LICENSE](LICENSE)). Commercial exceptions:
[COMMERCIAL.md](COMMERCIAL.md). Names: [TRADEMARKS.md](TRADEMARKS.md).
Contributing: [CONTRIBUTING.md](CONTRIBUTING.md).
