# Changelog

## Unreleased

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
