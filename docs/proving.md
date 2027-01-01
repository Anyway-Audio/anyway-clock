# Proving a grandmaster

Six steps before a clock built with this repository leads a network that
people rely on. Run them on a **proving domain**: a PTP domain number that
no device on your network uses (any of 1 to 127 that you have checked is
free). Move it to the domain your followers use only after all six have
passed and been recorded, and only when whoever runs the network agrees.

Run every check as root (`sudo`): ts2phc's journal and ptp4l's read-write
socket need it. Record the results in the table at the end.

The steps are written for the timehat profile. On plain-pi, skip the GNSS
parts of steps 1 to 3: there is no pulse, and the clock stays honestly at
class 248.

## Step 1: GNSS lock and pulse present

1. `sudo ./provision/04-nic-check.sh` passes: patched igc, `ethtool -T`
   shows hardware-transmit, hardware-receive and hardware-raw-clock, a PTP
   hardware clock, and the GNSS serial port.
2. The antenna sees the sky. Wait for the receiver's first fix (a cold
   start can take minutes).
3. `sudo journalctl -u anyway-ts2phc -f` shows one `offset ... s0/s1/s2`
   line a second. Lines present: the pulse arrives. No lines, or
   "Operation not supported": the driver or the pin (fix it before going
   on).
4. ts2phc sets the card's pin to external timestamp input itself
   (`ts2phc.pin_index`; the TimeHAT project's own test runs ts2phc the same
   way). No NMEA, or only garbage: check the receiver's speed
   (`gnss.baud`). With glibc 2.42 or later ts2phc cannot set a serial
   port's speed (the TimeHAT project's NixOS notes; Debian 13 has 2.41).
5. `sudo anyway-clock status`: `Honest    locked to GNSS`.
6. `status` says `PASS  gnss seconds  ts2phc used 60 of the last 60
   seconds` (59 now and then is the moment of counting). Fewer: ts2phc
   drops a pulse, without a word, when the receiver's time message comes
   later than half of `gnss.pulse_width_ns` after it.
   - Patched igc (rising edges only): 500000000, the default. The
     receiver's real pulse width does not matter.
   - Stock igc (both edges, UNVERIFIED here): the setting must be the
     receiver's real pulse width, or the falling edge can be taken for a
     second, which shows as offsets of the pulse's width or flapping. A
     100 ms pulse then leaves the message 50 ms. For more, make the
     receiver's pulse longer (u-blox: `CFG-TP-LEN_TP1`), and the setting
     with it, or raise the receiver's speed (`gnss.baud`, both ends).

Pass: locked for 30 minutes, no `s0`/`s1` after the first minute.

## Step 2: the card's clock within N ns of the pulse

Target **N = 100 ns peak** after a 10 minute warm-up, from ts2phc's servo
offset over at least an hour. Record the RMS as well. 100 ns is a starting
target, not a measured figure for the i226: if the real spread is much
better or worse, change N in your record and say why. Do not loosen N just
to pass.

```sh
sudo journalctl -u anyway-ts2phc --since -1h --no-pager -o cat \
  | sed -n 's/.*offset[[:space:]]*\(-\{0,1\}[0-9]*\)[[:space:]]*s2.*/\1/p' \
  | awk '{a=($1<0?-$1:$1); if(a>m)m=a; s+=$1*$1; n++}
         END{printf "n=%d max=%d ns rms=%.1f ns\n", n, m, sqrt(s/n)}'
```

This is the card against the pulse only. Error against UTC adds the
antenna cable and the receiver: set `gnss.correction_ns` (about 5 ns a
metre of cable) and state the receiver's figure as
`gnss.receiver_accuracy_ns`; until then the clock announces an unknown
accuracy (0xFE) even when locked, which is the truth. Checking absolute
error needs a second reference (a counter on the card's pulse output, or a
known-good grandmaster compared on a follower); without one, say so in the
record and state precision only.

Pass: peak at most N and no excursion above N after warm-up; with
`anyway-clock serve --apply-quality` running, ptp4l announces class 6
within a minute of the lock (`anyway-clock status`, the `Announces` line).

## Step 3: 24 hours as grandmaster on the proving domain

Leave it untouched for 24 hours. The recorder logs one line every 10 s:

```sh
sudo journalctl -t anyway-clock-record --since -24h --no-pager -o cat > /tmp/record.txt
wc -l < /tmp/record.txt                         # about 8640
grep -vc '^rc=0 ' /tmp/record.txt               # lines that were not a pass
grep -c 'port leader, leading' /tmp/record.txt  # every line
systemctl show -p NRestarts anyway-ts2phc anyway-ptp4l anyway-clock
```

Pass, over the 24 hours: every line leading and `rc=0` (or each exception
explained, such as a deliberate antenna test); no ts2phc `s0`/`s1` after
warm-up; no service restarts.

Also pull the antenna lead once, for 30 s, early in the run: the honest
state goes locked, then holdover (class 7, while the drift budget is
within 521 ns and `gnss.holdover_s`; for at most 10 s when no holdover
drift is stated), then 187, then locked again once the lock has stood for
two minutes. NTP's stratum 1 ends and returns with class 6.

## Step 4: a follower measures offset and jitter

One machine on the LAN follows the clock **on the proving domain**: a Linux
machine with a hardware-timestamping card running linuxptp as a client,
with the same domain, UDPv4, E2E and the same message rates as clock.toml's
`timing`. Record at least an hour of its offset from the leader and path
delay, and the switch path between them (a switch that is not PTP-aware
adds jitter).

Pass (starting thresholds, set from the first measurement): follower
offset RMS under 1 us and peak under 5 us on a quiet LAN, no multi-second
excursions. Check what the real followers need: AES67 and ST 2059-2 devices
are often far more tolerant than this.

## Step 5: the best-clock choice against the clocks already there

Analysis, plus a trial on the proving domain. Nothing here touches the
production domain.

**What the best-clock choice compares** (IEEE 1588-2019 9.3.4, Figure 34),
lower wins, in order: priority1, clockClass, clockAccuracy,
offsetScaledLogVariance, priority2, clockIdentity. priority1 comes first.

**What this clock announces.**

- **priority1 128 for a TCXO or OCXO appliance, locked or not.** With or
  without GNSS it is a better clock than a device on a plain crystal, so it
  outranks devices that announce 249 or 250 (many AVIO-class devices
  announce 249). Losing the lock does not hand the lead back to them, and
  there is no lock-dependent priority. A plain-crystal Pi takes 250.
  `anyway-clock pin primary|backup` forces 1 or 2, taken only once locked.
- **The quality is the truth:** class 6 while locked and no GNSS sanity
  alarm holds, 7 in holdover within its specification, 187 out of it
  after a lock, 248 when never locked; the accuracy and variance only from figures stated in
  clock.toml, else unknown (0xFE, 0xFFFF). It starts at 248 and is raised
  only when `serve --apply-quality` sees the lock.

**What happens when it joins the production domain.**

- If it compares better than the current grandmaster, that clock hears a
  better Announce and stops leading, and every follower moves to this one.
  If the two disagree in time, followers step or slew by the difference,
  and media equipment may glitch. So first measure the difference between
  the current grandmaster and this clock from a follower, and record it.
- If it compares worse, it stays quiet: with `free_running 1` ptp4l follows
  the better clock in the protocol but never steers the card's clock,
  which ts2phc keeps on GNSS. Confirm this on the proving domain with a
  second, better leader (UNVERIFIED until done).
- If it stops altogether, followers time out after `announceReceiptTimeout`
  Announce intervals (3 s with the media timing) and choose the next best
  clock.

**Before the move:** read the current grandmaster's priority1, priority2,
class and accuracy (`pmc` from a follower, or its own interface). If its
priority1 is below 128 it keeps the lead; changing that is a decision for
whoever runs the network, not for this clock. Announce, Sync and Delay_Req
rates must match within a domain (AES-R16-2021 4.8.2, 4.8.3); a mismatch is
the likeliest cause of follower trouble. With `timing = "st2059-2"` and
`[st2059] sm_tlv = true` (off by default), `anyway-clock serve` sends the
SMPTE synchronisation metadata TLV beside ptp4l, from an ephemeral UDP
port (whether followers check it is UNVERIFIED); otherwise nothing sends
it: note any follower that
needs it. A linuxptp follower answers each one with a multicast error
message (measured on linuxptp 4.4 in a namespace, not on the bench).

Pass: the analysis is filled in with the real values, the trial confirms
the behaviour above, and the measured time difference is recorded.

## Step 6: network PTP management is refused

Two layers keep a stranger from changing this clock's priority1 over the
network (SMPTE ER 1009 5.14): the firewall drops PTP management from hosts
not in `PTP_MANAGERS`, and linuxptp is believed to refuse a SET that
arrives over the network rather than on its read-write local socket.
**The second is UNVERIFIED for the TimeHAT's linuxptp version.** On
linuxptp 4.4 in a private network namespace (Fedora, software stamps,
12-20) a forwarded network `SET PRIORITY1` drew MANAGEMENT_ERROR_STATUS
and priority1 did not change, while a network GET was answered: that is
another build on other hardware, and does not settle this check.

Needs a second Linux host B on the PTP network running ptp4l on the
**proving domain** D (never 0, never the production domain), and root on
both. `pmc -u -b 1` sends from B's own ptp4l over its local socket with
boundaryHops 1, so B's ptp4l forwards the message out of its port to
every clock in D. Add `-s` with B's `uds_address` when B's ptp4l does
not use pmc's default socket.

1. On the clock: `sudo ptp4l -v` (record the version), and
   `sudo systemctl stop anyway-clock` (`serve` would put priority1 back
   within a second and hide a change). Read priority1:
   `sudo pmc -u -b 0 -s /run/anyway-ptp4l/ptp4l -d D 'GET PRIORITY1'`.
2. **Firewall, B not listed.** On B:
   `sudo pmc -u -b 1 -d D 'SET PRIORITY1 99'`. B's own priority1 becomes
   99 (it answers for itself; so it did on linuxptp 4.4); set it back
   afterwards. On the clock:
   priority1 unchanged, and
   `sudo nft list counter inet anyway_clock ptp_management_dropped` has
   risen. Pass: no reply from the clock's identity on B, priority1
   unchanged.
3. **Firewall letting B through: ptp4l's own refusal.** Add B to
   `PTP_MANAGERS` and run `sudo ./provision/09-base-system.sh`. Repeat the
   SET from B. Record what B's pmc prints for the clock's identity
   (`RESPONSE MANAGEMENT PRIORITY1` with 99, or
   `MANAGEMENT_ERROR_STATUS`) and read priority1 on the clock again.
   Pass: priority1 unchanged and an error status, or no reply. If
   priority1 changed, ptp4l accepts network SETs on this version: record
   it, keep `PTP_MANAGERS` to hosts you trust, and report it.
4. From B, `sudo pmc -u -b 1 -d D 'GET PRIORITY1'`: with B listed the
   clock answers; with B not listed it does not.
5. Put things back: remove B from `PTP_MANAGERS` if it should not stay,
   run `09-base-system.sh`, set B's priority1 back, and
   `sudo systemctl start anyway-clock` (it sets the role's priority1
   again if anything changed it).

## Moving to the production domain

After steps 1 to 6 and the network owner's agreement:

1. Pick a quiet moment and tell whoever uses the network.
2. Set `domain` in clock.toml, commit it with the date and who agreed, and
   run `sudo ./provision/provision.sh`, then `sudo anyway-clock status`.
3. Watch one follower for 30 minutes. To go back, set the proving domain
   and run provisioning again.

## Record

| Step | Date | Result | Figures and notes |
| --- | --- | --- | --- |
| 1 GNSS lock, pulse | | | |
| 2 Card's clock (N = 100 ns) | | | max / rms |
| 3 24 h on the proving domain | | | restarts, exceptions |
| 4 LAN follower | | | offset rms / peak, path delay |
| 5 Best-clock analysis and trial | | | current grandmaster's values, time difference |
| 6 Network management refused | | | linuxptp version; counter; reply seen in step 3 |
| Agreement to move | | | who, when |
