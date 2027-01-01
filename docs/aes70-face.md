# The clock on the routing page (AES70)

`anyway-clock-aes70` puts this clock on Anyway Route's routing page, under
**Clocks**, by itself: its name, what it does, its class and accuracy as
ptp4l announces them, and its role (primary, backup or automatic), which
can be set from there.

It is **off** unless `clock.toml` says otherwise:

```toml
[aes70]
enabled = true
# name = "Roof clock"   # default: the host name
# read_only = true      # show the clock, take no role from the network
```

Then run provisioning again (`sudo ./provision/provision.sh`). That installs
and starts the program and opens its ports; ptp4l, ts2phc and `serve` are
not restarted. With `enabled = false` the next run takes it all away; the
role kept stays.

Any AES70 controller can use it, not only Anyway Route.

## Shape

A program and a unit of its own, so that a clock without it has no AES70
code running and a fault in it cannot reach the clock. It runs the device
core of Anyway Control (the crates on crates.io). In use it took 5.7 MB of
memory (release build, x86-64); the unit caps it at 64 MB.

| Part | What it does | Runs as |
|---|---|---|
| `anyway-clock-aes70.service` | reads ptp4l's read-only socket once a second; serves AES70 on TCP 65000 (OCP.1) and 65001 (WebSocket); announces both by DNS-SD | `anyway-clock-aes70`, no capability |
| `anyway-clock-role.socket` | the one thing that program may ask for: a role to keep | root's, open to the group `anyway-clock-aes70` |
| `anyway-clock-role@.service` | `anyway-clock pin --request`: writes the role to `/var/lib/anyway-clock/role`, answers, ends | `anyway-clock`, no network, no way to ptp4l |
| `anyway-clock.service` (`serve`, as before) | applies the role kept | `anyway-clock` |

The program is not in the group `anyway-clock`, which ptp4l's read-write
socket is open to. So it can announce nothing, and change nothing but the
role.

## What it reports

The surface is the one the engines have (AnywayDevice, `GetClock` and the
`Clock` property; Anyway Route's docs/aes70.md). No class or method is new.

| Field | From |
|---|---|
| Domain | DEFAULT_DATA_SET domainNumber |
| Role | 1 leading, when it is its own grandmaster and its port serves; 2 following; 3 alone, otherwise; 0 when ptp4l does not answer |
| Locked | following within the limit, or leading; not while the port is UNCALIBRATED |
| Leader identity, priority1, class, accuracy, variance | PARENT_DATA_SET |
| Own identity and dataset | DEFAULT_DATA_SET: what is announced, never better |
| Offset | TIME_STATUS_NP, while following |
| Jitter, steadiness | unknown: neither is measured |
| Timestamping | hardware, the only kind `anyway-clock config` writes |
| Settings | the role kept: priority1 1, 2, or 250 for automatic, as the engines say it. The own dataset has the value in force (128 or 250) |

GNSS shows as class 6 with its accuracy, and in the clock's history as
"locked to a primary reference (GNSS)". AES70 has no field here for the
source's name.

## Setting the role

`SetClockSettings(domain, priority1, priority2, neverLead)`:

| priority1 | Role kept |
|---|---|
| 1 | primary |
| 2 | backup |
| 250 | automatic |

Anything else is refused with ParameterOutOfRange: another priority1,
another domain, `neverLead`, and a priority2 other than the one in
`clock.toml` (there is no way to change that on a running clock).

The role is on the disk before the answer goes out, so it stands over a
restart. It is the same file `anyway-clock pin` writes, applied by the same
rule (docs/proving.md): a higher rank only once the clock is locked, a lower
one at once. ptp4l is never restarted or stepped for it. What a change of
grandmaster does to the devices that follow is the same as with
`anyway-clock pin`.

## Who can reach it

As with the engines there is no login: any machine of the clock's own
subnets can set the role. `read_only = true` refuses all of it. Each change
is in the journal and in the device's history with the address it came from,
and more than 5 in 5 seconds are refused.

- **The program** takes connections from the subnets this machine has an
  address in, over IPv4, and from no others. A web page may open the
  WebSocket only from a local address.
- **The firewall** (provision/files/nftables.conf) opens TCP 65000 and 65001
  to private and link-local IPv4 addresses, only while `enabled = true`. On
  a LAN with public addresses add a rule by hand.

## What Anyway Route needs

Route's pages up to 0.1.0-beta.15 find the clock, list it and show its role,
but offer the role selector only on devices with an audio engine
(`clock_settable` in crates/anyway-route-core/src/view/clocks.rs asks for
`has_engine`). Until that changes, set the role with `anyway-clock pin`, or
pin an engine from the page: the page sets the clock that was primary back
to automatic.

## Not there yet

- Name and location cannot be changed over AES70: `name` is in `clock.toml`.
- IPv6, and AES70 over TLS.

## Tests

`cargo test -p anyway-clock-aes70` (against a stand-in for `pmc`),
scripts/test-units.sh part P (the real units and ptp4l in a container),
scripts/test-firewall.sh, and scripts/test-aes70-route.sh: the real
`anyway-route` and its page's own code against the real ptp4l, in network
namespaces.
