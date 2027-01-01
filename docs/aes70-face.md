# Next step: an AES70 face

Design note. Not built.

## Goal

The appliance shows on Anyway Route's routing page under **Clocks**, with
its rank, its true quality and a role selector, like an engine. Today the
page lists it only as a clock "Anyway cannot set", with the hint to edit
`priority1` by hand.

## Shape

A small program, or a `serve` option, that runs Anyway Control's device
core (`anyway-control-face`) on top of `anyway-clock-core`:

- **Discovery:** the device core's DNS-SD record, as the engines announce,
  so the page finds it.
- **Object:** the device core's AnywayDevice clock surface, as Anyway Route
  documents it (docs/aes70.md, AnywayDevice, "A clock state", "A device
  clock"):
  - `GetClock()`, and the `Clock` property's change events;
  - `SetClockSettings(domain, priority1, priority2, neverLead)`.
- **No new AES70 class or method.** The page needs nothing new.

## GetClock from what anyway-clock already reads

| Field | From |
|---|---|
| Domain | DEFAULT_DATA_SET domainNumber |
| Role | 1 leading when PARENT_DATA_SET grandmasterIdentity is its own; 2 following when the port is TIME_RECEIVER; 3 alone otherwise while ptp4l answers; 0 when it does not |
| Locked | `pin::lock` (GNSS, or following within the limit, or leading) |
| Leader identity, priority1, class, accuracy, variance | PARENT_DATA_SET, identity written as eight bytes joined by `-` |
| Own identity and dataset | DEFAULT_DATA_SET |
| Offset | the TIME_STATUS_NP offset, while following |
| Jitter | unknown (bit clear) |
| Steadiness | the computed offsetScaledLogVariance, when the oscillator is stated |
| Timestamping | 2, hardware |
| Settings: Priority1, Priority2, NeverLead | the kept role's priority1, priority2, false |

## SetClockSettings to a role

| priority1 asked | Role kept |
|---|---|
| 1 | primary |
| 2 | backup |
| 250 | auto (the appliance then announces its own automatic value, 128) |
| anything else | ParameterOutOfRange |

domain must be the appliance's, neverLead false; priority2 is taken as
asked. The role goes to the role file and `serve` applies it by the same
retake-once-locked rule. The engines' event log kind 7, "clock role set",
is worth matching.

## Open questions, for the owner

1. **Automatic shows as 128, not 250.** Engines report 250 when
   automatic; the appliance's automatic is 128. Does the page read "not 1
   or 2" as automatic? If it reads only 250, the face reports 250 in the
   settings and 128 in the own dataset, as engines already do while a
   role is pending.
2. **Trust.** Like the engines, the face has no login: anyone on the
   network could pin the grandmaster. Same rule as the engines (a trusted
   network), or a switch to make the face read-only?
3. **One program or two.** `serve` with the face inside keeps one process;
   a separate program keeps the AES70 dependency out of a metrics-only
   install.
