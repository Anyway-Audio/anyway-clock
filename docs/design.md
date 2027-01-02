# Design

## Now: a companion

The clock work stays with the programs that have done it for years. Rust
does set-up, health and control around them.

| Job | Who | How Anyway Clock touches it |
|---|---|---|
| GNSS pulse to the i226's clock (PHC) | ts2phc | renders `ts2phc.conf`; reads its servo lines from the journal |
| PTP: BMCA, Announce, Sync, Delay_Resp, hardware timestamps | ptp4l | renders `ptp4l.conf`; reads PARENT_DATA_SET, TIME_STATUS_NP, PORT_DATA_SET, DEFAULT_DATA_SET through pmc; SETs PRIORITY1 and GRANDMASTER_SETTINGS_NP |
| System clock, NTP | chrony | renders `chrony.conf` (a `refclock PHC` on the TimeHAT); reads `chronyc -c tracking` |
| Receiver state | gpsd, when it has the receiver | reads fix mode and satellites over its JSON socket |
| Honest quality, pinned rank, metrics | anyway-clock | its own |

Why not rewrite the clock now:

- **linuxptp is the reference.** It carries years of fixes for real
  network cards: the i226's external-timestamp quirks, two-step stamping,
  servo tuning. A new servo would start behind it.
- **Anyway Stream has no hardware timestamping yet.** Its `PtpService`
  stamps in software (Anyway Route's docs/aes70.md, "What is known today").
  A grandmaster that stamps in software is a worse grandmaster.
- **The hard part is outside any servo.** The TimeHAT's pulse input needs
  the patched igc driver whatever runs above it.

The library (`anyway-clock-core`) has no program in it: the parsers, the
quality rules, the pin rule, the config rendering and the metrics text are
plain functions, and ptp4l is behind one trait (`pmc::Management`). The
AES70 face ([aes70-face.md](aes70-face.md)), a program of its own, sits on
the same library, and a later Rust servo can.

## The rules it keeps

- **Honest quality.** clockClass, clockAccuracy and offsetScaledLogVariance
  come from evidence (`quality.rs`, with the clauses of IEEE 1588-2019 it
  follows). A figure that is not stated is announced as unknown (accuracy
  0xFE, variance 0xFFFF), never guessed. Locked accuracy is the lock
  limit plus the receiver's stated error: the limit alone bounds the card
  against the pulse, not against UTC. A lock needs a ts2phc sample at most
  3 s old, and a fix when gpsd has the receiver (when it is lost and when
  it is back: the next rule). `status` fails when the
  clock announces better than it can show, and does not judge when it
  cannot read ts2phc's journal.
- **Losing the lock and getting it back** (`lock.rs`), one rule for the PTP
  class and NTP's stratum. A break is more than 3 s without a sample, a
  sample out of the lock limit or with the servo unlocked, a receiver
  without a fix, or a sanity alarm; every one starts the times below
  anew (a clock that has stood its 60 s stays settled until it falls to
  187). A clock whose lock has stood for 60 s with no
  break and then loses it is in holdover (class 7) as long as it
  can show that it is within the specification below, else out of it
  (187). It keeps what it fell to until the lock has stood for 120 s
  without a break; only then does it say class 6, and chrony gets the
  card back. Saying 7 or 187 while GNSS steers the card again claims less
  than could be shown, never more, and a receiver that comes and goes does
  not make the class, the accuracy (that of the worst moment since the
  loss) and the stratum come and go. Why: on the first TimeHAT up to 40 %
  of a minute's seconds were missing in gaps of up to 6 s, and the class
  went between 6 and 187 forty times in 14 minutes (the recording is a
  test). A first lock is said at once. Breaks in ts2phc's samples are read
  from its journal, so they count at any `--interval`. `serve` keeps the
  rule's memory in `/run/anyway-clock/lock-state`, for `status` and for a
  `serve` restarted during a loss. A doubt that only means that no check
  could run (`gnss.require_sanity_check`; chrony has no NTP sources for some
  seconds after its measurements were dropped) announces 187 while it
  lasts and starts the 120 s anew, but the clock stays settled and goes
  back to class 7 after it.
  What may show holdover with no stated drift: for 10 s at most, the
  drift the servo itself measured in the minute before: how far its last
  correction is from the mean one (a card left alone keeps the last
  correction), plus one standard deviation. In the recording that budget
  covers the offset found after every gap. A fresh sample that
  shows the servo unlocked or the offset beyond 521 ns ends holdover at
  once, whatever the budget says.
- **Holdover within a specification it can show.** Class 7 lasts while the
  drift budget (the lock limit plus `oscillator.holdover_drift_ppb` times
  the time since the lock) stays within ±5 % of a 96 kHz word-clock
  period, about 521 ns (AES67-2023 A.2.2, the note under Table A.2; the
  word-clock basis is AES11-2020 5.3.1.1), and at most `gnss.holdover_s`.
  With no stated drift only the measured one above gives a budget, for
  10 s at most. Out of it, after a
  lock: 187, degradation alternative B (IEEE 1588-2019 Table 4; the
  IEEE 1588-2008 7.6.2.4 default), or with `gnss.degraded_class = "aes67"`
  AES67 Table A.2's 150 (stated `oscillator.tolerance_ppm` within ±1 ppm,
  AES11-2020 5.2.1.1), 158 (within ±10 ppm, 5.2.1.2) or 166 (no stated
  tolerance). That mapping is our interpretation: Table A.2's 150 and 158
  describe a clock whose frequency is synchronized to a reference of that
  accuracy, and the oscillator's own stated free-running tolerance stands
  in for that reference here. 248 only when never locked, or the lock is
  not known (after a restart of `serve`, the in-memory lock time is gone;
  `status` reads the last-lock file in /run). timeTraceable is cleared out
  of holdover. The drift budget bounds the clock against the reference it
  was locked to (the GNSS pulse), not against UTC: the receiver's own
  error is not in it (AES67's holdover specification is about drift from
  the lock), and is added only to clockAccuracy.
- **Seconds lost are said.** ts2phc drops a pulse it cannot match to the
  receiver's time message, without a word. `status` counts the seconds of
  the last minute it used, and warns with the remedy when more than 2 are
  missing (`gnss seconds`); the metrics carry the figure.
  `ts2phc.pulsewidth` (`gnss.pulse_width_ns`) decides how late the message
  may come: half of it (measured: with 100 ms, messages 46 to 57 ms after
  the pulse lost 11 to 40 % of the seconds, with 500 ms none). The
  default is 500 ms, for the patched igc, which stamps rising edges only.
  The stock igc stamps both, and ts2phc tells them apart by this figure
  alone (ts2phc(8)): it must then be the receiver's real pulse width.
- **A pulse the card forgot is asked for again.** ts2phc asks the card for
  the pulse once, when it starts; igc clears that when the card is reset,
  which bringing the port up does, and tells nobody. Seen on 2027-01-01 on
  a real TimeHAT after a restart of the Pi: ts2phc had started before the
  port was up and waited for 15 minutes beside a receiver with a good fix; a
  restart of ts2phc ended it. `anyway-ts2phc.service` therefore starts after
  the network, and `anyway-clock-pulse-guard.timer` looks every 30 s: a
  ts2phc that runs and has logged no sample for a minute is started again,
  then after 2, 4, 8 and 16 minutes. It does not know whether the antenna is
  the cause; without a pulse a new start takes nothing away.
- **GNSS sanity** (`sanity.rs`, SMPTE ER 1009 5.3). Three signs that the
  GNSS time may be spoofed or jammed: the fix more than
  `gnss.position_limit_m` from the surveyed position (`[gnss.survey]`,
  printed by `anyway-clock survey`); the satellites used falling by half
  and by at least 4 against the most in the last 60 s; and NTP time
  against GNSS time beyond `gnss.ntp_limit_ms` (100 ms by default, a
  figure to set, not a measured one), measured as chrony's median NTP
  source offset less its PHC reference clock's offset (both against the
  same system clock). While any holds, and for `gnss.alarm_hold_s` after,
  GNSS is doubted (state `doubted`): class 6 and 7 are withheld, since
  ts2phc keeps steering the card's clock from the doubted GNSS (it is not
  stopped) and the clock is therefore not holding over either. It
  announces the degraded class (187, or 150/158/166 under
  `degraded_class = "aes67"`; 248 when never believed locked),
  clockAccuracy unknown (0xFE), timeTraceable false, timeSource 0xA0
  (internal oscillator). The lock before a doubt is no ground for
  holdover afterwards, since the card's clock followed the doubted GNSS:
  once the alarm clears with GNSS still lost, the clock goes to the
  degraded class, not 7, and only a fresh believed lock gives 7 again.
  `serve` also removes the last-lock file on a doubt, so `status` and a
  restart (248 then) do not measure holdover from it. `serve` keeps the
  held alarms in a small state
  file (`sanity-held`, next to the last-lock file in /run) so a restart
  does not drop a hold; `status` reads it too. The file holds wall-clock
  times, so a clock stepped forward across a restart shortens a restored
  hold by the step (or ends it); one stepped back cannot lengthen it. A check that could not run
  is not a pass: when none ran, `status` warns, and
  `gnss.require_sanity_check = true` (off by default) withholds class 6
  the same way while none runs. The first two need gpsd
  to have the receiver; on the timehat profile ts2phc reads the
  receiver's port itself, so they say "not checked" there, and only the
  NTP check runs. A way round it, not built and UNVERIFIED: let gpsd own
  the serial port and give ts2phc its time of day over TCP
  (`ts2phc.nmea_remote_host` and `ts2phc.nmea_remote_port`, ts2phc(8)),
  so gpsd's position and satellite counts become readable again. A satellite fall needs history: `serve` keeps it,
  `status` (one pass) cannot see one. Not checked: signal strength
  (C/N0) jumps.
- **The ST 2059-2 SM TLV** (`sm.rs`, sent by `serve`). Off by default;
  with `[st2059] sm_tlv = true` and `timing = "st2059-2"`, while ptp4l's
  port leads, a management COMMAND with the
  Synchronization Metadata TLV goes out once a pass (one second) to
  224.0.1.129:320 from ptp4l's port identity (ST 2059-2:2021 6.12, Tables
  1 and 2): gmLockingStatus 4 while locked to GNSS, else 1;
  currentLocalOffset from `[st2059] local_offset_s` less TAI-UTC from the
  leap-seconds file; a listed leap second ahead as a Time Jump (6.13.2);
  no Daily Jam and no daylight saving (6.13.3 Note 1's initialisation).
  Without a leap-seconds entry covering now nothing is sent, nor with a
  file past its `#@` expiry (a newly announced leap second may be missing
  from it; `status` warns), and ptp4l is then given currentUtcOffsetValid
  false. `serve` re-reads the file when its modification time changes
  (checked once a minute) and at least hourly; a read that fails, or lists
  fewer entries than the table held (a half-written file), is refused, the
  old table kept, and `status` warns.
  The new offset goes out from the second after timeOfNextJump: 6.13.2
  changes once PTP seconds are greater than it. Measured on
  linuxptp 4.4 in a private network namespace (12-20): a ptp4l follower
  answers each SM TLV with a multicast MANAGEMENT_ERROR_STATUS
  (NOT_SUPPORTED), the reply ST 2059-2 Note 1 warns of, so on a network of
  linuxptp followers every SM TLV draws one multicast reply per follower:
  N followers add N multicast packets a second. That is why it is off by
  default. `[st2059] frame_rate` (default 30000/1001) and `boundary_hops`
  (default 1) set defaultSystemFrameRate and startingBoundaryHops. The
  message leaves from an ephemeral UDP source port, not 320, because
  ptp4l holds 320; whether any follower checks the source port of
  management messages is UNVERIFIED.
- **PTP management only from listed hosts** (provision/files/nftables.conf,
  SMPTE ER 1009 5.9 and 5.14). messageType 13 on UDP 319/320 is dropped
  unless its source is in `PTP_MANAGERS` (site.env), and those are
  limited to 20 a second (burst 40). `anyway-clock` uses ptp4l's local
  sockets, which the firewall does not touch.
- **NTP from the same clock, at a stratum it can show** (`[ntp]`,
  `render.rs`, `serve.rs`). Off by default. With `serve = true`, chrony
  answers the networks in `[ntp] allow` (addresses or prefixes; no host
  names, no prefix 0 or zero-padded prefix, no two that overlap; exact
  repeats are dropped) with `ratelimit interval 3 burst 8 leak 2` per
  client, and provisioning opens UDP 123 in the firewall to the same list
  and no wider. chrony answers at its own tracking stratum: 1 while it
  follows the card's clock (`refclock PHC ... refid GNSS`), one more than
  its NTP source otherwise, and "not synchronised" (leap alarm) with no
  source. chrony cannot see whether ts2phc holds the card on GNSS: a card
  running free looks as good to it as a locked one, so its reach and
  selection would go on giving stratum 1 after the antenna is lost. When
  serving on the timehat profile, the card's refclock is therefore
  rendered `noselect`, and it is lifted (`chronyc selectopts GNSS
  -noselect`) only while the state is `locked` (class 6), and put back
  at once otherwise. chronyd given `noselect` would keep the card as its
  reference until an NTP source brought a new sample (up to 1024 s), and
  for good with none reachable, so the script also has it drop its
  measurements (`reset sources`: clients are told "not synchronised") and
  ask the NTP servers at once (`burst`). In holdover (class 7, honest for PTP) and while
  doubted, NTP clients therefore get one more than the stratum of
  chrony's upstream NTP sources, never 1. chronyd takes `selectopts`
  from root or its own user only, and `serve` is neither: it writes the
  one word it asks for (`open` or `closed`) to `/run/anyway-clock/ntp-gate`,
  closing right after each pass's assessment, before the pmc SETs, and
  opening after its heartbeat. `anyway-clock-ntp-gate.path` runs the
  fail-safe script (`anyway-clock-failsafe ntp`, root) when the file
  changes, and the script gives chrony the card only for the word `open`
  with `serve`'s fresh heartbeat beside it. The same rule is applied by
  the fail-safe timer every 10 s (a restarted chronyd reads `noselect`
  from its config; a change the path unit missed) and, first of all, by
  the stop hook of `anyway-clock.service`, so a stopped, crashed or hung
  `serve` leaves the card unselectable (see "No stale claim" below).
  `selectopts` is in chrony 4.4 and later
  (Debian 13 has 4.6.1). No `local` line is ever rendered: chrony never
  claims a stratum of its own. The GNSS-against-NTP sanity check reads a
  `noselect` card too (`chronyc sources` marks it `?` but still measures
  it). `status` gives the stratum served, the sources, and with root the
  clients (`chronyc clients`: those heard in the last hour) and requests
  dropped by the rate limit (`serve` never reads these); it fails when chrony answers at stratum 1
  while GNSS is not locked. Not built: NTS (RFC 8915), which needs a
  certificate the clients trust; few house clients speak it.
- **No stale claim.** ptp4l keeps the last quality it was given for as
  long as it runs, and chronyd the card's clock, so neither claim may
  outlive the program that judged it. Three things take them back, and
  no one of them is needed for the others:
  1. `serve` itself, each pass, compares the whole of what ptp4l
     announces with what it can show and corrects it. A ts2phc journal
     that cannot be read is "not known": the class goes to 187 or 248,
     never a standing 6. Sample ages are differences on the journal's own
     monotonic clock (`journalctl -o short-monotonic` against
     CLOCK_MONOTONIC), so no step of the system clock makes an old sample
     fresh, and a sample stamped ahead of the clock is refused. That
     clock stops while the machine sleeps, so for 5 s after a sleep no
     sample is read at all, and the last lock is forgotten (no holdover
     is claimed across a sleep).
  2. `ExecStopPost=-+anyway-clock-failsafe stop` on `anyway-clock.service`:
     whenever `serve` leaves (stopped, crashed, killed by the 30 s
     watchdog, or refusing a bad `clock.toml` on every start), chrony's
     card is made `noselect` and ptp4l is set back to what it starts
     with: class 248, accuracy 0xFE, not traceable, the UTC offset not
     valid.
  3. `anyway-clock-failsafe.timer`, every 10 s: `serve` writes a
     heartbeat (`/run/anyway-clock/heartbeat`: when, and for how long it
     speaks: the time to the next one, at most 5 s, plus 30 s) only while
     ptp4l announces no more than the honest quality. With no fresh
     heartbeat the guard takes both back the same way. This covers a
     stop hook that did not run, failed or timed out.
  The guard lowers the class, not priority1: with `serve` gone ptp4l
  keeps its rank and announces class 248 at it. A clock of the same
  priority1 with a better class wins the election; a clock that ranks
  below on priority1 does not, whatever its class. (That is the rule
  "force with priority1 alone" below; a pinned primary whose `serve` is
  dead still leads, and says 248.)
  `serve` gives nothing without the guard. Before any SET that raises
  what ptp4l announces it writes the heartbeat (true at that moment)
  and a note for the guard (`/run/anyway-clock/raised`); when it cannot
  (a full /run), nothing is raised. When the timer is not active or its
  check fails (`systemctl is-active` and `is-failed`, asked at the start
  and every 30 s) it announces what ptp4l starts with and says why, in
  its journal, in `status` (the `Fail-safe` line) and in the metric
  `anyway_clock_failsafe_withheld`. A systemctl that does not answer is
  "not known", asked again on the next pass, and withholds only after
  three in a row (or before the guard was ever seen), so one slow
  answer does not take a healthy clock to 248 and back.
  `--without-failsafe` is for a bench with no systemd. When the
  rendered `ptp4l.conf` names another management socket than this
  version's (the program was replaced and nothing else), it sets the
  ptp4l on that socket back to 248 and refuses to run; when its own
  socket is silent and linuxptp's default `/var/run/ptp4l` exists (the
  configs rendered again, a ptp4l from old units still running), it sets
  the ptp4l there back to 248 every 30 s and says so.
  `serve` is not trusted with root's files: the guard's mark is in
  `/run/anyway-clock-failsafe`, root's alone, written as a new file and
  moved into place. In `serve`'s folder the guard only tests that names
  exist, reads plain files (not links, not pipes) and removes names.
  The guard is a POSIX shell script (`contrib/failsafe/`) that needs
  only sh, awk, pmc, chronyc, systemctl and the rendered configs: not
  the `anyway-clock` binary and not `clock.toml`, so the thing that
  broke `serve` cannot break it. A ptp4l that will not take the SET, or
  does not answer, is restarted (it starts at 248). The restart is asked
  for and never waited for (`systemctl --no-block`): the stop hook runs
  inside the stop of a unit that the restart is ordered against. A
  silent ptp4l is restarted once and not every 10 s: the guard's mark
  names the instance it asked to replace, and another instance with the
  mark standing has been given nothing, because `serve` leaves its note
  before it raises and the mark does not stand beside the note. After a reboot ptp4l starts at 248 from its
  config and nothing raises it but a healthy `serve`.
  **How long a good claim can outlive `serve`.** With the stop hook
  (stop, crash, bad settings): under a second. A hung `serve`: the
  watchdog's 30 s, then the hook. With the hook failing as well, the
  timer alone: the lease (31 s at the default interval, 35 s at a long
  one) plus up to 10 s to the next check, 1 s of timer accuracy and the
  check itself, so about 43 s (47 s at `--interval 60`) when ptp4l
  answers. When ptp4l has to be restarted, add pmc's time limits (3 s
  for the GET, 3 s for the SET) and ptp4l's stop time (5 s at most,
  `TimeoutStopSec`): about 58 s at worst. The check lowers ptp4l before
  it asks chronyd, so a chronyd that hangs adds nothing to the class's
  bound; it adds up to 12 s (four commands, 3 s each) to NTP's. These
  bounds are for a `serve` that is gone. A lost pulse is seen by a
  running `serve` on its next pass: within `--interval`, so up to 60 s
  at `--interval 60` (plus the 3 s a sample may be old).
  What is left: everything that takes the card back from chronyd runs
  through the fail-safe script, but for one line. With the script gone,
  `serve` withholds the class itself, and when `serve` stops the unit's
  own `ExecStopPost=chronyc selectopts GNSS +noselect` (the drop-in
  provisioning writes when serving NTP) tells chronyd. A `serve` that
  runs on with the script gone cannot take the card back when the lock
  is lost: it asks and nobody applies it. `status` fails then (stratum 1
  without a lock), and says `Fail-safe MISSING`. `scripts/test-units.sh` runs
  all of this with the real units under a real systemd (Debian 13
  container, linuxptp 4.2, chrony 4.6.1, software timestamps on
  loopback): stop, crash and bad settings under 1 s; hung `serve` 31 s;
  timer alone 36 s. The cost: every restart of `serve` shows the network
  class 248 for about 2 s. Followers stay on the clock when no better
  one is present, since the Announce changes and the port does not.
- **Low until the card is set (timehat).** `ptp4l.conf` starts at
  priority1 255, not the automatic value: after a reboot the card's
  clock holds whatever it counted from power-on, and a ptp4l that led at
  128 would serve that to every follower until ts2phc stepped it. `serve`
  raises priority1 to the automatic or pinned value once GNSS has been
  locked in this boot, or after `gnss.first_lock_wait_s` (default 300 s
  since boot) with no lock, when the class (248) already says what the
  clock is. Lowering is never held back.
- **UTC offset and leap seconds from the leap table, each pass.**
  currentUtcOffset, leap59 and leap61 come from the system's
  leap-seconds list at the current date (IEEE 1588-2019 9.4: the leap
  flags from 12 h before the leap), not from whatever ptp4l held at the
  last class change. currentUtcOffsetValid is 1 only when the table is
  not expired and the date that picks its entry is trusted (the system
  clock's, so: chrony synchronised); otherwise 0 with the flags clear.
  An expired leap file does not lower the class: what ts2phc does with
  one is not established here.
- **Least privilege.** `serve` runs as the user `anyway-clock` with no
  capability at all; what needs root (telling chronyd, restarting
  ptp4l) is the fail-safe script's, run by root units. ptp4l and ts2phc keep root for the
  card but only CAP_NET_ADMIN, CAP_NET_RAW, CAP_NET_BIND_SERVICE and
  CAP_SYS_TIME (ts2phc: CAP_SYS_TIME, CAP_NET_ADMIN) and a read-only
  file system; ptp4l sees no devices but PTP clocks. **Who may ask ptp4l:** its management socket is
  `/run/anyway-ptp4l/ptp4l`, mode 0660, group `anyway-clock`: root and
  `serve` may SET, nobody else. The read-only socket beside it
  (`ptp4l-ro`) takes GETs only. ptp4l, without CAP_DAC_OVERRIDE, answers
  only a client socket it can reach: `status` and `pmc` are run with
  sudo.
- **Rank by quality; force with priority1 alone.** A TCXO or OCXO appliance
  takes 128 with or without GNSS lock: it is a better clock than an AVIO
  (249). No lock-dependent priority, no special case. A plain crystal takes
  250, Anyway's automatic band. 1 and 2 are the pinned primary and backup;
  0 is left for a person.
- **Retaken once locked.** A pin that raises a clock waits until it is
  locked: to GNSS, or following the serving clock within the lock limit, or
  leading with no better clock heard. A pin that lowers a clock is taken at
  once. ptp4l restarts at its config's automatic value, so a restarted
  primary is automatic until locked, with no special case.

## Later: what may move into Rust

In this order, each only when its measurement (below) says so:

1. **pmc.** A native management client over ptp4l's Unix socket, in place
   of a pmc process per pass. No change to the time; less work per pass.
   Needs no measurement beyond equal answers.
2. **ts2phc's servo.** Read the i226's external-timestamp events from
   `/dev/ptpN` and steer it with `clock_adjtime`. This is the first change
   that can make the time worse.
3. **ptp4l's grandmaster.** Anyway Stream serving the PHC's time, once its
   `PtpService` stamps in hardware (`SO_TIMESTAMPING` with the card's
   clock). Then one Anyway program, and the same clock code on every Anyway
   device.

NTP has its own track, outside this order: Anyway's own NTP daemon in
place of chrony, sharing Stream's system-clock discipline
([design/ntp-daemon.md](design/ntp-daemon.md)).

## The measurement that would justify a Rust servo

Same Pi, same TimeHAT, same antenna and cable, same switch port. linuxptp
and the Rust servo take turns, at least 24 h each, A-B-A, so drift of the
room and the sky shows up in both. Every figure below for both:

| # | What | How | Pass for Rust |
|---|---|---|---|
| a | PHC to GNSS pulse | the servo's own offset after a 10 min warm-up: RMS, p99, peak | RMS within 10 % of linuxptp's, p99 and peak not worse |
| b | A LAN follower's offset | a hardware-stamping follower on the same switch path, domain not 0: RMS, p99, peak, path delay | the same |
| c | Holdover | antenna pulled 30 min; PHC error at the end against the pulse on relock | not worse |
| d | Start to lock | power on to class 6 | not slower |
| e | Cost on the Pi | CPU and resident memory, averaged | reported, no bar |

(a) alone is the servo grading itself; (b) is what the network gets, and
decides. With a second reference (a counter on the i226's pulse output
against the receiver's), absolute error goes in the record too; without
one, the record says so and states precision only. No step of this plan
waits on buying equipment.

The 10 % and "not worse" bars are starting values, to be set with the
owner from the first linuxptp run. Rust has to win something besides
parity to be worth the change: one program instead of three, a faster lock,
or a figure in (a) to (d).

## Where things live

| Path | What |
|---|---|
| `crates/anyway-clock-core/src/pmc.rs` | pmc output, the data sets, the SETs |
| `.../chrony.rs`, `gpsd.rs`, `ts2phc.rs` | the other sources |
| `.../quality.rs` | the honest quality |
| `.../pin.rs` | roles and the retake-once-locked rule |
| `.../settings.rs`, `render.rs` | the TOML file and the configs |
| `.../status.rs` | reading everything and judging it |
| `.../metrics.rs` | the Prometheus text |
| `crates/anyway-ntp` | NTPv4 in Rust, to replace chrony ([design/ntp-daemon.md](design/ntp-daemon.md)); phase 1: codec, on-wire maths, one client exchange |
| `tools/anyway-clock-cli` | the program: commands, `serve`, the HTTP listener |
| `contrib/systemd` | units for ptp4l, ts2phc, `anyway-clock serve` and the recorder |
| `provision/` | the scripted install ([provisioning.md](provisioning.md)); the site's own values in `site/` |
| `monitor/anyway-clock-record` | one `status` line in the journal every 10 s, for [proving.md](proving.md) |

## Standards

IEEE 1588-2019: 7.6.2.6 and Table 5 (clockAccuracy), Table 4 (clockClass),
7.6.3 (PTP variance and its representation), 9.3.4 (data set comparison).
AES67-2023 Annex A (media profile), SMPTE ST 2059-2:2021 6.5 (attribute
values), AES-R16-2021 5.3 (values for mixed networks). Clauses cited, no
text copied.
