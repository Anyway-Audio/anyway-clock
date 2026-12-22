# anyway-ntpd

Anyway's NTP server, phase 2 of `docs/design/ntp-daemon.md`: answers the
allowed networks within a rate limit, stamps requests in the kernel, and
serves the state its maker offers over a local control socket (an offer
is a lease: not renewed, it runs out and the server says it is not
synchronised). It steers no clock yet, and nothing installs it yet:
chrony still serves NTP on Anyway Clock.

Part of [Anyway Clock](https://github.com/Anyway-Audio/anyway-clock).
AGPL-3.0-or-later.
