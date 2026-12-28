# Metrics

`anyway-clock serve --metrics <address>:<port>` serves Prometheus text
(format 0.0.4) at `http://<address>:<port>/metrics`. **Off unless asked
for.** Each pass (every second) renders the text once; a scrape reads the
latest. No library on either side.

## Who may read them

The rules of Anyway Route's metrics listener:

- **Peers:** loopback, link-local to link-local, and peers in an interface
  prefix that also holds the address the connection came in on. Others are
  closed unanswered.
- **Host:** a private (RFC 1918, RFC 6598 shared, IPv6 unique-local),
  link-local or loopback address, a `.local` name or `localhost`, else
  403 (against DNS rebinding).
- **No browser pages:** a request with an `Origin` is 403.
- **Read-only:** `GET` and `HEAD` of `/metrics` only (405, 404).
- **Bounded:** one request per connection, head at most 4 KiB within 5 s,
  at most 4 connections at once.

## Labels and privacy

Labels are fixed sets only. No clock identity by default (it is often made
from a network card's hardware address). `--metrics-identities` adds
`anyway_clock_leader_info{leader}`. A value not known is left out, never
written as 0.

## The metrics

All gauges unless marked counter.

### Program

| Metric | Meaning |
|---|---|
| `anyway_clock_info{version}` | Always 1 |
| `anyway_clock_uptime_seconds` | Since start, monotonic |
| `anyway_clock_start_time_seconds` | Start, Unix seconds |
| `anyway_clock_domain` | The domain in the settings |
| `anyway_clock_source_up{source}` | 1 when read on the last pass: `ptp4l`, `chrony`, `gpsd`, `ts2phc_journal` (timehat) |
| `anyway_clock_healthy` | 1 when no check fails (`status` would exit 0 or 1) |

### PTP, as ptp4l announces

| Metric | Meaning |
|---|---|
| `anyway_clock_port_state{state}` | 1 for the port state now |
| `anyway_clock_leading` | 1 when this clock is the grandmaster |
| `anyway_clock_priority1`, `_priority2` | In force now |
| `anyway_clock_clock_class`, `_clock_accuracy`, `_offset_scaled_log_variance` | Announced now |
| `anyway_clock_leader_priority1`, `_leader_clock_class`, `_leader_clock_accuracy`, `_leader_offset_scaled_log_variance` | The leader followed; only when following |
| `anyway_clock_offset_seconds` | This clock less the leader's; only when following |

### Honest quality

| Metric | Meaning |
|---|---|
| `anyway_clock_quality_state{state}` | 1 for `locked`, `holdover`, `degraded` (out of holdover specification), `doubted` (a GNSS sanity alarm holds) or `free_running` |
| `anyway_clock_honest_clock_class`, `_honest_clock_accuracy`, `_honest_offset_scaled_log_variance` | What the clock can show |
| `anyway_clock_quality_honest` | 1 when announced equals honest |
| `anyway_clock_holdover_seconds` | Since the last believed GNSS lock; only in holdover, degraded or doubted |

### GNSS and the system clock

| Metric | Meaning |
|---|---|
| `anyway_clock_gnss_locked` | ts2phc locked within the lock limit (timehat; left out when the journal cannot be read) |
| `anyway_clock_gnss_offset_seconds` | ts2phc's last offset: card clock less pulse |
| `anyway_clock_gnss_seconds_used`, `_gnss_seconds_counted` | Seconds of the last minute in which ts2phc used a pulse, and out of how many (60, or fewer just after its first sample); left out when the journal shows none |
| `anyway_clock_gnss_fix_mode`, `_gnss_satellites_used` | From gpsd, when it has a receiver |
| `anyway_clock_gnss_sanity_alarm{check}` | 1 while the `position`, `satellites` or `ntp` alarm holds (class 6 withheld); timehat |
| `anyway_clock_gnss_sanity_checked{check}` | 1 when that check could run on the last pass |
| `anyway_clock_gnss_position_error_meters` | The fix's distance from `[gnss.survey]`, when measured |
| `anyway_clock_gnss_ntp_offset_seconds` | NTP time less GNSS time (chrony's median NTP source less its PHC reference clock), when measured |
| `anyway_clock_system_clock_synchronised` | chrony synchronised |
| `anyway_clock_system_clock_offset_seconds`, `_rms_offset_seconds`, `_stratum` | chrony, when synchronised |

### Role

| Metric | Meaning |
|---|---|
| `anyway_clock_role{role}` | 1 for the role kept: `auto`, `primary`, `backup` |
| `anyway_clock_role_applied` | 1 when nothing is left to do: priority1 is the role's, or 0 set by a person (left alone) |
| `anyway_clock_priority1_changes_total` | counter: priority1 changes made |
| `anyway_clock_set_failures_total` | counter: pmc SETs that failed |
| `anyway_clock_failsafe_withheld` | 1 while the quality is withheld (class 248 announced) because the fail-safe guard is missing or cannot be asked |
| `anyway_clock_sm_tlv_sent_total`, `_sm_tlv_failures_total` | counters: ST 2059-2 SM TLV messages sent and not sent; only with `timing = "st2059-2"` and `[st2059] sm_tlv = true` (off by default) |

## Alerts worth writing

- `anyway_clock_healthy == 0` for 1 min.
- `anyway_clock_quality_honest == 0` for 5 min: announcing other than it
  can show (with `--apply-quality` this should not last).
- `anyway_clock_gnss_seconds_counted - anyway_clock_gnss_seconds_used > 2`
  for 5 min: ts2phc loses seconds (`status` says why and what to do).
- `anyway_clock_quality_state{state="free_running"} == 1` on a timehat.
- `max(anyway_clock_gnss_sanity_alarm) == 1`: GNSS doubted (spoofing or
  jamming signs); the clock has stepped down from class 6.
- `anyway_clock_role_applied == 0` for 10 min: a pin waiting on a lock.
