# Changelog

## Unreleased

## 0.1.0-beta.2

The clock on Anyway Route's routing page, off by default, and the two
libraries on crates.io. Not tried yet: the AES70 face on a Raspberry Pi; it
ran with the real programs in network namespaces.

- timehat: after a restart of the Pi the clock could stay without GNSS for
  ever, with a good fix at the receiver. ts2phc started before the port was
  up, and the card forgets the request for the pulse when the port comes up.
  ts2phc now starts after the network, and a new timer,
  `anyway-clock-pulse-guard`, starts it again when it runs and hears no
  pulse for a minute (then 2, 4, 8 and 16). Run provisioning again to get
  both. Until then: `sudo systemctl restart anyway-ts2phc`.
- plain-pi: a Pi 5 that led from its own port did not answer followers that
  speak PTP 2.1 (ptp4l 4.4, Anyway), and they did not lock. Provisioning now
  sets `stamp_all = true` under `[linuxptp]` where the port can stamp every
  packet. A CM4's port cannot; whether it has the fault is not known.
  Measured with that ptp4l option by hand on a Pi 5, not yet with this
  release's own files.
- New, off by default: the clock on Anyway Route's routing page, over AES70
  ([docs/aes70-face.md](docs/aes70-face.md)). With `enabled = true` in
  `[aes70]` of `clock.toml`, and provisioning run again, the clock lists
  itself under Clocks with its name, state, class and accuracy, and takes a
  role (primary, backup, automatic) from there; `read_only = true` only
  shows it. A program of its own, `anyway-clock-aes70`, now in the archives.
  The role selector on the page needs a Route newer than 0.1.0-beta.9.
- New: `anyway-clock pin --request`, for that program.
- The two libraries, `anyway-ntp` and `anyway-clock-core`, go to crates.io
  with this release. The programs stay in the archives.
- Provisioning no longer restarts the clock for a `clock.toml` in which only
  comments, empty lines or `[aes70]` changed.
- Fixed: an upgrade that brought a new program and nothing else left the old
  one running until the next restart. Provisioning now restarts the services.

## 0.1.0-beta.1

The first release: an archive for arm64 and one for x86-64 Linux, with the
program, the units, the provisioning scripts and the docs.

- New: [docs/installing.md](docs/installing.md) (install, upgrade, go back)
  and [docs/verifying-downloads.md](docs/verifying-downloads.md). Provisioning
  takes the program of an unpacked release by itself.
- New: [docs/oscillators.md](docs/oscillators.md), the figures of the
  TimeHAT's TCXO from its data sheet. The Pi's crystal has none published.
- Anyway Base 0.1.0-beta.17.
- `anyway-ntpd` is not in the archives: chrony still does the NTP work.

- From the first hours of ts2phc and `serve` on a real TimeHAT.
  **Upgrading: a `clock.toml` made from an earlier example says
  `pulse_width_ns = 100000000`. With the patched igc set it to 500000000,
  run provisioning again (or `anyway-clock config` and a restart of
  anyway-ts2phc): a clock that keeps losing seconds no longer shows class 6
  or NTP stratum 1 in between. With the STOCK igc, which stamps both edges,
  and no `pulse_width_ns` in `clock.toml`, set it to the receiver's real
  pulse width (NEO-M9N: 100000000) BEFORE upgrading: the default goes from
  100 to 500 ms, and the falling edge can then be taken for a second.
  `status` and provisioning warn about it.**
  - `gnss.pulse_width_ns` defaults to 500 ms (was 100 ms). It is less a
    width than a tolerance: ts2phc drops a pulse, without a word, when the
    receiver's time message comes later than half of it. A NEO-M9N at
    38400 baud sends it after 46 to 57 ms, and up to 40 % of a minute's
    seconds were lost. Right for cards that stamp rising edges only (the
    patched igc); with the stock igc, which stamps both, set the receiver's
    real pulse width (docs/proving.md step 1).
  - `status` counts the seconds ts2phc used in the last minute
    (`gnss seconds`): it warns, with the reason and the remedy, when more
    than 2 are missing (it said PASS with a third of them gone). New
    metrics `anyway_clock_gnss_seconds_used` and `_gnss_seconds_counted`.
  - The class no longer flaps when seconds are missing (it went between 6
    and 187 every few seconds). A clock locked for a minute that misses
    more than 3 s is in holdover, class 7, also with no stated drift, for
    up to 10 s on the drift it measured itself; it says class 6 again, and
    NTP stratum 1, once the lock has stood for two minutes without a
    break: a gap over 3 s, a sample out of the lock limit or with the servo
    unlocked, no fix, or a sanity alarm. After a longer loss or an alarm
    187 therefore stays two minutes longer than before. A stated drift
    gives class 7 only after that minute of lock too, and never against a
    fresh sample that shows the clock out of specification. `serve` writes
    `/run/anyway-clock/lock-state` and reads it when it starts, so a restart
    during a loss does not end the wait.
    A lock from before the machine slept is forgotten before the pass
    judges, not after it.
  - After a loss of GNSS chronyd kept answering stratum 1 until its next
    NTP sample (up to 1024 s; for good with no server reachable), although
    the card was `noselect`. The fail-safe script now has it drop its
    measurements and ask the NTP servers at once.
  - **Breaking** `anyway-clock-core`: new `lock` module; `Readings` has
    `ts2phc_recent` and `igc_patched`, `Report` has `believed` and `back`;
    `ts2phc::read_journal` takes the lock limit and returns a `Journal`;
    `Tracker::doubted_since_lock`, `Tracker::note_state` and
    `quality::state` are gone (`Tracker.lock`, `lock::Hold::step`).

- First installation, from the TimeHAT's first run:
  - `provision/06-ptp-services.sh` no longer ends at its first step on a
    system that has none of the clock yet: the fingerprint it takes before
    and after read files that are not there, and `cat`'s failure ended the
    script under `pipefail`. `scripts/test-first-install.sh` now runs
    provisioning on a clean Debian 13 container, twice (CI: with the
    units test).
  - chrony knows the leap seconds on Debian 13. `chrony.conf` said
    `leapsectz right/UTC`, a zone that Debian 13's tzdata does not have:
    chrony logged "failed leap second check, ignoring", had no TAI offset
    and took nothing from the card's clock (reach 0), while `status` called
    the system clock a pass. `anyway-clock config` now writes `leapseclist
    /usr/share/zoneinfo/leap-seconds.list` where chrony reads it (4.6 and
    later) and the file is there, `leapsectz` where the zone exists and the
    list cannot be used, and says so when neither works. The `leapsectz`
    setting stays readable; new `chrony.leapseclist` (default: the
    `gnss.leapfile`). **Breaking** `anyway-clock-core`: `render::files` and
    `render::chrony` take a `LeapEnv` (`LeapEnv::detect(&settings)` looks at
    the machine). Re-run provisioning to get the new chrony.conf.
  - `status`: not a pass when chrony is set to use the card's clock and
    cannot: `WARN system clock ... does not use the card's clock (GNSS): no
    leap seconds known (<file> is missing)` with the remedy; also when the
    card's source has reach 0. A new `WARN leap seconds` 60 days before the
    leap-seconds file expires.

- Clocks are leader and follower in every name and text (the standard's own
  states are time transmitter and time receiver); nothing on the wire
  changes. **Breaking** `anyway-clock-core`:
  `PortState::{PreMaster, Master, Slave}` are `PreLeader`, `Leader` and `Follower`; `TimeStatus::master_offset_ns`
  is `leader_offset_ns`; `DefaultDataSet::slave_only` is `follow_only`.
  linuxptp's own names (`master_offset`, `slaveOnly`, `GRAND_MASTER`, the
  old port-state names) are still what is read from `pmc`. What a person
  or a scraper sees: the label of `anyway_clock_port_state{state}` says
  `leader`, `follower`, `pre_leader` and `grandmaster` (the old words with
  `grand_master`), and the status line says
  `port leader, leading`. Nothing of ours reads these back, so versions
  mixed on a network do not matter; a dashboard or alert that matches the
  old label values needs the new ones.
- `scripts/check-words.sh` and its allowlist fail a tracked line with the
  old words; CI runs it.

- Fixes from the 2026-12-22 review. **Upgrading: run provisioning again
  (or follow getting-started steps 4 and 5, with the restarts): there is
  a new user, a new script, a timer and a path unit, and ptp4l's socket
  has moved. Do not replace the program alone: the running ptp4l would
  keep the class it was last given, on a socket the new program does not
  use, with nothing to take it back. The new `serve` detects that, sets
  that ptp4l back to class 248 and refuses to run; and it announces
  nothing above class 248 while `anyway-clock-failsafe.timer` is not
  active (`--without-failsafe` for a bench with no systemd).**
  - No stale claim: ptp4l no longer keeps class 6, nor chrony stratum 1,
    when `serve` is stopped, crash-loops, hangs or refuses `clock.toml`.
    A stop hook (`anyway-clock-failsafe stop`) and a 10 s guard timer
    (`anyway-clock-failsafe.timer`, on a heartbeat `serve` writes) each
    return ptp4l to class 248 and chrony's card to `noselect`; ptp4l
    starts at 248 after a reboot. Worst case with the hook failing too:
    about 43 s (47 s at `--interval 60`), 58 s when ptp4l must be
    restarted. The guard lowers the class, not priority1. The watchdog
    is 30 s (was 60) and `serve` restarts without a start limit.
  - The NTP gate no longer needs `serve` to reach chronyd: `serve`
    writes what it asks for and `anyway-clock-ntp-gate.path` (root)
    applies it. The drop-in `20-ntp-gate.conf` no longer gives `serve`
    a capability: it now only tells chronyd first when `serve` stops
    (replace it by hand on a manual install, getting-started step 4).
    New metric `anyway_clock_failsafe_withheld`, and a `Fail-safe` line
    in `status`.
  - A ts2phc journal that cannot be read lowers the class (was: the
    announced class was left standing).
  - ts2phc sample ages are measured on the monotonic clock
    (`journalctl -o short-monotonic`, CLOCK_MONOTONIC): a backward step
    of the system clock no longer makes old lines fresh.
  - timehat: ptp4l starts at priority1 255; `serve` raises it once GNSS
    has locked in this boot or after `gnss.first_lock_wait_s` (new,
    default 300).
  - currentUtcOffset, its valid flag, leap59 and leap61 are set from the
    leap-seconds list on every pass (were frozen at the last class
    change; the leap flags were never set).
  - systemd hardening: `serve` runs as the new user `anyway-clock`
    without any capability; ptp4l and ts2phc keep four and two
    capabilities and a read-only file system. ptp4l's sockets are now
    `/run/anyway-ptp4l/ptp4l` (0660, group `anyway-clock`) and
    `ptp4l-ro`. Run `status` and `pmc` with sudo: ptp4l no longer has
    CAP_DAC_OVERRIDE, so it cannot answer a socket in another user's
    private folder.
  - `[chrony] nts_servers` (new): upstream servers asked with NTS.
  - State and config files are written whole (temporary file, rename);
    provisioning refuses a host name that is not one.

- `anyway-ntp`, the first piece of Anyway's own NTP daemon (to replace
  chrony; design in docs/design/ntp-daemon.md): NTPv4 timestamps and eras,
  the packet codec with RFC 7822 extension fields and MAC, offset, delay
  and dispersion, the client's answer checks with a random request nonce,
  the stateless server answer and Kiss-o'-Death, and one query over UDP
  on a fresh port. Written from the RFCs; nothing uses it yet, and chrony
  still does all the clock work.
- `anyway-ntpd`, its client (phases 3 and 4; not installed): servers,
  pools and reference clocks under `[client]`, RFC 5905's clock filter,
  selection, cluster and combine, iburst, back-off and Kiss-o'-Death
  handling (RFC 8633 section 5.4), pool members replaced when they stop,
  go silent or keep being falsetickers, leap seconds only on the last
  day of a month, and the clock steered through Anyway Base's
  `anyway-clock-discipline`. It steers a
  virtual clock unless `steer = "system"` (bench only for now: it
  needs `bench_steer_system = true` too), where it
  takes the clock over only if no other program steers it. A reference
  clock is followed alone and the servers check it; a first step of more
  than 1000 s needs three servers, or it, once the servers configured
  have answered or 120 s have passed; servers that contradict it later
  can undo that step. When its grant ends the servers are asked at once.
  All sources are asked on one grid of time, and only samples of the
  round itself steer.
  After a gap in the answers while a large offset was being steered out,
  it no longer steers the wrong way; and the samples kept move with the
  steering, so that a right new one is not held to old ones.
  Its state is given with the estimated error and the largest possible
  (`summary` in `tracking`), and stated to the kernel.
  It reads reference clocks itself (`phc`, `pps`, with `error_s`; a systemd
  drop-in and a udev rule give it the devices), and serves nothing while
  the clock is about to be stepped or may be a second off. What the
  servers, or another reference clock, say against the one that leads is
  in the error stated, and "locked" is not said beyond 5 ms of it; so is
  a drift it may have begun since the servers last answered. They are
  asked at least every 256 s while it leads.
  `sources` and `tracking` queries; reference clock samples and grants
  over the control socket. Two departures from RFC 5905 are on by
  default, each with a setting for the RFC's rule (`steer_on`,
  `refresh_dispersion`). Its systemd drop-in
  (`anyway-ntpd-steer.conf`) is for `steer = "system"`. A step of the system clock by someone else, or
  a suspend, voids what was measured and served.
- `anyway-ntpd`, its server (phase 2; not installed, chrony still serves):
  answers the allowed networks within a per-address rate limit
  (chrony's documented `ratelimit` options), with kernel receive
  timestamps, from a state its maker offers over a local control socket
  as a lease that runs out to LI 3, stratum 0, INIT; root dispersion grows
  with the offer's age. An offer ends at once when the system clock is
  stepped or the machine suspended. `serverstats`, `clients` and `state` queries as
  JSON. The `[ntp] allow` check now uses `anyway-ntp`'s network parser
  (same rules and messages).

- The clockAccuracy table (IEEE 1588-2019 Table 5), the "unknown" values
  of clockAccuracy and offsetScaledLogVariance, and the wording of an
  accuracy (`quality::ACCURACY_TABLE`, `ACCURACY_UNKNOWN`,
  `VARIANCE_UNKNOWN`, `accuracy_bound_ns`, `accuracy_text`) now come from
  `anyway-stream-proto`, a crate of Anyway Base
  (https://github.com/Anyway-Audio/anyway-base), where Anyway Stream's
  clock takes them too: one copy for every Anyway clock. The names in
  `anyway_clock_core::quality` and what they return are unchanged. This
  is Anyway Clock's first dependency on another Anyway crate.
- NTP for other machines (`[ntp]`): with `serve = true`, chrony answers
  the networks in `[ntp] allow` (IPv4 or IPv6 addresses or prefixes,
  checked; no host names, no prefix 0), rate-limited per client
  (`ratelimit interval 3 burst 8 leak 2`), and provisioning opens UDP 123
  in the firewall to the same list (`09-base-system.sh`, from the new
  rendered `ntp-allow.txt`; `scripts/test-firewall.sh` checks it). On the
  timehat profile chrony may answer at stratum 1 only while GNSS is
  locked: the card's refclock is rendered `noselect` and `serve` lifts it
  (`chronyc selectopts GNSS`, chrony 4.4 or later) only in state
  `locked`, sending it again every 60 s; provisioning's
  `ExecStopPost` drop-in puts it back when `serve` stops. Never a `local`
  line. `status` gains an `NTP` line and an `ntp server` finding: the
  stratum served, the sources, with root the clients heard in the last
  hour and requests rate-limited; it fails on stratum 1 without a GNSS
  lock. The card's refclock now has `refid GNSS` (was the default
  `PHC0`). **`[chrony] allow` has moved to `[ntp] allow`**: a non-empty
  `[chrony] allow` is refused with a pointer (an empty one is still read).
  The GNSS-against-NTP sanity check now also reads a `noselect` card.
  In holdover NTP falls back to the upstream sources (stratum 1 only
  while locked). Overlapping `[ntp] allow` networks and zero-padded
  prefixes are refused; repeats are dropped. Every nft interval set has
  `auto-merge`, so overlapping `PTP_MANAGERS` no longer fail the
  firewall load. `anyway-clock.service` is `Type=notify` with
  `WatchdogSec=60`: `serve` sends READY and a WATCHDOG ping each pass
  (and every 5 s of a long `--interval`) over `NOTIFY_SOCKET`, no new
  dependency. NTS is not built.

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
