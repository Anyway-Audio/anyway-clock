# Design: Anyway's own NTP daemon

Status: phase 1 built (the `anyway-ntp` crate: codec, on-wire
calculations, one client exchange). Nothing here replaces chrony yet.

## Why

Anyway Clock serves NTP today by writing a `chrony.conf` and steering
chronyd from outside (`render.rs`, `serve.rs`, docs/design.md, "NTP from the
same clock"). That works, with three costs:

- **The gate is a workaround.** chrony cannot see whether ts2phc holds
  the card on GNSS, so the card's refclock starts `noselect` and `serve`
  sends `chronyc selectopts GNSS -noselect` while locked, resent every
  60 s because a restarted chronyd forgets it. A stopped `serve` depends on
  a systemd `ExecStopPost` to put `noselect` back.
- **Holdover gives up the best clock.** With the card unselectable, chrony
  steers the system clock to its upstream NTP sources (milliseconds over
  the internet) while the card's clock in holdover is still within the
  drift budget (hundreds of nanoseconds). chrony has one "selected" notion
  for both "what steers my clock" and "what stratum I claim"; we need two.
- **Two clock disciplines.** Stream already steers the system clock
  (`anyway ptp sys`, `phc_tools::sys`) with the shared servos in
  `anyway-ptp-servo`. chrony is a second, different one. The one-base rule
  (owner, 12-20) says logic exists once.

And the desktop and phone engines need an NTP client of their own (UTC
for labels and checks, leap-second notice, a cross-check against PTP),
which chrony cannot be.

## Clean room

chrony is GPL-2.0; ntpd's licence is not ours either; ntpd-rs exists in
Rust. None of their source is read or copied, by people or agents. What
is used:

- the RFCs (below), including RFC 5905's prose; its Appendix A skeleton
  is not transcribed;
- chrony's *documentation* (chrony.conf(5), chronyc(1)) to learn the
  behaviour and configuration we replace: `allow`, `ratelimit`
  (interval, burst, leak, kod), `refclock PHC`, `selectopts`, `makestep`,
  the `chronyc -c` outputs the Clock already parses;
- chronyd run as a black box for comparison (a program we run, never
  read).

The code is AGPL-3.0-or-later like the rest of the repo. No GPL-derived
code anywhere.

## Scope against chrony

What chrony does for us today, and what replaces it:

| chrony today | Ours | Phase |
|---|---|---|
| NTPv4 client: polling, filtering, source selection, clustering, combining | `anyway-ntp`: clock filter (RFC 5905 s10), selection, cluster, combine (s11.2.1 to 11.2.3), poll process (s13), a start burst like `iburst` | 3 |
| Steering the system clock (its own PLL) | **not ours to write**: the combined offset goes to Stream's `SysSync` and the shared servo (below). RFC 5905's s11.3 discipline and s12 clock-adjust are replaced, as that section allows | 4 |
| `makestep 1 3` | the shared `StepPolicy`, plus "step only in the first N updates" | 4 |
| NTP server, `allow`, `ratelimit interval 3 burst 8 leak 2` | stateless answer (s9.2 FXMIT, built in phase 1), the same `[ntp] allow` list, a per-address limiter with chrony's documented interval/burst/leak meaning, optional KoD RATE | 2 |
| `refclock PHC ... tai refid GNSS` | a PHC refclock read through Stream's `RealtimeReader` (`PTP_SYS_OFFSET_PRECISE`/`EXTENDED`), TAI less TAI-UTC from the shared leap table | 4 |
| `refclock SHM`/`SOCK` (gpsd) | not needed: we read GNSS state ourselves. A PPS refclock (`/dev/ppsN`, the RFC 2783 interface) for boards without a PHC | 4 |
| `chronyc selectopts GNSS +/-noselect` | an in-process **gate with a lease**: `anyway-clock serve` grants "GNSS selectable for 90 s" each pass; no grant, no stratum 1. A crashed or hung `serve` drops stratum 1 by itself, with no `ExecStopPost` | 4 |
| `chronyc tracking`, `sources`, `serverstats`, `clients` | `anyway-ntpd` query commands over a local Unix socket, JSON; no network control protocol (mode 6 and 7 are refused by the codec; RFC 8633 s3.4) | 5 |
| `leapsectz`, leap status, kernel leap insertion | the shared `LeapTable` (leap-seconds.list), the kernel's `STA_INS`/`STA_DEL` through the shared `SystemClock::set_leap`, and LI in answers only on the last day of the month (RFC 8633 s3.7) | 4 |
| `rtcsync` | the kernel's own 11-minute copy to the RTC (chrony.conf(5)), which runs while the kernel holds the clock synchronised (`STA_UNSYNC` clear); whether the shared `SystemClock` leaves it so is UNVERIFIED | 4 |
| `driftfile` | the servo's frequency saved and restored | 4 |
| NTS (RFC 8915) | later | 6 |
| Interleaved mode (RFC 9769) | later: needs transmit timestamps | 6 |
| Hardware timestamps for NTP | later: the i226 stamping NTP packets is UNVERIFIED | 6 |

Not in scope: symmetric and broadcast modes (RFC 8633 s5.5 and s5.6 warn
against them off trusted networks), Autokey (RFC 5906, deprecated), the
mode 6/7 control protocols, `local` (no stratum without a reference,
as today), smoothing and leap smearing.

## Where it lives

- **`anyway-ntp`, a library crate** (this repo, `crates/anyway-ntp`).
  Sans-I/O at its core: packets, on-wire maths, the client checks, the
  server answer, later the filter, selection and the limiter, all plain
  functions and state machines. `net` holds the only socket code so far.
  The desktop and phone engines depend on it from crates.io once
  published (a per-crate OK from the owner), the way this repo depends on
  `anyway-ptp-servo`. Edition 2024, MSRV 1.95. One dependency:
  `getrandom` (MIT OR Apache-2.0), for request nonces.
- **`anyway-ntpd`, the daemon** (this repo, `tools/anyway-ntpd`, phase 2
  on): sockets, kernel timestamps, the control socket, the config file,
  systemd notify and watchdog. Linux first.
- **The system-clock discipline is not copied here.** Stream's
  `phc_tools::sys` (`SysSync`, with `UtcOffset`/`LeapTable`, `Oscillator`,
  `make_servo`) and `phc_tools::linux::SystemClock` are pure or thin and
  already steer `CLOCK_REALTIME` for `anyway ptp sys`. They move into a
  shared, published crate (owner question 1) and both `anyway ptp sys`
  and `anyway-ntpd` use them. Changes that move needs, all small:
  1. `SysSync` takes the stamp source from its config (today it is
     always `Hardware`; NTP is `Software`);
  2. the interval can change per sample (`Servo::set_interval` exists;
     `SysSync` fixes it at construction), since the poll interval moves
     between 16 s and 1024 s;
  3. a `Method` for NTP and one for a PPS refclock;
  4. "step only within the first N updates" next to the step thresholds;
  5. a check in the simulator (`anyway-ptp-servo::sim`) that the Kalman
     servo holds at poll intervals of 64 s to 1024 s with NTP-like noise:
     UNVERIFIED today, it was tuned at 1 s.

## How Clock's serve and holdover map onto it

The settings file keeps its shape: `[ntp] serve` and `allow` as today;
`[chrony] servers` becomes `[ntp] servers`; `render.rs` writes
`anyway-ntpd.toml` in place of `chrony.conf`.

Sources on the timehat profile: the card's clock (refclock, refid GNSS)
and the upstream NTP servers. On plain-pi: NTP servers only.

What steers the system clock and what is served become two decisions:

| Clock state (status.rs) | System clock follows | Served |
|---|---|---|
| `locked` (class 6), gate granted | the card's clock (PHC refclock) | stratum 1, refid GNSS, root dispersion from the lock limit and the receiver's stated error |
| `holdover` (class 7) | the card's clock, still within the drift budget | owner question 3: upstream stratum + 1 (today's rule), or stratum 1 with root dispersion grown from the drift budget |
| `doubted` (GNSS sanity alarm) | the NTP sources: the card followed a doubted GNSS | upstream stratum + 1 |
| free / never locked | the NTP sources | upstream stratum + 1, or unsynchronised with none |
| no usable source | holds the last frequency | LI 3, stratum 0, kiss code INIT (phase 1's `ServerState::UNSYNCHRONISED`; owner question 4) |

The gate. `serve` already computes the state each pass and calls the gate
before the pmc SETs. It will send `gate GNSS 90` over the control socket
in place of `chronyc selectopts`. The daemon treats the refclock as
selectable only while a grant is live. Restart, crash, hang or a stopped
`serve`: the grant runs out and stratum 1 stops within 90 s, with nothing
for systemd to do. The 60 s resend stays as the refresh.

Status and sanity. `status.rs` reads the daemon's `tracking`, `sources`,
`serverstats` and `clients` as JSON in place of `chronyc -c` CSV. The
GNSS-against-NTP sanity check (median NTP source offset less the card's
offset) reads the same sources. `chrony.rs` stays until chrony is removed.

Provisioning installs `anyway-ntpd.service` and disables chronyd. Only one
program may steer the system clock: the daemon refuses to start while
another steerer runs (Stream's `look_for_steerers`). The firewall rule is
unchanged (UDP 123 to the `[ntp] allow` list).

## Proving it is at least as good as chrony

The same A-B-A discipline as docs/design.md's servo measurement. Same Pi,
TimeHAT, antenna, switch port. chronyd and anyway-ntpd take turns, at
least 24 h each, chrony first and last. Every figure for both:

| # | What | How | Pass |
|---|---|---|---|
| a | System clock against the card's clock (locked) | an observer reading `PTP_SYS_OFFSET_EXTENDED` once a second, not the daemon's own figure: RMS, p99, peak | RMS within 10 % of chrony's, p99 and peak not worse |
| b | What a LAN client gets | a second Pi following PTP in hardware (its PHC is the truth); its system clock synced by NTP from the appliance; system less PHC: RMS, p99, peak | not worse |
| c | Honest root distance | on (b), the share of samples whose real error exceeds the served root distance (half root delay plus root dispersion) | 0 % for ours; chrony's recorded |
| d | Holdover | antenna pulled 30 min: stratum, LI and root distance served; (b)'s error during it | (b) not worse; (c) still 0 % |
| e | Start | power on to the first stratum 1 answer after lock, and to (a) under 1 µs | not slower |
| f | A false source | in a network namespace, one of four upstream servers 50 ms off (a responder like the phase 1 test's) | marked false, never selected; chrony's behaviour recorded |
| g | Server load | a load generator in a namespace: answers per second before drops, CPU and memory | reported, no bar; rate limiter matches the documented `ratelimit` behaviour |
| h | Interop | as a server: chronyd, ntpd, systemd-timesyncd, Windows w32time, macOS timed, sntp; as a client: chronyd, pool servers | every one syncs |

The 10 % and "not worse" bars are starting values, set with the owner from
the first chrony run. Without a second reference (a counter on the card's
pulse output) the record states precision, not absolute error, and says
so. No step waits on buying equipment.

Before the bench, on any Linux host and in CI: the phase 1 loopback tests;
a network-namespace harness with `tc netem` delay, jitter, asymmetry and
loss, run in an unprivileged user namespace where the host allows it
(GitHub's runners need `sudo` for that, as `test-firewall.sh` does);
the client steering a *virtual* clock (Stream's `ptp_sys::VirtualClock`)
so no test touches a real clock; and fuzzing of `Packet::decode`
(cargo-fuzz). chronyd can join the namespace harness as a black box with
`-x` (chronyd(8): do not control the clock): owner question 6.

## Phases

Each phase ends with its tests and the repo's gates green; none replaces
chrony on a device before phase 5's A-B-A.

1. **Codec and exchange (done here).** Timestamps and eras, the header,
   kiss codes, extension fields and MAC by RFC 7822's length rules, offset,
   delay and dispersion, client checks, the stateless answer, one query
   over loopback.
2. **Server.** `anyway-ntpd` answering on UDP 123 from a `ServerState` the
   process sets; kernel receive timestamps (`SO_TIMESTAMPNS`), transmit
   time read last; the allow list; the rate limiter; counters for
   `serverstats` and `clients`. Interop in a namespace with chronyd and
   sntp as clients.
3. **Client.** Associations with randomised ports (RFC 9109), the reach
   register, the clock filter, selection, cluster, combine, poll process,
   KoD handling (DENY/RSTR stop, RATE slows), pool name resolution, IPv6
   refids (MD5 of the address, s7.3) for loop detection. Steers a virtual
   clock only.
4. **Discipline and refclocks.** The shared discipline crate; the PHC and
   PPS refclocks; the gate with its lease; leap seconds; drift saved;
   steering the real system clock, on the bench only.
5. **Replace chrony in Clock.** The query CLI; `render.rs`, `status.rs`,
   `serve.rs` and provisioning switch over; the A-B-A run above; then
   chrony and `chrony.rs` go.
6. **Later.** NTS client and server (RFC 8915), interleaved mode (RFC
   9769), hardware timestamps, NTPv5 when it is an RFC.

## Standards

Clauses cited, no text copied.

| RFC | What we use | Phase |
|---|---|---|
| 5905 | s6 formats and eras; s7.2 parameters; s7.3 header, Figures 8 to 12; s7.4 kiss codes, Figure 13; s8 on-wire; s9.1 and 9.2 peer process, Figure 20 dispatch, Figure 21, Figure 22 checks; s14 Figure 31 (the answer) | 1 |
| 5905 | s10 clock filter; s11.2.1 selection; s11.2.2 cluster; s11.2.3 combine; s13 poll | 3 |
| 5905 | s11.3 and s12 discipline and clock-adjust: replaced by the shared servo | 4 |
| 7822 | s3: the new s7.5 (extension field format, unknown types ignored, at most 65 532 octets), 7.5.1.3 (MAC at most 24 octets alone), 7.5.1.4 (least lengths 16 and 28); s4 (no echo of request fields, many fields flagged) | 1 |
| 9748 | s3 (refids and kiss codes: uppercase letters and digits; X for experiments); s4.3 (extension field type registry; 0xF000 to 0xFFFF experimental) | 1 |
| 9109 | s4: a randomised source port per association, closed after each exchange | 1 (one socket per query), 3 |
| 8633 (BCP 223) | s3.2 enough sources; s3.4 no control queries from outside; s3.7 leap seconds announced on the last day of the month; s5.1 information leakage (ACLs); s5.4 KoD; s6.2 embedded servers | 2 to 5 |
| 8915 | s4 NTS-KE, s5 NTS extension fields (the field types are named in `packet.rs` already) | 6 |
| 9769 | s2 interleaved client/server mode | 6 |
| 8573 | MAC algorithms (AES-CMAC in place of MD5), only if a site asks for symmetric keys | not planned |
| 7384 | security requirements for time protocols: the threat list the tests draw on | informative |

The leap-second file is the IETF/NIST `leap-seconds.list` format, read by
Stream's `utc_offset` today.

## Owner questions before phase 2

1. Where does the shared system-clock discipline go? (a) a new published
   crate in Stream's repo, `anyway-clock-discipline` (SysSync, leap
   table, SystemClock behind a `linux` feature); (b) a module of
   `anyway-ptp-servo`; (c) wait for the planned `anyway-stream-core`.
   Recommended: (a).
2. Where does `anyway-ntp` live for good? (a) here, published, Stream
   depends on it from crates.io; (b) moved into Stream's workspace before
   the first publish; (c) a new repo. Recommended: (a).
3. What does an appliance in holdover (class 7) serve? (a) as today:
   upstream stratum + 1, stratum 1 only while locked; (b) stratum 1 with
   root dispersion grown from the drift budget, upstream stratum + 1 once
   the budget is spent; (c) unsynchronised.
4. What does a server with no usable source answer? (a) LI 3, stratum 0,
   INIT (built); (b) nothing; (c) LI 3 with stratum 16.
5. When does NTS come? (a) after chrony is gone (phase 6); (b) before
   chrony is replaced; (c) client only, for the engines.
6. May chronyd run as a black-box reference? (a) on the bench Pis only;
   (b) also here in a user and network namespace with `-x` (never the
   real clock); (c) no, compare against recorded chrony figures only.
