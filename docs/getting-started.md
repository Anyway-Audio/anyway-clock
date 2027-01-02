# Getting started

From a fresh Raspberry Pi OS (Debian 13) to a grandmaster that reports
honestly, step by step. Commands run on the Pi, in the folder of an
unpacked release ([installing.md](installing.md)) or a checkout of this
repository. [provisioning.md](provisioning.md) does
the same with scripts, plus SSH, firewall, watchdog and updates.

## 1. Packages

```sh
sudo apt install linuxptp chrony ethtool
```

gpsd is optional: on the timehat profile ts2phc reads the receiver itself.

## 2. The TimeHAT (timehat profile only)

- Fit the HAT and the GNSS module; antenna with sky view; the i226 port to
  a 1 Gb/s switch port.
- The i226 needs a patched `igc` driver to take the pulse. The TimeHAT
  project publishes one per kernel series. Pick the one for `uname -r`,
  check its hash, build it with DKMS. A kernel update needs a matching
  rebuild.
- Enable the HAT's PCIe link and UART as its documentation says.
- Check: `ethtool -T <i226 interface>` lists hardware-transmit,
  hardware-receive and a PTP hardware clock.

## 3. anyway-clock

```sh
sudo install -m 755 anyway-clock /usr/local/bin/      # from source: cargo build --release --locked, then target/release/anyway-clock
sudo install -D -m 644 examples/timehat.toml /etc/anyway-clock/clock.toml
```

Edit `/etc/anyway-clock/clock.toml`: `interface`, `domain`, and under
`[gnss]` the serial port and baud of your receiver (`pulse_width_ns` stays
at 500 ms with the patched igc, see the comment there), the cable
delay (`correction_ns`, about 5 ns a metre) and, from its data sheet, the
receiver's pulse error (`receiver_accuracy_ns`). Leave the
oscillator figures out unless you have them from a data sheet or a
measurement ([oscillators.md](oscillators.md)).

plain-pi: begin from `examples/plain-pi.toml` instead. If
`ethtool -T eth0` lists `all` under "Hardware Receive Filter Modes" (a Pi 5
does, a CM4 does not), set `stamp_all = true` under `[linuxptp]`: followers
that speak PTP 2.1 are not answered without it.

## 4. Configs

```sh
anyway-clock config                       # read them
sudo anyway-clock config --out /etc/anyway-clock
```

Replace `/etc/chrony/chrony.conf` with the rendered file (it carries its
own servers, drift file and step rule; a conf.d drop-in would repeat
Debian's).

Serving NTP (`[ntp] serve = true`): open UDP 123 in your firewall to the
networks in `[ntp] allow` (they are also in the rendered `ntp-allow.txt`),
and on the timehat profile install `anyway-clock-ntp-gate.path` with the
other units (step 5): it lets chrony select the card's clock only while
`serve` says GNSS is locked. Add this drop-in too
(`sudo systemctl edit anyway-clock`), so that chronyd is told when
`serve` stops even if the fail-safe script is not there:

```ini
[Service]
ExecStopPost=
ExecStopPost=-+/usr/bin/chronyc selectopts GNSS +noselect
ExecStopPost=-+/usr/local/sbin/anyway-clock-failsafe stop
```

Provisioning does both.

## 5. Services

```sh
# The user serve runs as.
sudo install -D -m 644 contrib/sysusers.d/anyway-clock.conf /etc/sysusers.d/anyway-clock.conf
sudo systemd-sysusers /etc/sysusers.d/anyway-clock.conf
# The guard that lowers ptp4l's class when serve is not there to judge it.
sudo install -m 755 contrib/failsafe/anyway-clock-failsafe /usr/local/sbin/
# timehat: starts ts2phc again when it runs and hears no pulse.
sudo install -m 755 contrib/pulse-guard/anyway-clock-pulse-guard /usr/local/sbin/
sudo install -m 644 contrib/systemd/*.service contrib/systemd/*.timer /etc/systemd/system/
sudo install -m 644 contrib/systemd/*.path /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable anyway-clock-failsafe.timer anyway-clock-ntp-gate.path anyway-clock-pulse-guard.timer anyway-ts2phc anyway-ptp4l anyway-clock
# restart, not `enable --now`: a unit that is running keeps its old
# definition until it is restarted.
sudo systemctl restart anyway-clock-failsafe.timer anyway-clock-ntp-gate.path anyway-clock-pulse-guard.timer anyway-ts2phc anyway-ptp4l anyway-clock
sudo systemctl restart chrony
```

**Upgrading from a version before the fail-safe:** do all of step 4 and
this step, in order. Replacing the program alone is not an upgrade: the
running ptp4l stays on its old socket with the class it was last given,
and the old units have nothing that takes it back. The new `serve` sees
that (the rendered `ptp4l.conf` names another socket), sets that ptp4l
back to class 248 and refuses to run until the configs are rendered
again and these units are installed.

plain-pi: skip `anyway-ts2phc` and `anyway-clock-pulse-guard.timer`.

Do not leave out the guard: without it a stopped or broken `serve` leaves
ptp4l announcing the last class it was given (see
[design.md](design.md), "No stale claim"). ptp4l's management socket is
`/run/anyway-ptp4l/ptp4l` (root and the group `anyway-clock`); for a
manual `pmc`, use sudo and add `-s /run/anyway-ptp4l/ptp4l`.

On the timehat profile ptp4l starts at priority1 255 and `serve` raises
it to your value once GNSS has locked (or after `gnss.first_lock_wait_s`,
300 s since boot): until ts2phc has set the card's clock it holds no time
worth leading with.

## 6. Check

```sh
sudo anyway-clock status
```

`Honest` says what the clock can show; the `quality` line says whether
ptp4l announces it. With GNSS locked and `serve --apply-quality` running:
class 6, and an accuracy from `lock_limit_ns` plus `receiver_accuracy_ns`
(unknown, 0xFE, until you state the receiver's figure). Without root,
`status` cannot read ts2phc's journal and does not judge the quality.
Serving NTP, an `NTP` line gives the stratum chrony answers at; on the
timehat profile it is 1 only while GNSS is locked. With root `status` also
counts the clients (`chronyc clients`).

## 7. Pin it (optional)

```sh
sudo anyway-clock pin primary
```

Takes priority1 1 once locked. `pin backup` for 2, `pin auto` to return to
the automatic value (128 with a TCXO or OCXO, 250 with a plain crystal).

## 8. Metrics (optional)

Add `--metrics <the Pi's address>:9101` to `ExecStart` in
`/etc/systemd/system/anyway-clock.service`, then
`sudo systemctl daemon-reload && sudo systemctl restart anyway-clock`.
See [metrics.md](metrics.md).
