# anyway-ntp

NTPv4 for Anyway, written from the RFCs alone: the packet codec (RFC 5905
with RFC 7822 extension fields), the on-wire calculations, a client
exchange and the stateless server answer. The base of Anyway's own NTP
daemon, which is to replace chrony in Anyway Clock and to give the desktop
and phone engines one NTP client; see `docs/design/ntp-daemon.md`.

Clean room: no code of chrony, ntpd or ntpd-rs was read or used.

Part of [Anyway Clock](https://github.com/Anyway-Audio/anyway-clock).
AGPL-3.0-or-later.
