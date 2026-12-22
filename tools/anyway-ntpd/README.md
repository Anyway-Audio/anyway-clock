# anyway-ntpd

Anyway's NTP daemon (`docs/design/ntp-daemon.md`).

- Server (phase 2): answers the allowed networks within a rate limit,
  stamps requests in the kernel, and serves the state it is offered over
  a local control socket. An offer is a lease: if it is not renewed it
  runs out and the server says it is not synchronised.
- Client (phases 3 and 4, `[client]`): servers, pools and reference
  clocks; RFC 5905's filter, selection, cluster and combine; the clock
  steered through Anyway Base's shared discipline
  (`anyway-clock-discipline`). It steers a virtual clock;
  `steer = "system"` is for the bench only for now.

Keep `tzdata` up to date: it brings the leap-second table. Without a
valid one a card's clock on TAI gives no time. The log and `tracking`
(`leap_table_warning`) say so from 60 days before it expires.

Nothing installs it yet: chrony still does the clock work on Anyway
Clock.

Part of [Anyway Clock](https://github.com/Anyway-Audio/anyway-clock).
AGPL-3.0-or-later.
