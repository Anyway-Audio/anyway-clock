# Test fixtures

What each file is, and where it came from. No address, host name or clock
identity here is a real machine's: identities are synthetic
(`0a0000.fffe.00000N`; `001dc1.fffe.000003` stands for a third-party
leader), addresses are documentation ranges (RFC 5737).

| File | Source |
|---|---|
| `pmc-leading.txt` | Captured: `pmc -u -b 0` GETs against linuxptp 4.4 `ptp4l`, run in a private user and network namespace over a veth pair, software timestamps, domain 110. Identities scrubbed. |
| `pmc-uncalibrated.txt` | Captured as above, from the second `ptp4l` (priority1 250) following the first; it stayed UNCALIBRATED (a user namespace cannot steer the system clock). Identities scrubbed. |
| GRANDMASTER_SETTINGS_NP in `pmc-leading.txt`, `pmc-leading-gnss.txt` | The last block of each. `pmc-leading.txt`: captured, `GET GRANDMASTER_SETTINGS_NP` on the read-only socket of a just-started linuxptp 4.4 `ptp4l` (loopback, software stamps, domain 110, private namespace), identity replaced. `pmc-leading-gnss.txt`: synthetic, the same edited to class 6. The other pmc files have no such block: a ptp4l that does not answer it. |
| `pmc-set-priority1.txt` | Captured: `SET PRIORITY1 1` on the read-write socket. |
| `pmc-set-grandmaster.txt` | Captured: `SET GRANDMASTER_SETTINGS_NP` (class 6, accuracy 0x21, variance 0x3bfa) on the read-write socket, ptp4l running the rendered `timehat/ptp4l.conf` on loopback with software stamps. The identity is loopback's all-zero one. |
| `pmc-set-refused.txt` | Captured: the same SET on the read-only socket (`uds_ro_address`). |
| `pmc-no-answer.txt` | Captured: pmc pointed at a socket nobody serves. pmc exits 0 and prints only what it sent. |
| `pmc-following.txt` | Synthetic, edited from `pmc-uncalibrated.txt`: port TIME_RECEIVER, a priority1-249 leader, offset 42 ns, domain 0. |
| `pmc-leading-gnss.txt` | Synthetic, edited from `pmc-leading.txt`: clockClass 6, accuracy 0x21, domain 0. |
| `chronyc-tracking.csv` | Captured: `chronyc -c tracking` (chrony 4.6.1) on a Raspberry Pi syncing from NTP; the server address replaced with a documentation one. |
| `chronyc-tracking-phc.csv` | Synthetic, in the same format: chrony locked to a PHC reference clock. |
| `chronyc-tracking-unsynced.csv` | Synthetic: chrony with no source selected. |
| `chronyc-sources.csv` | Captured (`chronyc -c sources`), addresses replaced; the last line, a PHC reference clock, is synthetic. |
| `chronyc-serverstats.csv` | Synthetic, in the field order of chrony 4.9's `chronyc -c serverstats` (read from its client.c; root only, so not captured here): NTP received, NTP dropped, then the command and NTS counters. |
| `chronyc-clients.csv` | Synthetic, in the field order of chrony 4.9's `chronyc -c -n clients` (client.c): address, NTP hits, drops, interval, timeout interval, seconds since the last NTP request (4294967295: never), then the command columns. The intervals' "-" form is a guess; they are not read. |
| `gpsd-no-device.jsonl` | Captured: `gpspipe -w` from gpsd 3.25 with no receiver attached. |
| `gpsd-3d-fix.jsonl`, `gpsd-no-fix.jsonl` | Synthetic, in gpsd's JSON protocol (proto 3.15): a 3D fix with a SKY count and a made-up position (open sea, 0.5 N 30.25 W), and no fix with a satellite list. |
| `ts2phc-journal.txt`, `ts2phc-journal-unlocked.txt` | Synthetic: `journalctl -o short-monotonic` lines (seconds since boot; the form checked against journalctl 262 on a desktop) (host "clock") carrying the message format of linuxptp 4.4's `ts2phc` (`%s offset %10ld s%d freq %+7.0f`, read from the binary's strings). Not yet captured on a TimeHAT. |
| `ts2phc-journal-late-rmc.txt` | Captured: 820 s of linuxptp 4.2's `ts2phc` on a Raspberry Pi 5 with a TimeHAT (patched igc, NEO-M9N at 38400 baud) and `ts2phc.pulsewidth 100000000`. Only the servo lines; the stamps shifted by a constant, host and process number replaced, the card renamed `/dev/ptp1`. The receiver's time message came 46 to 57 ms after the pulse, so ts2phc dropped up to 40 % of the seconds of a minute without a word. |
