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

Before it steers the system clock it refuses to start beside another
program that does. If it names a chronyd that you have stopped, look for
one in a container: where the host has an AppArmor profile for
`/usr/sbin/chronyd` (Ubuntu with chrony), a chronyd inside a container can
outlive `systemctl stop` there, and goes on steering the clock.

Keep `tzdata` up to date: it brings the leap-second table. Without a
valid one a card's clock on TAI gives no time. The log and `tracking`
(`leap_table_warning`) say so from 60 days before it expires.

What the error it states does not cover: a card or receiver that drifts
while no server answers. A drift it had seen before goes on counting, a
new or slow one does not. In simulation a card drifting by 2 ppm, its
servers silent from soon after, was up to 58 ms further off than stated
after 11 hours. So keep two servers in reach beside a card whose own
clock nothing disciplines; with no servers at all the card is trusted for
what its `error_s` says.

Nothing installs it yet: chrony still does the clock work on Anyway
Clock.

Part of [Anyway Clock](https://github.com/Anyway-Audio/anyway-clock).
AGPL-3.0-or-later.
