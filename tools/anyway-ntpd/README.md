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

Nothing installs it yet: chrony still does the clock work on Anyway
Clock.

Part of [Anyway Clock](https://github.com/Anyway-Audio/anyway-clock).
AGPL-3.0-or-later.
