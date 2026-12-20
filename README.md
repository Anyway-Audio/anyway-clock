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
| Locked to GNSS | 6 | the lock limit (100 ns: 0x21) |
| Holdover, within its limit | 7 | limit plus stated drift, else unknown |
| Free running | 248 | unknown (0xFE) |

A TCXO or OCXO appliance announces priority1 128 locked or not: it is a
better clock than an AVIO (249). A plain-crystal Pi takes 250.

## Hardware

| Profile | Board | Time source |
|---|---|---|
| `timehat` | Raspberry Pi 5 + TimeHAT (Intel i226, GNSS, TCXO) | GNSS pulse into the i226 (ts2phc) |
| `plain-pi` | Any Raspberry Pi with a hardware-timestamping port | its own crystal |

## Quick start

```sh
cargo build --release              # Rust 1.88 or later
sudo install -m 755 target/release/anyway-clock /usr/local/bin/
sudo install -D -m 644 examples/timehat.toml /etc/anyway-clock/clock.toml
sudo $EDITOR /etc/anyway-clock/clock.toml
anyway-clock config --out /tmp/anyway-clock   # read them, then install them
anyway-clock status
```

[docs/getting-started.md](docs/getting-started.md) has the whole path.

## Status

Alpha. Parsers, quality rules, config rendering and the pin rule are tested
against recorded output. Not yet run on a TimeHAT: the GNSS path is
untested on hardware. Crates not published.

## Docs

- [docs/getting-started.md](docs/getting-started.md): install and first run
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
