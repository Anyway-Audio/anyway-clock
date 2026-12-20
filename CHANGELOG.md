# Changelog

## Unreleased

- Building needs Rust 1.95 or later (`rust-version`; it was 1.88), the same
  in every Anyway repository. `if-addrs` 0.16 (was 0.13); nothing changes
  in behaviour.
- Fixes before the first TimeHAT run: the rendered chrony.conf has
  `rtcsync`, and names the card's clock by `[chrony] phc` (default the
  interface; chrony before 4.7, as in Debian 13, takes only a device
  path). Provisioning installs a udev link `/dev/ptp-<port>` for it and
  makes chrony wait for it. The NIC check reads newer ethtool's
  "Hardware timestamp provider index" line (ethtool 6.14). The PTP port's
  static address comes up without a second reboot when it has no gateway.
  Notes from the TimeHAT project: `mmio-hi`, the GNSS port and speed, and
  channel 0 only with the 6.18.66 driver zip.

- Provisioning: `provision/provision.sh` (and `--pre-hat`) takes a fresh
  Raspberry Pi OS to the running clock: SSH by key, packages, host name,
  journal, watchdog, firewall, unattended updates, the TimeHAT boot lines
  and patched igc build, then `anyway-clock config` and the units. The
  site's values live in `site/` (`provision/site.example.env`, an example
  clock.toml), outside the repository. A recorder logs one `status` line
  every 10 s. docs/provisioning.md, docs/proving.md (the acceptance steps).

- First slice: `status`, `config`, `pin`, `serve --metrics`; library
  `anyway-clock-core` with parsers for pmc, chronyc, gpsd and ts2phc, the
  honest-quality and retake-once-locked rules, and config rendering for the
  timehat and plain-pi profiles.
