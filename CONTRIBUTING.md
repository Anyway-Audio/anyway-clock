# Contributing

Contributions are welcome: bug reports, fixes, tests against real hardware,
and new features.

For now, though, **outside code contributions (fixes, features) are on
hold** until the CLA is final: it is a draft, pending legal review. Issues,
discussions, bug reports and test results are welcome now. The rest of this
file describes how code contributions will work.

## Licence of contributions

This project is licensed under the GNU Affero General Public License,
version 3 or later (AGPL-3.0-or-later; [LICENSE](LICENSE)).

Two things go with every contribution:

1. **The Contributor Licence Agreement ([CLA.md](CLA.md)), once.** It lets
   the maintainer offer your contribution under the AGPL and, for the
   commercial licences ([COMMERCIAL.md](COMMERCIAL.md)), under other terms
   too, and it carries a patent licence. You keep the copyright in your
   work. To sign it, add a line to [CLA-SIGNATURES](CLA-SIGNATURES) in a
   commit of your first pull request, a commit you author yourself: your
   GitHub login, the CLA version (it is at the top of CLA.md) and the date,
   e.g. `octocat 0.1 2027-01-15`. You sign the text of that version as
   published on the main branch, identified by the SHA-256 that
   CLA-SIGNATURES records for it, not any text a pull request proposes.
   Author your commits with an email address linked to your GitHub account
   (the `users.noreply.github.com` address will do).

   CI's "CLA signatures" job is a reminder and a record, not proof of
   identity. A pull request opened by the maintainer or by Dependabot is
   exempt; in any other, it fails unless whoever opened it and the author
   of every commit are in CLA-SIGNATURES. GitHub names a commit's author
   from its email address, which anyone can set, so a maintainer confirms
   that a login added to CLA-SIGNATURES is that person's own, in a commit
   they authored, before merging.
2. **A `Signed-off-by` line on every commit** (the DCO, next section).

Every source file starts with the licence header, in the file's comment
style:

    SPDX-License-Identifier: AGPL-3.0-or-later
    Copyright (C) 2026 Chase Fiore

New files need it too (`scripts/check-licence-notice.sh` checks the first
ten lines). In a file you create, you may name yourself as the copyright
holder on the `Copyright` line, or add a line of your own beside it.

## Sign your commits off

Each commit must carry a `Signed-off-by` line (`git commit -s`). With it you
certify the Developer Certificate of Origin, version 1.1
(https://developercertificate.org/): that you wrote the change or otherwise
have the right to submit it under this project's licence. The DCO and the
CLA work together: the sign-off says where each change came from; the CLA
says what the project may do with it.

## Sources

Do not paste text from the standards, and describe behaviour in your own
words, saying where you learned it.

**The reference projects are for ideas only.** Anyway Clock credits two
projects as inspiration (see [NOTICE](NOTICE)): Jeff Geerling's
[Time Pi](https://github.com/geerlingguy/time-pi) (GPL-3.0) and the Time
Appliances Project's [TimeHAT](https://github.com/Time-Appliances-Project/TimeHAT)
(no single licence stated). Read them for concepts. **Copy no code,
configuration, template or text from either**, not even a line of a config
file: Time Pi's GPL-3.0 does not allow its text here under this project's
terms and the CLA, and TimeHAT states no licence at all. Write configs from
the manuals (ptp4l(8), ts2phc(8), pmc(8), chrony.conf(5), gpsd(8)) and say
which option description you followed. The same goes for any other
grandmaster project.

## Before you open a pull request

CI runs these on Linux; run them first:

    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace
    cargo doc --workspace --no-deps

Also run, when you change dependencies, scripts or text that names
addresses or hosts (CI runs them):

    scripts/privacy-scan.sh         # no private network detail in tracked files
    scripts/check-licence-notice.sh # every source file has the licence header
    scripts/check-words.sh          # clocks are leader and follower (allowlist: scripts/check-words-allowlist.txt)
    cargo deny --locked check       # advisories, licences, sources

Use documentation addresses (192.0.2.x, 198.51.100.x, 203.0.113.x),
`example.com` and synthetic clock identities (`0a0000.fffe.000001`) in
tests and text. Recorded tool output under
`crates/anyway-clock-core/tests/fixtures` is scrubbed of addresses, host
names and identities first; its README says where each file came from.
Golden configs are rewritten with `ANYWAY_CLOCK_BLESS=1 cargo test`, and
the diff is read before it is committed.

The tests run no ptp4l and touch no network interface: pmc, chronyc and
journalctl output is read from fixtures, gpsd and the metrics listener are
tried on loopback only.
