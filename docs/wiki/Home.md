# Anyway Clock

Set-up, health and control for a Raspberry Pi PTP grandmaster. Part of
[Anyway Audio](https://anyway.audio).

linuxptp, chrony and gpsd keep the time. `anyway-clock` renders their
configs, says how good the clock really is, and pins its rank.

## Start here

| | |
|---|---|
| Install and first run | [docs/getting-started.md](https://github.com/Anyway-Audio/anyway-clock/blob/main/docs/getting-started.md) |
| Why a companion, and when Rust takes the servo | [docs/design.md](https://github.com/Anyway-Audio/anyway-clock/blob/main/docs/design.md) |
| Metrics | [docs/metrics.md](https://github.com/Anyway-Audio/anyway-clock/blob/main/docs/metrics.md) |
| Next: the clock on the routing page | [docs/aes70-face.md](https://github.com/Anyway-Audio/anyway-clock/blob/main/docs/aes70-face.md) |

## Commands

| Command | Does |
|---|---|
| `anyway-clock config` | ptp4l, ts2phc and chrony configs from one TOML file |
| `anyway-clock status` | announced quality against what the clock can show; exit 0, 1, 2 |
| `anyway-clock pin primary\|backup\|auto` | priority1 1, 2 or automatic; higher rank only once locked |
| `anyway-clock serve` | applies the pin, `--apply-quality`, `--metrics` |

## The rule

Tell the truth about the clock; force rank only with priority1.

| State | clockClass | clockAccuracy |
|---|---|---|
| Locked to GNSS | 6 | lock limit plus the receiver's stated error, else unknown |
| Holdover, after a minute of lock; kept until back for two minutes | 7 | limit plus stated drift, else unknown |
| Free running | 248 | unknown |

A TCXO or OCXO appliance: priority1 128, locked or not. A plain crystal:
250. Pinned primary 1, backup 2. 0 is left for a person.

## Profiles

| Profile | Hardware |
|---|---|
| `timehat` | Raspberry Pi 5 + TimeHAT: i226, GNSS, TCXO |
| `plain-pi` | A Pi whose port has a PTP clock (Pi 5, CM4, CM5) |

## Status

Alpha. Tested against recorded tool output and a ptp4l in a private
network namespace. Not yet run on a TimeHAT.

## Credits

Ideas from [Time Pi](https://github.com/geerlingguy/time-pi) (Jeff
Geerling) and [TimeHAT](https://github.com/Time-Appliances-Project/TimeHAT)
(Time Appliances Project). No code or text from either.
