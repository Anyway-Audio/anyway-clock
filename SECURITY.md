# Security policy

## Reporting a vulnerability

Report it privately, through GitHub's private vulnerability reporting: the
**Report a vulnerability** button on this repository's **Security** tab
(https://github.com/Anyway-Audio/anyway-clock/security/advisories/new).
Please do not open a public issue, pull request or discussion for it. If
the button is missing, open a public issue that says only that you have
something to report privately, with no detail.

Say what you found, the version or commit, how to reproduce it, and what it
lets an attacker do. Remove your own network's addresses and host names
first.

## In scope

- The metrics listener (`anyway-clock serve --metrics`): a panic, a hang,
  unbounded memory or CPU, a request answered that its rules refuse (peer,
  Host, Origin, method, path), or anything it lets a peer change.
- A settings file whose values end up as something other than the intended
  line in a rendered config, or in a pmc command (an injection).
- The role file or the last-lock file making the program do more than set
  priority1 or the announced quality.

Out of scope: PTP itself. IEEE 1588 has no authentication in the profiles
used here, so anyone on the network can announce a better clock, or send
management messages to ptp4l if its port allows them. Run a grandmaster
only on a network you trust. ptp4l, ts2phc, chrony and gpsd are their own
projects: report their bugs to them.

## Supported versions

Anyway Clock is beta (`0.1.0-beta.2`), its two crates on crates.io too.
Fixes go to `main` and the next release; there are no backports.

## What to expect

Reports are read. This is a small volunteer project with one maintainer,
with no guarantee of a response time. A fix is made in the advisory's
private fork and the advisory is published with it, crediting you unless
you ask not to be named.
