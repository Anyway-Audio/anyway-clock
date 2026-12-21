# Changelog

## Unreleased

- GNSS sanity (SMPTE ER 1009 5.3; backlog F63): `serve` and `status`
  check that the fix is within `gnss.position_limit_m` of a surveyed
  position (`[gnss.survey]`, printed by the new `anyway-clock survey`),
  that the satellites used have not fallen sharply, and that NTP time and
  GNSS time agree within `gnss.ntp_limit_ms` (chrony's median NTP source
  against its PHC reference clock). While an alarm holds, and for
  `gnss.alarm_hold_s` after, GNSS is doubted (new state `doubted`):
  class 6 and 7 are withheld and the clock announces its degraded class
  (187, or 248 if never believed locked), clockAccuracy 0xFE,
  timeTraceable false, timeSource 0xA0; ts2phc keeps running. Held alarms
  survive a restart of `serve` (state file `sanity-held` in /run; a
  forward clock step across the restart shortens them). After a doubt,
  class 7 needs a fresh believed lock: the lock before the doubt only
  gives the degraded class, and the last-lock file is removed. A check
  that could not run is not a pass: `status` warns when none ran, and the
  new `gnss.require_sanity_check = true` (default false) withholds class 6
  then too. **Existing timehat configs get these checks on by default**
  (`gnss.sanity = false` turns them off). On the timehat profile gpsd does
  not have the receiver, so only the NTP check runs there; the other two
  say "not checked". New metrics `anyway_clock_gnss_sanity_alarm{check}`,
  `_gnss_sanity_checked{check}`, `_gnss_position_error_meters`,
  `_gnss_ntp_offset_seconds`.
- Holdover classes (backlog F71): class 7 now ends when the drift budget
  (lock limit plus `oscillator.holdover_drift_ppb` times the time since
  the lock) passes 5 % of a 96 kHz period (520.8 ns, AES67-2023 A.2.2),
  as well as at `gnss.holdover_s`; with no stated drift there is no class
  7: **configs without `oscillator.holdover_drift_ppb` now go straight
  from 6 to 187 when GNSS is lost, not to 7**. Out of holdover after a lock the clock announces 187 (degradation B),
  not 248; `gnss.degraded_class = "aes67"` gives AES67 Table A.2's 150,
  158 or 166 from the new `oscillator.tolerance_ppm` (our interpretation
  of Table A.2, whose 150 and 158 mean a frequency synchronized to a
  reference of that accuracy). 248 is kept for a
  clock never locked. New `degraded` state in
  `anyway_clock_quality_state`.
- ST 2059-2 SM TLV, off by default (`[st2059] sm_tlv = true` turns it
  on; every linuxptp follower answers each one with a multicast error,
  measured on linuxptp 4.4): with `timing = "st2059-2"`, `serve` sends the
  Synchronization Metadata management message once a pass while ptp4l's
  port leads (ST 2059-2:2021 6.12, Tables 1 and 2), from ptp4l's port
  identity: locking status, local offset (`[st2059] local_offset_s`, from
  the leap-seconds file), a coming leap second; no Daily Jam, no daylight
  saving; sent from an ephemeral UDP port. The new offset goes out once
  PTP seconds pass timeOfNextJump (6.13.2). The leap-seconds file is read
  again when it changes and at least hourly (a failing or shorter file is
  refused and the old table kept, with a `status` warning); past its `#@`
  expiry no SM TLV is sent, ptp4l gets currentUtcOffsetValid false, and
  `status` warns. `[st2059]` settings: `sm_tlv`
  (default false), `frame_rate` (30000/1001), `local_offset_s` (0),
  `boundary_hops` (1). Counters `anyway_clock_sm_tlv_sent_total` and
  `_sm_tlv_failures_total`.
- Firewall (backlog F64): PTP management (messageType 13 on UDP 319/320)
  is dropped unless it comes from a host in site.env's new
  `PTP_MANAGERS`, and is checked before conntrack; the listed hosts are
  limited to 20 a second (burst 40); a named counter counts the drops.
  `scripts/test-firewall.sh` runs the rules in a private network
  namespace (in CI too). docs/proving.md step 6 is the bench check that
  ptp4l refuses a network `SET PRIORITY1` (UNVERIFIED on the TimeHAT's
  linuxptp).
- `serve` takes TAI-UTC from the leap-seconds file entry in force now,
  not the file's last entry.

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
