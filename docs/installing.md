# Installing and upgrading

For a Raspberry Pi 5 with a TimeHAT, or a Pi whose Ethernet port has a PTP
clock, on a fresh Raspberry Pi OS Lite (64-bit, Debian 13). The scripts change
the whole machine: SSH by key only, a firewall, chrony, the host name. Use a
Pi that does nothing else. To change only what you choose, follow
[getting-started.md](getting-started.md) by hand.

## 1. Download and check

On the Pi. Releases are listed at
<https://github.com/Anyway-Audio/anyway-clock/releases>.

```sh
VERSION=0.1.0-beta.2
NAME=anyway-clock-$VERSION-aarch64-unknown-linux-gnu     # x86_64-... on a PC
URL=https://github.com/Anyway-Audio/anyway-clock/releases/download/v$VERSION
curl -fLO $URL/$NAME.tar.gz
curl -fLO $URL/SHA256SUMS
sha256sum -c --ignore-missing SHA256SUMS      # must say: OK
tar -xzf $NAME.tar.gz
cd $NAME
./anyway-clock version
```

That shows the download is whole. Who built it:
[verifying-downloads.md](verifying-downloads.md).

## 2. Your settings

Keep them outside the release's folder, so that an upgrade finds them:

```sh
mkdir -p ~/clock-site
cp provision/site.example.env ~/clock-site/site.env
cp examples/timehat.toml ~/clock-site/clock.toml      # or examples/plain-pi.toml
nano ~/clock-site/site.env ~/clock-site/clock.toml
```

Each line is explained in the files. What must be right:

- `site.env`: your account and your **public SSH key** (password login is
  turned off), the host name and, for a TimeHAT, the igc driver's zip for
  `uname -r` with its SHA-256.
- `clock.toml`: `interface`, `domain` (begin on one nothing uses, not your
  network's own), and the receiver's port and speed.

## 3. Install

```sh
sudo ANYWAY_SITE_DIR=$HOME/clock-site ./provision/provision.sh
```

Keep the SSH session open and try a second login before you close it. On a
TimeHAT the first run ends by asking for a reboot; after it, run the same line
again. Running it again is always safe. [provisioning.md](provisioning.md) says
what each step does.

## 4. Check

```sh
sudo anyway-clock status        # exit status 0: all well, 1: warnings, 2: failures
```

A TimeHAT needs some minutes with a view of the sky until it says class 6.
Then [proving.md](proving.md), before the clock leads your network.

## Upgrading

Read the release's part of [CHANGELOG.md](../CHANGELOG.md) first: what you must
change in `clock.toml` is marked **Upgrading**. Then step 1 with the new
version, and step 3 from the new folder. It replaces the program, the units
and the rendered configs, and restarts the services only if something they
read has changed. A restart takes the clock off the network for a moment, and
it comes back at class 248 until it has locked again: choose the time.

Replacing `/usr/local/bin/anyway-clock` alone is not an upgrade: the units and
the configs belong to it.

## Going back

Run step 3 from the older release's folder, if its `clock.toml` keys are the
same; a key it does not know is refused by name.

## Removing

```sh
sudo systemctl disable --now anyway-clock anyway-clock-failsafe.timer \
  anyway-clock-ntp-gate.path anyway-clock-pulse-guard.timer \
  anyway-clock-record.timer anyway-ptp4l anyway-ts2phc
sudo systemctl disable --now anyway-clock-aes70 anyway-clock-role.socket  # only with [aes70]
sudo rm -f /usr/local/bin/anyway-clock /usr/local/bin/anyway-clock-aes70
```

The clock is then silent. The firewall, SSH and chrony settings stay as
provisioning left them.
