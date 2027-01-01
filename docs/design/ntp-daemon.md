# Design: Anyway's own NTP daemon

Status: phase 1 (the `anyway-ntp` crate: codec, on-wire calculations,
one client exchange) and phase 2 (the server, `anyway-ntpd`) built.
Nothing here replaces chrony yet.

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
| `refclock PHC ... tai refid GNSS` | a PHC refclock read through Anyway Base's `phc::PhcReader` (`PTP_SYS_OFFSET_PRECISE`/`EXTENDED`), TAI less TAI-UTC from the shared leap table | 4 |
| `refclock SHM`/`SOCK` (gpsd) | not needed: we read GNSS state ourselves. A PPS refclock (`/dev/ppsN`, the RFC 2783 interface) for boards without a PHC | 4 |
| `chronyc selectopts GNSS +/-noselect` | an in-process **gate with a lease**: `anyway-clock serve` grants "GNSS selectable for 90 s" each pass; no grant, no stratum 1. A crashed or hung `serve` drops stratum 1 by itself, with no `ExecStopPost` | 4 |
| `chronyc tracking`, `sources`, `serverstats`, `clients` | `anyway-ntpd` query commands over a local Unix socket, JSON; no network control protocol (mode 6 and 7 are refused by the codec; RFC 8633 s3.4) | 5 |
| `leapsectz`, leap status, kernel leap insertion | the shared `LeapTable` (leap-seconds.list), the kernel's `STA_INS`/`STA_DEL` through the shared `SystemClock::set_leap`, and LI in answers only on the last day of the month (RFC 8633 s3.7) | 4 |
| `rtcsync` | the kernel's own 11-minute copy to the RTC (chrony.conf(5)), which runs while the kernel holds the clock synchronised: the daemon tells it so, with the errors (`SystemClock::set_errors`) | 4 |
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
  systemd notify and watchdog. Linux first. Not published.
- `anyway-ntp` stays here and is published later, with the owner's OK
  (owner answer 2); nothing is published yet.
- **The system-clock discipline is not copied here.** Stream's
  `phc_tools::sys` (`SysSync`, with `UtcOffset`/`LeapTable`, `Oscillator`,
  `make_servo`) and `phc_tools::linux::SystemClock` are pure or thin and
  already steer `CLOCK_REALTIME` for `anyway ptp sys`. They move into a
  new crate in Stream's repo, `anyway-clock-discipline` (owner answer 1),
  published later like the rest, and both `anyway ptp sys` and
  `anyway-ntpd` use it. Stream's draft PR does the move (`phc_tools`
  re-exports everything under the old paths) and adds what NTP needs:
  1. `SysConfig::source`: the stamp source (NTP is `Software`);
  2. `SysSync::set_interval`: the poll moves between 16 s and 1024 s;
  3. `Method::Ntp` and `Method::Pps`;
  4. `SysConfig::ntp(poll_s)`: UTC, software stamps, one step on the first
     decision only past 125 ms (RFC 5905 s11.2.3 `STEPT`), never later
     (the step policy's later threshold 0; this covers "step only within
     the first N updates" with N = 1);
  5. `Tuning::Ntp`: the Kalman servo steers an offset out over two polls,
     not four.

  The Kalman servo at NTP's polls, in simulation (`anyway-ptp-servo`'s
  new `sim::Mode::Ntp`, all four stamps of an exchange inside one tick,
  software stamp noise, a Pi system clock model; `tests/ntp_polls.rs`):
  400 polls a run, 60 of warm-up, 3 seeds. RMS time error, mean over the
  seeds, Kalman (`Tuning::Ntp`) against the PI servo:

  | Path | 64 s | 256 s | 1024 s |
  |---|---|---|---|
  | LAN (100 µs each way, exponential PDV 20 µs) | 14.7 µs / 16.1 µs | 36.8 µs / 38.0 µs | 209 µs / 277 µs |
  | Internet (10 ms, 200 µs asymmetry, PDV 1 ms with 2 % bursts of 20 ms, 1 % lost) | 289 µs / 2 975 µs | 430 µs / 3 126 µs | 821 µs / 3 138 µs |

  No step after warm-up in any run, and the servo's stated 3-sigma
  uncertainty held for 91.9 % to 100 % of samples (the test's bar is
  90 %). With PTP's setting (four polls) the Kalman servo was 7 % worse than
  PI on the LAN at 64 s and 23 % worse at 256 s, hence `Tuning::Ntp`. The
  oscillator model past 128 s is an extrapolation of Stream's Pi 5
  measurement: UNVERIFIED until the bench runs (a) and (b) below. What
  the simulation leaves out: the clock filter (phase 3) in front of the
  servo, which picks the least-delay sample of eight and should help
  the internet case; temperature steps.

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
| `holdover` (class 7) | the card's clock, still within the drift budget | stratum 1, root dispersion grown from the drift budget so that it never understates the error (owner answer 3); upstream stratum + 1 once the budget is spent |
| `doubted` (GNSS sanity alarm) | the NTP sources: the card followed a doubted GNSS | upstream stratum + 1 |
| free / never locked | the NTP sources | upstream stratum + 1, or unsynchronised with none |
| no usable source | holds the last frequency | LI 3, stratum 0, kiss code INIT (`ServerState::UNSYNCHRONISED`; owner answer 4) |

Holdover in the server, as built in phase 2. `serve` offers a state
with a `dispersion_rate` (s/s) and a lease (`valid_for_s`). The daemon
adds `dispersion_rate × age` to the root dispersion on every answer, so
the served root distance grows from the moment of the offer, not from
the next refresh. Planned for phase 5: in holdover `serve` sets the rate
from the drift budget's bound (the oscillator's frequency bound, never
less than PHI = 15 ppm, RFC 5905 s7.2) and keeps the lease short; once
the budget is spent it offers the upstream state instead. A lease that runs out
(serve stopped, crashed or hung) turns the answers into LI 3, stratum 0,
INIT on the next request.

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
(cargo-fuzz). chronyd runs as a black-box reference only on the bench
Pis, and only the project manager runs it there; never on the
development machine (owner answer 6). Interop (h) with chronyd is a
bench run too; sntp and the loopback tests cover the development
machine.

## Phases

Each phase ends with its tests and the repo's gates green; none replaces
chrony on a device before phase 5's A-B-A.

1. **Codec and exchange (done here).** Timestamps and eras, the header,
   kiss codes, extension fields and MAC by RFC 7822's length rules, offset,
   delay and dispersion, client checks, the stateless answer, one query
   over loopback.
2. **Server (in review).** See "Phase 2 as built" below. Interop with
   chronyd as a client is a bench run on the Pis.
3. **Client (in review).** See "Phases 3 and 4 as built" below.
4. **Discipline and refclocks (in review, except as noted there).** The
   real system clock is steered on the bench only.
5. **Replace chrony in Clock.** The query CLI; `render.rs`, `status.rs`,
   `serve.rs` and provisioning switch over; the A-B-A run above; then
   chrony and `chrony.rs` go.
6. **Later.** NTS client and server (RFC 8915), interleaved mode (RFC
   9769), hardware timestamps, NTPv5 when it is an RFC.

## Phase 2 as built

- `anyway-ntp`:
  - `access`: `Network` and `AllowList`, IPv4 and IPv6 prefixes, a
    v4-mapped IPv6 source matched as IPv4. `anyway-clock-core`'s
    `[ntp] allow` check now uses the same parser, so the settings check
    and the server agree on what a network is.
  - `ratelimit`: a token bucket per address with chrony's documented
    `ratelimit` options and ranges (chrony.conf(5): `interval` -19 to
    12, `burst` 1 to 255, `leak` 1 to 4, `kod` 0 to 4; defaults 3, 8,
    2, 0). An IPv6 client is its /64. Out of tokens: one in 2^leak requests is still answered, and
    with `kod` set, one in 2^kod of the rest gets a RATE kiss; the
    others are dropped. The table holds a set number of clients; a
    new one takes the place, and the bucket as it stands, of the one
    heard least recently, so made-up addresses gain no fresh bursts.
    Every request costs the same however full the table.
  - `service`: the server with no I/O. Allow list, decode, mode 3 only,
    rate limiter, then the answer from the current offer. A request
    with a MAC gets the crypto-NAK (key 0, no digest), since no keys are
    configured. Counters for `serverstats`.
  - `Offer`: the state with `made`, `dispersion_rate` (below PHI it
    counts as PHI) and `valid_for_s` (at most 90 s), as above. `made` is
    the maker's reading of `CLOCK_BOOTTIME` with two differences: the
    wall clock less boot time, and boot time less the monotonic clock.
    Linux slews the wall and monotonic clocks together, so the first
    changes only when the wall clock is stepped, and the second only in
    suspend. The server compares them on every answer and stops at once
    on either (10 µs and 1 ms, plus the readings' own spread). The lease
    and the dispersion count from `made`, not from when the daemon reads
    the offer; an offer that has run out, was made before a step, a
    suspend, a withdrawal or a newer offer, is refused.
  - A stratum of 16 or more, an unknown leap indicator or a root
    distance of MAXDISP (16 s) or more goes out as LI 3, stratum 0, INIT
    in full (`ServerState::or_unsynchronised`).
  - A leap second is announced on the last day of a UTC month only, so
    an offer held past it does not announce another.
- `anyway-ntpd` (`tools/anyway-ntpd`):
  - a TOML config (`listen`, `allow`, `control`, `control_mode`,
    `clients`, `[ratelimit]`; unknown keys refused);
  - one socket per `listen` address (an IPv6 one is IPv6 only, so
    `0.0.0.0:123` and `[::]:123` bind together), answers sent from the
    address asked (`IP_PKTINFO`, `IPV6_PKTINFO`), receive time from the kernel
    (`SO_TIMESTAMPNS`, read through `recvmsg`, `forbid(unsafe_code)`
    kept); the transmit timestamp read just before the answer is
    encoded;
  - a Unix control socket (mode 0660 by default, never readable by
    others, set before the socket can be reached), one JSON line per
    connection: `serverstats`, `clients`, `state`, `offer`, `withdraw`.
    Each connection has 2 s in all to send and 2 s to take its answer;
    they run side by side, at most 16, and one more drops the oldest,
    so a slow peer cannot hold up a `withdraw`. A second daemon on the
    same control path is refused; a stale socket is replaced; a file
    that is not a socket is left alone;
  - the command line: `anyway-ntpd run --config FILE`, and `serverstats`,
    `clients`, `state` to query a running daemon, `offer` and `withdraw`
    for the bench;
  - `contrib/systemd/anyway-ntpd.service`: a user and group of its own
    (`contrib/sysusers.d`), one capability, to bind port 123, and a
    memory limit. It only serves, so it stops no other program:
    something else must keep the clock right. The drop-in
    `anyway-ntpd-steer.conf` is for `steer = "system"`: it adds
    `CAP_SYS_TIME` and stops the other programs that steer. Not
    installed by provisioning.
- Tests: the codec and service units; `fuzz/` (cargo-fuzz: a datagram
  through the codec and the whole server, a control line through to the
  state it would serve); `tests/review.rs`, one test for each fault an
  independent review found (the wildcard pair in a network namespace of
  its own); daemon tests on loopback
  (the lease from INIT to stratum 1 and back after it runs out, withdraw,
  bad offers and garbage on the control socket, the allow list, a
  rate-limited flood, IPv4 and IPv6, the control socket's mode and
  refusal of a second daemon). Nothing touches the system clock; nothing
  listens beyond loopback.
- Not yet: systemd notify and watchdog, the gate over the control
  socket (phase 4 with the refclock), reading the drift budget in
  `serve` (phase 5).

## Phases 3 and 4 as built

`anyway-ntp`, all with no I/O:

- `filter`: the 8-stage clock filter (RFC 5905 s10): least-delay
  sample, peer dispersion weighted 1/2 to 1/256, jitter as an RMS (the
  text's sqrt(sum / (n - 1))), no new offset from a stage already used;
  the dispersion and jitter follow every sample all the same, a
  departure (below).
- `source`: one server (s9, s13): reach register, a dummy tuple after
  three silent polls, the filter cleared after eight, back-off after
  UNREACH (24) polls, iburst (8 requests 2 s apart, on the first request
  to a server that is not reachable, s13.2, and once more when it answers
  again, which the RFC does not have: an empty filter would take hours
  to fill at long polls; bursts start at least 64 s apart, or one
  shortest poll after a step), the accept rules
  of s11.2.1 (reachable, synchronised, root distance under MAXDIST plus
  PHI times the poll, not synchronised to this machine). Kisses are
  taken only with the right origin timestamp (RFC 8633 s5.4): DENY and
  RSTR stop the source, RATE raises the poll by one or to the server's,
  never past 13 (two hours, RFC 8633 s5.4). Default polls 64 s to
  1024 s, the range the shared servo was simulated at.
- `select`: selection (s11.2.1, with "d <= f" where the text says
  "d = f"), cluster (s11.2.2, NMIN 3, merit stratum × MAXDIST plus root
  distance), combine (s11.2.3, weights 1/root distance).
- `system`: the system variables of Figure 25 (root dispersion
  increment at least MINDISP), PANICT 1000 s unless the caller allows a
  cold-start step, CMIN as a setting (RFC 8633 s5.2), the leap
  indicator a majority of survivors give, acted on and served only on
  the last day of a UTC month (RFC 8633 s3.7), IPv6 reference IDs as the
  first four octets of the MD5 of the address (s7.3; the `md-5` crate).
- `pool`: up to 4 sources per name (RFC 8633 s3.2). A member stopped by
  a kiss, or a falseticker in 8 updates in a row, is dropped, set aside
  for a day and replaced. When a member has been silent for three polls
  the name is looked up again, at most every 300 s, and a new address
  takes its place; if there is none, it stays, so a network that was
  down finds its servers again.
- `refclock`: a reference clock as a stratum 0 source with its own
  filter; a gated one counts only while a grant is live (the gate of
  "How Clock's serve and holdover map onto it"); a pulse per second is
  numbered to the nearest second only while the last update is within
  0.4 s.
- `peers`: all of these together; the poll lengthens after 8 updates in
  a row within 4 system jitters and shortens after one outside.

### Departures

Three, all on by default; the first two each with a setting that gives
the RFC's own rule. RFC 5905 states those in plain prose (no RFC 2119 word), and its
section 11.3 lets an implementation use another clock discipline; ours
is the servo Stream uses, and it is what makes the first one needed.

| ID (proposed) | Clause | The RFC | Ours | Setting for the RFC's rule |
|---|---|---|---|---|
| `ntp.steer-on-newest` | 11.2.3 | The combined offset of the filters goes to the discipline, each time the system peer's filter passes a sample for the first time | The survivors' newest samples, combined with the same weights, each only if it came within its last poll and its delay is within 3 jitters, a quarter or 50 µs (whichever is most) of its filter's least delay; once per round, when the round's answers are in, and at most once in half a poll | `steer_on = "filter"` |
| `ntp.filter-refresh` | 10 | When the least-delay sample is not new, the peer variables stay as they were | Its dispersion and jitter still follow every sample | `refresh_dispersion = false` |

| `ntp.samples-follow-steering` | 10 | A sample keeps its offset; its dispersion grows at PHI, 15 ppm | When the clock is steered, the offsets kept move with it | none: the caller of `Peers::slewed` decides |

Selection, cluster, combine and every variable served are the RFC's
either way.

`steer_on = "filter"` is the clause alone: an update as each answer
comes in, in a burst too. What the daemon adds for its servo (once a
round, not in a burst, at most once in half a poll) is off there.

Why the first. A filter passes its least-delay sample once, and that
sample can be up to eight polls old. Two things follow for a servo.
Updates come irregularly, often several polls apart: in the runs below
some 100 to 190 in two days, where newest samples give 200. And each offset is of
some polls ago, while the servo takes it as of now and corrects again
what it has corrected since. A servo told that its updates come at every
poll steers far too hard on them, so part of the difference below is a
mistuned loop, not the clause. Telling it a longer interval removes that
part; the age of the offsets remains.

Why the second. To the letter, a first sample that happens to have the
least delay keeps the dispersion of a filter with seven dummies, nearly
8 s, and the source is past MAXDIST until that sample leaves, eight
polls on. (Appendix A, which is not normative, computes them each time.)

The evidence, from `anyway-ntpd/tests/closed_loop.rs`
(`the_departures_from_rfc_5905_compared`, `TABLE=1`, `-- --nocapture`):
the whole loop with a simulated Pi crystal, 10 seeds, two days at 64 to
1024 s polls (the public pool: to 256 s), the first six hours left out.
RMS error, median and worst seed, ms; "understated" where the true error
was ever past the root distance served:

| Steered on | Servo, and the interval it is told | LAN | Internet | Public pool |
|---|---|---|---|---|
| newest | Kalman, the poll (the daemon) | 0.079 (0.092) | 0.34 (0.39) | 0.57 (0.62) |
| newest | PI, the poll | 0.14 (0.17) | 0.34 (0.38) | 1.4 (1.5) |
| filter, paced as the daemon does | Kalman, 1 poll | 1.7 (3.5) | 1.3 (2.0) | 0.53 (0.61) |
| filter, paced as the daemon does | Kalman, 4 polls | 1.3 (4.1) | 1.1 (1.7) | 0.55 (0.65) |
| filter, paced as the daemon does | Kalman, 8 polls | 1.5 (4.2) | 1.2 (1.9) | 0.58 (0.69) |
| filter, paced as the daemon does | PI, 1 poll | 4.7 (19), understated | 4.2 (5.2), understated | 9.0 (16), understated |
| filter, paced as the daemon does | PI, 4 polls | 1.4 (6.3) | 1.3 (1.8) | 0.59 (0.68) |
| filter, paced as the daemon does | PI, 8 polls | 1.3 (5.9) | 1.7 (3.1) | 0.58 (0.64) |
| filter, the clause alone | Kalman, 1 poll | 1.3 (5.2) | 1.5 (4.6) | 0.55 (0.63) |
| filter, the clause alone | Kalman, 4 polls | 1.7 (5.6) | 1.4 (5.5) | 0.54 (0.70) |
| filter, the clause alone | PI, 1 poll | 4.7 (11), understated | 2.4 (11), understated | 17 (21), understated |
| filter, the clause alone | PI, 4 polls | 1.6 (5.3) | 1.6 (2.9) | 0.61 (0.73) |

Against the best row of the RFC's rule for each path, newest samples
with Kalman do 17 times better on the LAN and 3 times on the internet
path, and with PI 9 and 4 times. On the public pool they gain nothing:
0.57 against 0.53 ms with Kalman, and with PI the filters do better
(0.58 against 1.4), since they pick the quiet samples out of the noise.
So the departure earns its place on quiet paths, which is where Clock's
are, and costs little on noisy ones with the servo the daemon uses.
The rows told one poll show the mistuning, not the clause.

The second departure makes no difference to the error any more: with a
falseticker at 16 s polls the worst seed is 0.07 ms with it and without
(0.17 without before the newest samples went through selection
themselves). What it still does is let a source count at the start when
its first sample had the least delay.

Why the third. Our servo steers at up to 500 ppm, 32 ms in a minute,
which PHI does not allow for. The offsets in the filters then say where
the clock was, and a right new answer was held to an interval of old ones
that no longer are: the servo was sent the wrong way. What counts as
steering is the adjustment set, less what the crystal needs; the
discipline estimates that from each two readings in a row. The filter
rows above are all better for it (Kalman, 1 poll, the clause alone: 4.9
ms before, on the LAN), and the daemon's own row is as it was.

These are simulations; the bench has measured none of the three. They say nothing
against RFC 5905's rule with RFC 5905's own discipline, which was not
tried.

### What the bench found, and the figures before it

A client on public servers went astray on a Raspberry Pi on 2026-12-22:
18 ms from chrony after 45 minutes, its frequency jumping between -14
and +40 ppm. Fed the logged readings, the servo gives back the logged
frequencies, so the cause is known, not inferred. The Kalman servo
starts out believing software stamps to be good to 5 µs, throws out what
is more than four standard deviations off, and learnt its noise only from
what it kept. These servers scatter by 2 ms. It took a frequency from
its first three readings, threw out 16 of the 21, and moved only when
eight rejections in a row made it call a change. A second client beside
it looked steady because it, too, was ignoring most of what it read. The
root distance served covered the error all the time (57 % of it used at
most).

The fix, in Anyway Base (`Tuning::Ntp`), is that the servo is told the
burst's jitter before its first reading. Fed that trace, its error is
1.0 ms RMS from the sixth reading on; it was 13.6. From there it also
learns the noise, up from readings it throws out and down when they come
closer than expected. That does nothing for this trace; it is for noise
that changes later, and for a first burst that misled it (a noise told a
hundred times too large is unlearnt; at first it was not).

On the other client's trace the new servo is worse: 0.53 ms RMS against
0.31. The old one had a lucky start: its first five readings gave it
nearly the right frequency, and then it threw out 10 of the 25. With the
same readings in random orders the new one is better in 97 % (median
0.45 ms against 3.8); with the first five kept and the rest shuffled, in
42 % only, though its bad cases are milder. So it buys safety from a bad
start, not better steering after a good one.

"Locked" is said of the readings: the last four fell within three times
their noise, at least 1 ms and at most 5. It is not a bound on the true
error (in the first client's noise the clock is over 2 ms off for a
sixth of the time it says so, by the review's measure), so the status
never gives the word alone: `tracking`'s `summary` reads "locked: readings
within 5.0 ms; estimated error 2.1 ms, at most 48.0 ms". The estimate is
the servo's belief and three of its standard deviations, and not a
bound: in 3,600 simulated runs the true error was past it for 0.24 % of
the time on the worst path, for 7 % of the worst run, and by 0.8 ms at
the most. An error all the servers share is not in it, and only "at
most", the root distance, covers that. (With `servo = "pi"` there is no
estimate.) And with noisy readings "locked" also needs the
estimate to be within 5 ms: on a public pool one simulated run in twelve
did not get there in the first hour. The readings are held to 5 ms from the
servers: fed the first client's offsets and jitters, it says "locked" at
none of the readings more than 5 ms off.

What no servo can see: if every server is 10 ms off, it follows them all
within some ten polls. Servers that are 10 ms off one time in ten, and
get past selection, cost 0.21 to 0.44 ms RMS at 1024 s polls, and 23 to
28 µs at 64 s (Anyway Base's simulation). Against the first there is only
the choice of servers that do not share a source.

Why the simulation had not shown it: it left out the first six hours, and
its servers were too quiet. Both are tested now
(`the_first_hour_on_every_path`, `four_public_pool_servers`). It then
showed a second fault. Sources drift out of step (a burst, a RATE kiss, a
pool member added later), and then one new sample is combined with
others from before the clock was last moved. All sources are now asked on
one grid of time, and only samples of the round itself steer. The
grid starts at a random moment within the longest poll, so that machines
that start together after a power cut do not go on asking in step.

Every figure given here before for polls of 256 s and more had one or
both faults in it. So had the comparison of the servos: PI looked better
at long polls because Kalman was partly deaf.

### Where the servo's first idea of the noise comes from

From the system jitter of the first update, which has the servers'
differences in it. On the bench one slow server made that 24 ms where the
readings scattered by 5, and the estimated error stayed too large for an
hour. The typical server's own jitter instead was tried and dropped
(2026-12-22, simulated, 60 runs of two hours on nine kinds of path): with
one slow server the largest estimate after ten minutes was 2.0 ms for 4.8,
but where servers differ by 8 ms and a fifth of the answers is lost, the
RMS error was 8.3 ms for 4.6, and it said "locked" with the clock up to
60 ms off. The caution is worth its price.

### Which servo, and how long a poll

`the_servos_by_poll_interval`: polls held fixed, newest samples, 10
seeds, median RMS in ms.

| Poll | LAN, Kalman | LAN, PI | Internet, Kalman | Internet, PI | Pool, Kalman | Pool, PI |
|---|---|---|---|---|---|---|
| 16 s | 0.003 | 0.004 | 0.12 | 0.25 | 0.20 | 1.1 |
| 64 s | 0.006 | 0.006 | 0.15 | 0.32 | 0.33 | 1.4 |
| 128 s | 0.009 | 0.009 | 0.18 | 0.32 | 0.43 | 1.4 |
| 256 s | 0.014 | 0.019 | 0.22 | 0.32 | 0.57 | 1.4 |
| 512 s | 0.030 | 0.052 | 0.29 | 0.34 | 0.70 | 1.4 |
| 1024 s | 0.078 | 0.14 | 0.36 | 0.36 | 1.0 | 1.5 |

Kalman is as good as PI or better on every path and at every poll (they
tie at 64 and 128 s on the LAN), so there is nothing to choose by the
poll interval: the daemon uses Kalman.

With the poll adapting from 64 s up to maxpoll, as the daemon runs:

| maxpoll | LAN, Kalman | LAN, PI | Internet, Kalman | Internet, PI | Pool, Kalman | Pool, PI |
|---|---|---|---|---|---|---|
| 10 (1024 s, the default) | 0.079 | 0.14 | 0.34 | 0.34 | 1.0 | 1.4 |
| 9 (512 s) | 0.030 | 0.051 | 0.28 | 0.32 | 0.70 | 1.3 |
| 8 (256 s) | 0.014 | 0.020 | 0.22 | 0.32 | 0.57 | 1.4 |

A maxpoll of 8 gives a fifth of the error of 10 on the LAN and six
tenths of it or less on the others (question 4; the bench decides).

### Steering the system clock

`steer = "system"` is for the bench only until bench run B2 has passed,
and is refused unless `bench_steer_system = true` stands beside it. (B2:
24 hours on a Raspberry Pi that nothing else relies on, against a card's
clock kept by PTP: one step, at the start; the root distance stated never
under the error measured.) A review
of the whole client listed what had to be right first; this is how each
is done.

- **A reference clock is trusted for the time** (the project manager's
  ruling). While one is usable (granted, fresh, not doubted) the clock
  follows it alone. Servers only check it: when at least two, a
  majority, agree on a time more than 100 ms from it, and further than
  both distances allow, it is doubted, as Clock's own sanity check does
  (`ntp_limit_ms`, `ntp_min_sources`). It is trusted again within 50 ms.
  One server alone can never cast doubt, nor can a delay the servers
  share outvote the reference.
- **A first step of more than 1000 s** needs three servers that agree, or
  a reference clock once the servers have had their say; `first_step_any
  = true` lifts that. With no server configured a granted GNSS clock does
  it alone and at once. With servers, its step waits until the first
  bursts of all of them are in, or, for those that do not answer, 120 s
  from the start (`SERVERS_FIRST_S`: a burst takes 14 s, a name is looked
  up again after 60): a Pi with no battery clock and no network must
  still start. If two servers contradict the receiver, it is doubted and
  does not set the clock. The log says so in capitals, with the size of
  the step and both dates. A time before the program's own build (less a
  day) is refused from anyone, which also catches a receiver whose week
  number has rolled over.
- **A reference clock's step can be undone.** If the servers come later
  and contradict it, two of them can set the clock back to within 1000 s
  of where it was; any other date still takes three.
- **What this does not hold back.** A receiver wrong by less than 1000 s
  is followed at once and put right only when the servers have been
  heard: 900 s ahead, the clock was stepped after 2 s and put back after
  199. Servers that come up just before the 120 s are over are asked too
  late to count. And one good server alone cannot stop a wrong receiver,
  nor undo what it did: that takes two.
- **Newest samples go through selection too**, each with the distance of
  the sample alone. A server that was good and starts to lie is left out
  at its first sample; in the test it would have moved the clock by
  milliseconds each round. If no majority agrees so, the samples are held
  to the interval the filters agreed on and their median is taken.
- **The state served ends with what it rests on**: a grant revoked, at
  once; one run out, a doubt, or a silent reference clock, at the next
  pass (10 ms). The servers are then asked at once, not at their next
  poll, which could be 1024 s away.
- **The clock is taken over last**, when every socket is bound, and only
  if no other program steers it: chronyd, ntpd, timesyncd, phc2sys,
  `ptp4l -S`, `anyway phc sys`, `anyway ptp sys` or another
  `anyway-ntpd` that may set the clock (Anyway Base's `steerers`). If
  `/proc` hides processes, or in a container, it cannot know, and
  refuses. It looks again right after and once a minute: when another
  has started, the daemon stops and leaves the clock as the other has set
  it. The look is by name, so a renamed program is missed; the drop-in's
  `Conflicts=` keeps the usual ones away as well. On SIGTERM or SIGINT the clock is left at the
  frequency learnt, without the part that was steering an offset out,
  or, with fewer than eight readings, at the one it had. A crash or
  SIGKILL leaves the last one set.
- **Loops and doubles**: on a wildcard address, every address of the
  machine counts as its own. The same address and port is one source,
  however often it is listed or in however many pools.
- **RATE holds**: the poll is not shortened below it, no burst is sent,
  and a reset does not bring the next request forward.
- **Nothing spins**: a request that cannot be sent waits for the next
  poll, clocks that cannot be read are tried once a second, and one
  request's socket is read 16 datagrams a pass, 64 in all.
- **Servers that differ still set the clock.** When no majority of them
  agrees, section 11.2.1 gives no update, and the clock stays where it is:
  two servers 10 ms apart left one 40 s wrong for good. Now they are
  allowed for by as much more as they differ, and the clock goes to their
  middle, if they differ by less than the step threshold (125 ms, and 188
  once it is so, or it would come and go at the edge), or if the clock is
  off by more than three times what they differ by. The error stated
  reaches to the farthest of them. If they are farther apart than that and
  the clock is among them, it is left, as by the RFC.
- **A majority is one of all**, not of those the clustering leaves (section
  11.2.2 prunes to three: of two camps of three, two and one). It is
  counted over the servers that passed the selection and those within 125
  ms of them. Without one, every such server is in the error stated.
- **A step of more than 1000 s needs a date they agree on**: three servers
  at least, and most of all that were heard in their last eight polls,
  within 125 ms of one another. Those must have passed the selection, but
  most of those that did is not enough (a server that states a lot of itself
  passes it far off), nor most of those fit to use at the moment (right ones
  that lose answers often are not). Until those that agree are most of all
  that are configured, the others have five minutes from then to be heard.
  The limit: three false servers that agree set the date if they are most of
  all that are heard after those five minutes. That is so when the right
  ones are silent, and can be when they are late and lose a lot: four right
  ones from 250 s on beside three false ones, with half of the answers lost,
  11 of 150 runs (2 with 30 % lost, 59 with 70 %; none where the right ones
  were there from the start). With a small lie the same goes for the error
  stated: five right servers, four false ones together 0.167 s off, half of
  the answers lost, and once more false ones were heard than right: 167 ms
  off, 156 stated (hostile world, seed 11000436). The middle of two dates is nobody's.
- **A step goes to what they agree on**, or it is not made: within the
  interval agreed on and what the crystal may do between the two readings
  it is worked out from, never a share of the step. The step itself serves
  nothing: new answers that pass the ordinary rules do, and the error stated
  then reaches every server that agreed
  (`a_step_to_a_date_is_served_by_new_answers_and_states_the_spread`).
- **What they say is stated when nothing can be made of it.** If no update
  comes of new answers (no majority, or a round still coming in), and
  servers that agreed on the last one say the clock is further off than is
  stated, that is stated, growing by 121 ppm, and they are asked soon.
- **The middle decides nothing**: once the servers agree, the first step is
  still to come.
- **A server whose own clock was set** shows it by an answer that cannot
  be true together with one kept. So does every server when this clock's
  crystal changes, and one answer does not tell the two apart. Either way
  the new offset is gone by: what was kept is moved to it, and what they
  differed by (up to 125 ms) is added to its dispersion. No server becomes
  unfit by it, or a crystal's change would take them all. No burst follows:
  a server that jitters would be asked all the time
  (`servers_that_jitter_are_not_asked_all_the_time`). In simulation four
  servers that jitter by 1 ms on paths of 0.2 ms are asked 43 times an hour
  each, 61 with 30 % of the answers lost; quiet ones 6 to 7 times.
- **A crystal that changes** (its frequency by tens of ppm, at a poll of
  1024 s) shows in the rates of a majority of the servers; a server that
  was set shows one that no other does. (A server alone has to show it
  twice.) The servo holds such offsets for outliers, some eight of them:
  if all of the interval agreed on is on one side of zero and the servo
  does not act on it, it starts afresh, and the servers are asked soon. (Not
  with a reference clock, whose noise it holds back rightly:
  `a_noisy_card_is_smoothed`.) In
  simulation, for a change of 30 to 100 ppm: within 5 ms again in 5000 s,
  mostly far sooner, and never unserved. Until the first answers after it,
  nothing shows it: the clock leaves by more than the 15 ppm allowed for,
  and may be off by more than stated. At 60 ppm that was for up to 582 s
  and by up to 26 ms, at 100 ppm 772 s and 66 ms; with 40 % of the answers
  lost 1669 s and 142 ms. (Paths alike both ways.) Within the 15 ppm allowed
  for, never, even with the whole path on one side and every server wrong by
  99 % of what it states: 0 of 1620 runs. With steps of 25 ppm in that world
  8 of 540, by up to 10 ms for up to 1330 s, all with 40 % lost. With 10 ms
  paths, a change of 30 ppm is told from the
  paths' own error only at some 3 polls; and at 100 ppm the clock was off by
  up to 0.20 s on the way, in 5000 runs.
  (`a_crystal_that_jumps_is_followed`)
- **The clock gets set, and soon.** `the_clock_gets_set_and_soon` holds
  this over random mishaps, from an error of a millisecond to ten years:
  a start, a clock set wrong or woken wrong, gaps, a card that goes, comes
  back or comes late, up to two false servers among eight. 10 minutes
  after the last of them the clock is within the error stated and served,
  if a right card is there or at least three right servers that are most
  of them; after an outage in 27 minutes, as a server may not be asked for
  1024 s. `two_camps_of_servers_are_stated_and_got_over` does the same for
  an even split, from 2 ms to hours apart: never understated, and right
  again 27 minutes after they agree.
- **A minority does not steer.** Where answers are lost, a false server
  can be the only one with enough of them to be used, or the only one to
  answer in a round. In a round the others vote by the best answer kept of
  them; if no majority agrees, nothing is steered. While servers that
  have answered too, but lack answers in their filters, put the clock
  somewhere else and outnumber it, the clock is neither steered nor
  stepped by it, and the error stated reaches to where they put it.
- **A gap in the answers.** When what the last reading said has been
  steered out and the next is overdue, the steering stops there and the
  clock keeps the crystal's frequency; the servo alone would go on for two
  and a half polls and run as far past the right time again. The same when
  an update has nothing to steer by. When the answers are back the servo
  starts afresh and the polls are short again.
- **The crystal's frequency** is estimated beside the servo, with how far
  it may be off, from each server by itself: two of its answers, and what
  the clock was adjusted by in between. A server that lies by a constant
  shows it as well as any; samples of several servers taken for one would
  show their differences (it was up to 140 ppm wrong that way). What a servo has learnt from a source that was wrong, or
  in the middle of steering, is held to it. Until it is known, the error
  stated grows by as much more, and so does that of the samples kept.
- **Leap seconds** come from the leap table while it has not expired.
  Without one, a reference clock or three servers must announce it.

Never run yet by anyone: `SystemClock::take_over` from this daemon. The
tests stand a virtual clock in for it.

What it does with the rest of the kernel's clock state:

- **The tick** it leaves alone. chronyd moves the clock with the kernel's
  tick as well as its frequency; this daemon only ever writes the
  frequency (held to 500 ppm). So the tick stays as it was found, and
  there is nothing to put back; the frequency left at the end goes with
  it.
- **`STA_UNSYNC`, `maxerror` and `esterror`** it states truthfully. The
  kernel copies the time to the RTC only while `STA_UNSYNC` is clear, and
  `timedatectl` says "synchronized" while `maxerror` is under 16 s. The daemon sets the bit when
  it takes the clock over (another program's claim is not its own),
  clears it with every state it serves, giving the root distance and the
  estimated error, and sets it when it has no time and when it stops. If
  it dies, the kernel's own error grows by 500 ppm until it sets the bit
  itself.

### Reference clocks read here

A `[[refclock]]` with `phc = "/dev/ptpN"` or `pps = "/dev/ppsN"` is read
by the daemon, through Anyway Base's readers; without either its samples
come over the control socket, and one that is read here takes none from
there.

- **A thread for each, holding nothing while it reads.** A driver may keep
  a reading waiting without limit. The daemon serves, answers and stops all
  the same. A device that does not open or fails is tried again every 10 s
  and said once in the log.
- **`error_s` has to be given**: how far the reference may be from UTC.
  Reading a card's clock says how the system clock stands to it, not how
  right it is. It is the root dispersion served.
- **A card on TAI** (the default) is taken to UTC with the leap-second
  table alone. With no table, or an expired one, the card gives no time:
  an expired table does not know of a leap second announced since, and
  the answer would be wrong by a whole second. From 60 days before it
  expires the daemon says so, in the log once a day and as
  `leap_table_warning` in `tracking`. **The table comes with the package
  `tzdata`** (Debian, Raspberry Pi OS and Fedora:
  `/usr/share/zoneinfo/leap-seconds.list`), so an ordinary system update
  brings a new one, twice a year; it is read again every five minutes,
  without a restart. The one of `tzdata` 2026f is good until 2027-06-28.
  A later idea, not built: servers that agree could confirm the whole
  second of TAI - UTC while the table is out of date, since they need only
  be right to half a second for that.
- **A pulse says neither which second it marks nor whether its edge is the
  right one.** While a reference clock with a full time is usable, a pulse
  that is further from it than both their stated errors is doubted. With
  servers alone beside it, a pulse is doubted as soon as it is outside the
  interval they agree on: how small an error that shows depends on how
  near they are, so check the edge all the same. A doubt lasts until a
  full time, or servers whose interval holds the pulse, clear it; that the
  other falls silent does not.
- **What contradicts a reference is in the error stated.** On every answer
  the client keeps what the server says less what the reference says,
  which does not depend on the clock being steered. By how much the
  servers together differ from the reference that leads is added to the
  root dispersion, in full, also inside their interval: a fault there
  would show in nothing else. The cost: beside internet servers whose
  paths are uneven by some milliseconds, a right receiver states those
  milliseconds. Two references that differ, with no servers to say which
  is right, state their difference. A reference that contradicts the rest
  is not "locked" on beyond 5 ms, and `tracking` says so
  (`contradicted_by_s`).
- **A reference may drift between the servers' answers**, a card nobody
  disciplines for one, and the clock with it. Its own samples show the
  rate it asks of the crystal, and the servers have shown the crystal's:
  the difference, and what is not known of it, is counted from the
  servers' last word on. When fewer than two servers have spoken in 2048 s
  that ends, and the reference is trusted alone, as with no servers: their
  silence does not stop a right receiver. A drift that had been seen goes
  on counting then, for as long as they are silent. What that leaves:
  - A drift too slow to be seen yet when they fall silent is stated only
    for those 2048 s. A card that drifts by 2 ppm was understated from
    three hours on, by up to 58 ms after eleven. No figure that holds for
    good can be given: any rate allowed for would end in a second, and a
    right receiver would stop being served because its servers are gone.
    With no servers at all it is the same.
  - A right receiver can be taken for a drifting one, when the crystal
    changes by 10 ppm an hour while the servers are silent for days: it
    states more and more, and in some runs of 60 was not served for a
    while. That errs on the safe side.
- **While a reference leads, the servers are asked at least every 256 s**,
  since only they can show that it drifts. That is still polite: public
  servers are made for polls of 64 to 1024 s, and it is one request each.
  What slows it down goes first: a server that says so (a RATE kiss), the
  back-off for one that does not answer, and a longer `minpoll`. The
  requests of one machine go out together, on a grid that begins at a
  random moment, so that many machines do not ask at once.
- **What this costs**, simulated, in the error a right receiver states, on
  average (and at the most). 5.0 ms of it is the RFC's MINDISP.

  | Beside the receiver | Asked every 256 s | Every 1024 s, before |
  |---|---|---|
  | no servers | 5.0 (5.0) | 5.0 (5.0) |
  | LAN servers | 5.4 (5.9) | 7.2 (10) |
  | paths of 10 ms, even | 5.7 (6.7) | 7.5 (11) |
  | the same, 0.5 ms uneven each way | 6.1 (7.0) | 7.8 (11) |
  | the same, 2 ms uneven each way | 7.6 (8.5) | 9.3 (13) |
  | servers that fell silent | 18 to 19 | (not measured) |

  The last is for as long as they are silent: a drift may have begun in the
  2048 s before that was noticed. With servers alone the distance stated is
  wider by 1 to 4 % than before.
- **A reference that appears, comes back or jumps** has the servers asked
  at once, and leads when they have answered or failed to.
- **The rule for all of it: the true error is never past the error
  stated.** `the_true_error_is_never_past_the_error_stated` holds it over
  random clocks (up to 100 ppm off), servers, references and faults, with
  either servo, noisy paths, up to 60 % of the answers lost and the
  network down for up to 4000 s, and references that drift, on made-up
  time (`RUNS` and `FROM` for more seeds than the usual 60).
  `a_liar_where_answers_are_lost_is_in_the_error_stated` does it for
  twelve hours with one false server among three or four, its lie growing
  by up to 20 ppm. Not held: with a lie that grows by 50 to 100 ppm and a
  third or more of the answers lost, the true error was past the one stated
  in 4 of 6000 runs, by 0.8 ms at the most. What it leaves out, since
  no client can know it: false servers in the majority; a wrong reference
  that showed no drift while servers answered, once fewer than two right ones
  were heard in the last 4096 s, or while the network is down; and
  servers' own errors under 0.1 s and the unevenness of their paths, which
  are allowed for on top.
- **The right to the devices** is not in `anyway-ntpd.service`, which hides
  them all. `anyway-ntpd-refclock.conf` allows the two kinds, to read, and
  `contrib/udev/70-anyway-ntpd.rules` gives the daemon's user the right by
  an access list (package `acl`), so that a ptp4l which has the card
  through the group `clock` (systemd 258 and later) keeps it (run with
  systemd 262 and KVM's card: a user of `clock` can still open it for
  writing, the daemon's only for reading). That cannot
  set a card's clock: the kernel wants a descriptor open for writing for
  that. Kernels before about 6.15 do let a read-only one change what the
  card's pins do (UNVERIFIED for Raspberry Pi OS's 6.12); this daemon has
  no code that does.
- **A device is trusted by its path**, and `/dev/ptp0` can be another card
  after a driver is loaded again. The log says what the kernel calls the
  device when it is opened, and warns when that has changed. Better to
  give a link that stays with the card: provisioning makes
  `/dev/ptp-<port>`, and a udev rule with `SYMLINK+=` does it for any
  other. If the driver is loaded after the daemon has started, restart
  the daemon: systemd looks up the device numbers it allows at the start.
- **A read that hangs in a driver** holds up nothing else; after 10 s the
  log says so.
- **A leap second** is not known to a card's clock or a pulse. While there
  is no leap-second table in force, one that most of at least three
  servers announce is taken from them, also while a reference clock leads.
  Fewer are not acted on, and the log says so on the day.

Before the first step, and while the root distance is a second or more,
nothing is served and the kernel is not told "synchronized": a clock known
to be seconds off is no time to give, however large an error goes with
it.

All of this was run in a virtual machine under systemd (kernel 7.3.10,
Debian 13): KVM's clock as the card, a test module's pulse, and the
system clock itself, set 4.5 s wrong: one step, then under 0.1 µs from
the reference, through a restart and a kill. It showed two faults, both
fixed here: the kernel was told "synchronized" before the step, and a
pulse 238 ms from the card's clock was followed. No card and no receiver
has been read by it yet.

### Bench run B2: the system clock, from servers only

For a Raspberry Pi that nothing else relies on, attended, with **access to
its console** (screen and keyboard, or serial): if the network's logins
depend on the time, a wrong clock locks them out. No reference clock.
Its first ten minutes (step 4) were run on 2026-12-22, on Raspberry Pi
OS; what they showed is at the end. Not across 31 December (or any
end of a month), and without suspending the machine.

The unit is started, never enabled, so after a reboot the machine's own
time program is back. That is not all of a way back: the kernel may by
then have written the time to the RTC, if there is one. After any
restart, look at the date.

`KEEPER` below is the time program that runs there now, found in step 1
(`systemd-timesyncd` on Raspberry Pi OS as it comes; `chrony` where that
is installed). Commands are for a root shell, in one directory.

What it is measured against: the card's clock, kept on a grandmaster's
time by a ptp4l with hardware timestamps, follower only. That may run
beside the daemon; phc2sys may not. The daemon does not see the card.
Where there is no card clock to trust: other servers than the daemon's
own, asked by a small program that only reads. (Not `chronyd -Q`: it
sets nothing, but the daemon takes any chronyd without `-x` for another
one that steers, and stops.) Their own error is then in every figure,
some milliseconds for public ones, so the limits below cannot be tighter
than that.

1. **Record what is there.** Raspberry Pi OS comes without `adjtimex`,
   and without `hwclock` (package `util-linux-extra`), which is only of
   use where there is an RTC:
   ```
   apt-get install adjtimex
   systemctl list-units --type=service | grep -Ei 'chron|timesync|ntp|phc2sys|ptp4l' | tee units.txt
   adjtimex --print | tee adjtimex.before
   ls /dev/rtc0 && hwclock -r | tee hwclock.before
   timedatectl | tee timedatectl.before
   phc_ctl eth0 cmp                             # the card is on TAI, 37 s ahead
   ```
   Stop phc2sys by the name found (Debian's is a template: `phc2sys@`, then
   the interface).
   **Go only if** the tick reads 10000, and the system is within a few
   milliseconds of the card. With another tick: `adjtimex --tick 10000`,
   five minutes, and look again.
2. **Install** the program as `/usr/local/bin/anyway-ntpd`, then from
   the repository:
   ```
   install -D -m 0644 contrib/sysusers.d/anyway-ntpd.conf /etc/sysusers.d/anyway-ntpd.conf
   systemd-sysusers /etc/sysusers.d/anyway-ntpd.conf
   install -m 0644 contrib/systemd/anyway-ntpd.service /etc/systemd/system/
   install -D -m 0644 contrib/systemd/anyway-ntpd-steer.conf \
     /etc/systemd/system/anyway-ntpd.service.d/steer.conf
   install -d /etc/anyway-ntpd
   cat > /etc/anyway-ntpd/ntpd.toml <<'END'
   [client]
   servers = ["SERVER 1", "SERVER 2", "SERVER 3", "SERVER 4"]
   steer = "system"
   bench_steer_system = true
   END
   systemctl daemon-reload
   ```
   Nothing under `listen`: it serves nobody.
3. **A way back that needs nobody**, before the start (for step 4,
   `30min`; again for step 5, `26h`):
   ```
   systemd-run --on-active=30min --unit=b2-end /bin/sh -c \
     'systemctl stop anyway-ntpd; systemctl start KEEPER'
   ```
4. **Ten minutes first, then a stop.** Start it (this stops KEEPER, by
   `Conflicts=`) and log:
   ```
   systemctl start anyway-ntpd
   nohup sh -c 'while sleep 10; do date -u "+== %s"; phc_ctl eth0 cmp
     timedatectl show -p NTPSynchronized; anyway-ntpd tracking
     done' > b2.log 2>&1 &
   grep -E '^==|summary|NTPSync' b2.log | tail   # the state, with its error
   ```
   - `NTPSynchronized` is `no` at the start, and `yes` once the first
     state is there (under a minute).
   - `systemctl stop anyway-ntpd` after ten minutes. The journal says "the
     clock is left at N ppb"; `adjtimex --print` agrees (its frequency is
     N x 65.536) and the tick is 10000 still; `NTPSynchronized` is
     `no`.
   - The date is right, on the console too.

   Anything else: back out (step 8).
5. **The long run**: `systemctl stop b2-end.timer`, step 3 again with
   `26h`, and `systemctl start anyway-ntpd`. **Stop it at once** (step 8)
   if any of these is seen:
   - a step after the first, or a first step of more than a second;
   - from minute 15 on, more than 20 ms between the system and the card;
   - an error, at any time, larger than `max_error_s`;
   - a frequency beyond 100 ppm from the one recorded, from minute 15 on;
   - the daemon ending by itself.
6. **While attended**, from minute 30, each followed by five quiet
   minutes:
   - `systemctl restart anyway-ntpd`: no step;
   - `systemctl kill -s KILL anyway-ntpd`: back after 30 s, no step;
   - `systemctl start KEEPER`: systemd stops the daemon. Then start the
     daemon again: KEEPER stops;
   - a chronyd started by hand, outside any unit: within 60 s the daemon
     says so and stops, and is refused every 30 s until that chronyd is
     killed. Where chrony is not installed do not install it (its package
     removes systemd-timesyncd): `apt-get download chrony`, `dpkg -x` it
     into this directory, and run `usr/sbin/chronyd` from there with a
     configuration that names one server. **Then read the tick again**:
     chronyd changes it. It must be 10000, or `adjtimex --tick 10000`
     before the daemon goes on.
7. **After 24 hours it passes** with one step at most, at the start; the
   error measured never past `max_error_s`; the error against the card no
   worse than 5 ms in 99 % of the looks after the first hour (public
   servers; a LAN server: 1 ms); and none of step 5's.
8. **Back out**, at any time:
   ```
   systemctl stop b2-end.timer anyway-ntpd
   rm -r /etc/systemd/system/anyway-ntpd.service.d
   systemctl daemon-reload
   adjtimex --tick 10000 --frequency FREQUENCY   # from adjtimex.before
   systemctl start KEEPER
   timedatectl; date -u                          # and hwclock -r, with an RTC
   ```
   If the date is wrong and KEEPER does not put it right within a minute,
   set it by hand from another clock (`date -u -s`), then `hwclock -w`
   where there is an RTC. If the machine cannot be reached: a power
   cycle, and then, at the console, the date before anything else.

**The first ten minutes, run on a Raspberry Pi on 2026-12-22** (four
public servers, measured against three others). systemd-timesyncd had left
the clock 40 to 51 ms slow. It was under 1 ms after some four and a half
minutes, without a step (the first step is for more than 125 ms), and
within about 3 ms from then on. The tick stayed at 10000. At the stop the
journal said "the clock is left at -10797 ppb", `adjtimex` had -707620
(-10797 x 65.536), and `NTPSynchronized` went to `no`. The state was still
"locking: estimated error 4.8 ms, at most 52.2 ms": the estimate had
not stayed within 5 ms to the next poll yet.

### Time and trust in the client

- A leap second the kernel inserts or deletes is a step of the wall
  clock like any other. The server says LI 3, stratum 0, INIT from the
  leap until the next offer: at most until `serve`'s next pass, or, with
  the client steering, until its sources have answered a new burst. That
  is a gap in service, not a wrong time.
- Times are `CLOCK_BOOTTIME`. A step of the system clock by someone
  else, or a suspend, voids every sample, the state served and every
  grant; the sources start again with a burst and the servo may step
  again.
- A step of its own resets every source, reference clocks included
  (s11.2.3); answers on their way are dropped.
- When a poll goes by with nothing to steer by, the discipline counts
  it: holdover at the third.
- Steering the system clock, the state is offered again every 30 s for
  up to three polls after the last update, its dispersion grown at PHI,
  under the server's 90 s lease.
- `refclock` samples and `grant` carry the maker's reading of the
  clocks as offers do, count from it, and are refused when old, out of
  order or from before a step or suspend. A grant is at most 90 s.

`anyway-ntpd`:

- `[client]` and `[[refclock]]` in the settings file. The client steers
  a virtual clock. With `steer = "system"` (bench only for now) each
  update is offered to the server. Names are looked up on threads of their own.
- `discipline`: the update goes to Stream's `SysSync` with
  `SysConfig::ntp` as a reading of `Method::Ntp`; a step resets every
  source and the system (s11.2.3). A step to before the program was built is
  refused (RFC 8633 s5.2). The leap second is armed through
  `SystemClock::set_leap` when the system clock is steered.
- `anyway-clock-discipline` comes from Anyway Base at a pinned
  commit (`deny.toml` allows that one repository) until it is published.
- Control socket: `sources`, `tracking`, `refclock` (a sample: offset,
  stated error, leap), `grant` (seconds, 0 revokes). `offer` is refused
  while the client steers the system clock.

Proofs:

| What | Where | Result |
|---|---|---|
| Filter, selection, cluster, combine, source, pool, refclock rules | unit tests in `anyway-ntp` | pass |
| Four servers, the local clock 20 ms and 10 ppm off, free-running: the truth always inside the root distance | `anyway-ntp/tests/sim.rs` | pass; worst error after 10 min under 6 ms |
| A falseticker 50 ms off among four | same | after 300 s never a survivor: a falseticker to selection, and at 1024 s polls (root distances near 60 ms, so the intervals overlap) the cluster's outlier |
| A steady clock | same | every poll reaches 1024 s |
| A pool member says DENY | same | dropped, not taken back, replaced at the next resolution |
| A RATE kiss | same | that server at poll 13, the other unchanged |
| A 3 ms path asymmetry | same | the offset error stays inside the root distance |
| Closed loop, 4 LAN servers (100 µs, PDV 20 µs), Pi crystal model, 0.4 s off at start, 2 days, 3 seeds | `anyway-ntpd/tests/closed_loop.rs` | 1 step at start, none after; RMS 0.079 to 0.085 ms, peak under 0.4 ms; the root distance served covers the true error in every second; polls reach 1024 s |
| Closed loop, 4 internet servers (10 ms, 200 µs asymmetry, PDV 1 ms, 1 % lost) | same | 1 step; RMS 0.30 to 0.36 ms, peak under 1.2 ms; never understated |
| Two loopback servers, a client steering a virtual clock 0.3 s off | `anyway-ntpd/tests/client.rs` | one step of -0.3 s (within 5 ms), stratum 2, both sources reachable; nothing offered |
| Network namespaces and `tc netem`, real sockets, 16 s polls, a virtual clock 0.3 s off and 10 ppm fast (`tests/netns.rs`, CI job "NTP client over impaired paths") | | in every case one step, and the root distance covers the true error at every look |
| - 10 ms ± 2 ms and 10 % lost, each way | 2 to 5 min after the start | peak 12 ms, still settling (simulation: 0.6 ms RMS or better after 20 min) |
| - 2 ms there, 8 ms back | same | -3.0 ms, half the difference, as no NTP client can see |
| - one of four 100 ms ahead | same | cast off; peak 1.5 ms |
| - one server gone, then all, then back | same | unreachable after eight polls; holdover at the third poll with nobody; followed again with no step |
| - the only server restarts, first not synchronised (INIT) | same | nothing taken from it meanwhile; holdover; followed again with no step |
| The first hour, from the sixth minute, on every path, a crystal 15 or 100 ppm off | same | never understated; RMS under 0.2 ms on the LAN, 1 on the internet path, 3 on a public pool |
| Closed loop, 4 public pool servers (12 ms, PDV 5 ms each way, 1 % lost), polls to 256 s | same | RMS 0.53 to 0.60 ms; never understated |
| A gated reference clock fed over the control socket | same | no update before the grant, stratum 1 GNSS after, none after revoking |

Not done yet, and why:
- Drift saved across restarts, systemd notify and watchdog: phase 5.

## Owner questions (phase 3 and 4)

1. RFC 8633 s5.2 asks implementers not to put INIT in the reference ID
   when the daemon starts, so an attacker cannot tell it restarted. The
   owner chose LI 3, stratum 0, INIT (answer 4). (a) keep INIT; (b) send
   LI 3, stratum 0 with a reference ID of zeros (still a valid
   unsynchronised answer); (c) send nothing until synchronised.
   Recommended: (a) for now. Clock's status and the tests read INIT, and
   an appliance restarting is not secret on a LAN.
2. (Answered: in the daemon itself; see "Reference clocks read here".)
3. Publishing `anyway-clock-discipline` so the git pin can go:
   (a) with the next Stream release; (b) now as a beta; (c) keep the pin
   until 1.0. Recommended: (a).
4. The default maxpoll: (a) keep 10 (1024 s, chrony's default) until
   the bench runs compare; (b) 8 (256 s) on LAN servers by default.
   Recommended: (a).

## Standards

Clauses cited, no text copied.

| RFC | What we use | Phase |
|---|---|---|
| 5905 | s6 formats and eras; s7.2 parameters; s7.3 header, Figures 8 to 12; s7.4 kiss codes, Figure 13; s8 on-wire; s9.1 and 9.2 peer process, Figure 20 dispatch, Figure 21, Figure 22 checks; s14 Figure 31 (the answer) | 1 |
| 5905 | s7.3 reference IDs (IPv6 by MD5); s10 clock filter; s11.1 system variables; s11.2.1 selection; s11.2.2 cluster; s11.2.3 combine, PANICT, STEPT, Figure 25; s13 poll | 3 |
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

## Owner answers (2026-12-22)

1. The shared system-clock discipline: (a) a new crate in Stream,
   `anyway-clock-discipline`, in a Stream PR of its own.
2. `anyway-ntp`: (a) stays here, published later with the owner's OK.
3. Holdover (class 7): (b) stratum 1 with root dispersion grown honestly
   from the drift budget, never understating the error; upstream once
   the budget is spent.
4. No usable source: (a) LI 3, stratum 0, INIT.
5. NTS: (a) after chrony is gone (phase 6).
6. chronyd as a black-box reference: (a) on the bench Pis only, run by
   the project manager, never on the development machine.
