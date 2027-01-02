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

The oscillator's figures are yours to state: what the data sheets give for
the TimeHAT's TCXO, and what is not published for the Pi's crystal, is in
[docs/oscillators.md](docs/oscillators.md). Until they are in clock.toml the
clock announces them as unknown, and claims class 7 for 10 s at most.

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

Download a release, check it, and let the scripts set up a fresh Raspberry
Pi OS: [docs/installing.md](docs/installing.md). By hand, or from source:
[docs/getting-started.md](docs/getting-started.md).

```sh
cargo build --release --locked -p anyway-clock-cli    # Rust 1.95 or later
target/release/anyway-clock config --config examples/timehat.toml   # only prints
```

[docs/proving.md](docs/proving.md) is the acceptance procedure before the
clock leads a network.

## Status

Beta. Parsers, quality rules, config rendering and the pin rule are tested
against recorded output and a ptp4l in a private network namespace.

- **TimeHAT:** runs on one, with a patched igc and a NEO-M9N. The whole of
  [docs/proving.md](docs/proving.md) has not been recorded on it yet.
- **plain-pi:** nothing yet sets the card's clock to TAI (no phc2sys
  unit), so a leading plain-pi serves the card's own idea of the time,
  honestly marked class 248.
- `anyway-ntpd` is not in the releases: chrony does the NTP work.
- Crates not published. No Debian package yet.

## Docs

- [docs/installing.md](docs/installing.md): install a release, upgrade, go back
- [docs/getting-started.md](docs/getting-started.md): every step by hand
- [docs/verifying-downloads.md](docs/verifying-downloads.md): what a check of a download proves
- [docs/oscillators.md](docs/oscillators.md): the oscillators' figures and their sources
- [docs/provisioning.md](docs/provisioning.md): the scripted install, and keeping a site's settings in a private repository
- [docs/proving.md](docs/proving.md): five steps before it leads a network
- [docs/design.md](docs/design.md): why a companion now, what would justify a Rust servo later
- [docs/metrics.md](docs/metrics.md): every metric
- [docs/aes70-face.md](docs/aes70-face.md): the clock on Anyway Route's routing page (off by default)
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
