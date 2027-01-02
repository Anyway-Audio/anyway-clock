# Provisioning

`provision/` turns a fresh Raspberry Pi OS Lite (64-bit, Debian 13) into
the clock, in one flow. Each step is a shell script you can
read and run alone; every one is idempotent, so running it again is always
safe. They are the scripted form of [getting-started.md](getting-started.md);
where they overlap with `anyway-clock config`, they call it.

## The site folder

Everything particular to one machine lives in a folder of its own, outside
this repository's files: `site/` at the top of the checkout (it is in
`.gitignore`), or the folder `ANYWAY_SITE_DIR` names.

| File | What | Start from |
|---|---|---|
| `site/site.env` | the account and SSH key, the host name, the PTP port's address, the igc driver zip, `anyway-clock serve` options | [provision/site.example.env](../provision/site.example.env) |
| `site/clock.toml` | anyway-clock's settings: profile, interface, domain, priorities, receiver | [examples/timehat.toml](../examples/timehat.toml) or [examples/plain-pi.toml](../examples/plain-pi.toml) |
| `site/pre-provision` | optional: an executable your site runs first; a failure stops the run | |

`interface = "auto"` in `site/clock.toml` means the port bound to the igc
driver (the TimeHAT's i226). Provisioning writes the name it finds into the
installed copy, `/etc/anyway-clock/clock.toml`.

A private repository of your own can carry `site/` and pull this one in as
an upstream: see "Keeping a site in git" below.

## The flow

1. Flash Raspberry Pi OS Lite 64-bit (set the admin account, turn on SSH),
   fit the hardware, boot, log in over SSH, unpack a release
   ([installing.md](installing.md)) or clone this repository.
2. Fill in `site/site.env` and `site/clock.toml`. Set `domain` to a free
   proving domain: the services start serving on it, and examples/ say 0.
   Move to the production domain after [proving.md](proving.md).
3. An unpacked release has the program. From a clone, build `anyway-clock`
   for the Pi: `cargo build --release --locked` on the
   Pi, or a cross build for `aarch64-unknown-linux-gnu` copied over, named
   in `ANYWAY_CLOCK_BIN`.
4. `sudo ./provision/provision.sh`. On the timehat profile the first run
   writes the boot overlay and builds the patched igc, then asks for a
   reboot.
5. `sudo reboot`, then `sudo ./provision/provision.sh` again: the NIC
   check, the rendered configs, the services.
6. `sudo anyway-clock status`, then [proving.md](proving.md).

Before the hardware is in, `sudo ./provision/provision.sh --pre-hat` runs
only the steps that need none: SSH by key, packages, host name, journal,
watchdog, firewall, unattended upgrades, chrony on NTP, the recorder's
files. It needs no reboot and serves no PTP.

## The steps

| Step | Does | Stage |
|---|---|---|
| `08-security.sh` | unattended security updates (no automatic reboot, kernel held); SSH by key only, after checking the key is installed | pre-HAT |
| `01-packages.sh` | linuxptp, chrony, ethtool, nftables and the rest; dkms and kernel headers on timehat | pre-HAT |
| `05-identity-network.sh` | host name (and `/etc/hosts`, and keeps cloud-init from resetting it); the PTP port's static address when `NET_APPLY=yes` and the port exists | pre-HAT (the address once the port exists) |
| `09-base-system.sh` | persistent journal with a cap, hardware watchdog, chrony, the firewall (PTP management only from `PTP_MANAGERS`) | pre-HAT |
| `02-overlay.sh` | timehat: the PCIe x1 and UART lines in a marked block of `config.txt` | full |
| `03-igc-ppsfix.sh` | timehat: downloads the zip you named, checks its SHA-256, builds and installs it with DKMS | full |
| `04-nic-check.sh` | hardware timestamps and a PTP clock on the port; on timehat the patched igc and the GNSS serial port | full |
| `06-ptp-services.sh` | installs the program and the settings, renders the configs with `anyway-clock config`, replaces chrony.conf, installs and starts the units in `contrib/systemd`; on timehat a udev link `/dev/ptp-<port>` for the card's clock, which chrony.conf names (chrony before 4.7 takes no interface name) | full |
| `10-aes70-face.sh` | the clock on Anyway Route's routing page, when clock.toml says `[aes70] enabled = true`; takes it away when it does not ([aes70-face.md](aes70-face.md)) | full |
| `07-monitoring.sh` | the recorder: one `anyway-clock status` line in the journal every 10 s | both |

What runs afterwards:

| Unit | What |
|---|---|
| `anyway-ts2phc` | timehat: steers the i226's clock to the GNSS pulse |
| `anyway-clock-pulse-guard.timer` | timehat: starts `anyway-ts2phc` again when it runs and hears no pulse |
| `anyway-ptp4l` | serves PTP from the card's clock (`free_running 1` on timehat) |
| `chrony` | the system clock: the card's clock (`refclock PHC`, TAI to UTC) on timehat, NTP on plain-pi |
| `anyway-clock` | `serve --apply-quality`: the honest quality, the pinned role, metrics if asked |
| `anyway-clock-record.timer` | the record line (`journalctl -t anyway-clock-record`) |

## Leap seconds for chrony

On timehat the card's clock runs on TAI (`refclock PHC ... tai`), so chrony
must know the leap seconds to turn it into UTC. Without them it logs
"failed leap second check, ignoring", takes nothing from the card
(`chronyc sources` shows `GNSS` with reach 0) and keeps the system clock on
NTP. `anyway-clock config` therefore writes, by what the machine has:

- chrony 4.6 or later (Debian 13 has 4.6) and the list there:
  `leapseclist <chrony.leapseclist>`, by default the `gnss.leapfile` of the
  profile, else `/usr/share/zoneinfo/leap-seconds.list`: the file ts2phc and
  `serve` read too. chrony's NEWS has `leapseclist` new in 4.6.
- an older chrony, or no list, and the zone `chrony.leapsectz` exists
  (default `right/UTC`): `leapsectz`. Debian 13's tzdata has no `right/`
  zones. The key stays readable for settings files written before.
- neither: `leapsectz` with a comment saying so, and `config` says so on
  standard error. Install `tzdata` and render again.

`anyway-clock status` reads `/etc/chrony/chrony.conf` and says `WARN
system clock ... chrony does not use the card's clock (GNSS): no leap
seconds known (<file> is missing)` with the remedy (render again, install
chrony.conf, restart chrony; re-running provisioning does all three). It
also warns when chrony has the card's clock as a source and has never had a
sample from it (reach 0). It warns 60 days before the list expires (`WARN
leap seconds`): `apt upgrade` brings a newer tzdata and with it a new list.

## The firewall and PTP management

`09-base-system.sh` installs provision/files/nftables.conf with the two
manager sets filled from `PTP_MANAGERS` in site.env (addresses or
prefixes, IPv4 and IPv6). PTP management messages (messageType 13 on UDP
319 and 320: pmc's GET, SET and COMMAND, their replies, and other
grandmasters' ST 2059-2 SM TLVs) from any other host are dropped and
counted (`nft list counter inet anyway_clock ptp_management_dropped`);
the listed hosts' are limited to 20 a second, burst 40. Empty, the
default: none from the network. `anyway-clock` itself talks to ptp4l over
its local sockets. `scripts/test-firewall.sh` runs these rules in a
private network namespace (no root needed). [proving.md](proving.md) step
6 is the bench check that ptp4l itself refuses a network SET.

## The firewall and the AES70 face

With `[aes70] enabled = true` in clock.toml, `09-base-system.sh` opens TCP
65000 and 65001 to private and link-local IPv4 addresses; without it they
stay shut. The program itself takes connections only from the subnets this
machine is in.

## The firewall and NTP

With `[ntp] serve = true` in clock.toml, `09-base-system.sh` fills the
firewall's two NTP client sets from `[ntp] allow` (it asks the
anyway-clock program to render them, so the program must be there:
`ANYWAY_CLOCK_BIN`, or a release build in the repository) and lets UDP
123 in from those networks only. Without the program, or with one older
than `[ntp]`, it warns and NTP stays closed. `06-ptp-services.sh` renders
chrony.conf with the same `allow` lines and, on timehat, the card
`noselect`; `anyway-clock-ntp-gate.path` and the fail-safe let chrony
select it only while `serve` says GNSS is locked
(see [design.md](design.md), "No stale claim"). Point clients at
the address of the port they reach; DHCP option 42 ("NTP servers") is the
usual way to hand it out.

## The driver and `gnss.pulse_width_ns`

The default, 500 ms, is for the patched igc, which stamps rising edges only.
**With the stock igc, which stamps both edges, state the receiver's real
pulse width in clock.toml (NEO-M9N: `pulse_width_ns = 100000000`): with
the default the falling edge can be taken for a second.** `04-nic-check.sh`
and `anyway-clock status` warn about it.

## The surveyed position (optional)

The GNSS sanity check compares every fix with a surveyed antenna position
in clock.toml's `[gnss.survey]`. `anyway-clock survey --seconds 3600`
averages gpsd's 3D fixes and prints the block; take it once, with the
antenna where it will stay. It needs gpsd to have the receiver. On the
timehat profile ts2phc holds the receiver's port, so gpsd has none, and
the position (and satellite) checks then say "not checked" day to day;
a survey there helps only on a set-up where gpsd shares the receiver.
On the TimeHAT only the NTP check runs. One way to share it, not built
and UNVERIFIED: gpsd owns the serial port and ts2phc takes its time of
day over TCP (`ts2phc.nmea_remote_host`, `ts2phc.nmea_remote_port`). To take one anyway: stop
`anyway-ts2phc` (the clock goes to holdover), run
`sudo gpsd -N -n /dev/ttyAMA0` in another shell, run the survey, stop gpsd
and start `anyway-ts2phc`.

## Updates

Security updates install by themselves and the Pi never reboots by itself.
The kernel and firmware are held: the patched igc is built per kernel, for
the running one. To move to a new kernel: upgrade it by hand, set the
matching zip in `site.env`, reboot (the i226 has no pulse input until the
next steps), run `provision.sh` (it builds the driver for the new kernel and
asks for a reboot), reboot, run it again and check `anyway-clock status`.
Re-running provisioning restarts the services only when something they
read has changed.

`scripts/test-first-install.sh` runs the steps that need no hardware on a
clean Debian 13 container (stand-ins for systemd and udev), as a first
installation and again, and checks chrony accepts the rendered file.

## Keeping a site in git

A GitHub fork of a public repository is public, so a site with real
addresses belongs in a private repository that takes this one as an
upstream:

```sh
git remote add upstream https://github.com/Anyway-Audio/anyway-clock.git
git remote set-url --push upstream DISABLED   # never push the site here
git fetch upstream && git merge upstream/main
```

Commit `site/` there (remove `site/` from that repository's `.gitignore`
copy, or `git add -f`). Upstream never ships a `site/` folder, so merging
it touches nothing of yours.

## Sources

The steps were written from the manuals of the programs they drive
(ptp4l(8), ts2phc(8), chrony.conf(5), nft(8), sshd_config(5),
systemd-system.conf(5), journald.conf(5), NetworkManager's nmcli(1)) and
the Raspberry Pi firmware's overlays README. The facts that the i226 needs
a patched igc for the pulse, that the TimeHAT project publishes it per
kernel series, that the pulse comes in on pin 2 (SDP2), that the i226
needs `mmio-hi`, that the NMEA comes in on `/dev/ttyAMA0` at 38400, and
that the 6.18.66 zip loses channel 1's timestamps come from the TimeHAT
project's README, its GPS notes and its NixOS example; no code,
configuration or text of it is used ([NOTICE](../NOTICE)).
Items tagged UNVERIFIED in the scripts have not been checked on a TimeHAT.
