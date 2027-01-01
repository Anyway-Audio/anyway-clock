#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# The first installation, on a system that has none of it: every
# provisioning step that can run without the hardware, in a clean Debian 13
# container (scripts/test-first-install-inside.sh). Nothing of the clock is
# there before: no /etc/anyway-clock, no units, no user, no chrony.conf of
# ours. systemctl, hostnamectl and udevadm are stand-ins (no systemd in the
# container); the packages, chrony and linuxptp are the distribution's.
#
#   ANYWAY_CLOCK_BIN    the program, built for the container (glibc of
#                       Debian 13 or older: a musl build does). Default:
#                       target/release/anyway-clock.
#   ANYWAY_TEST_ENGINE  the container command. Default: podman.
set -euo pipefail
top="$(cd "$(dirname "$0")/.." && pwd)"
bin="${ANYWAY_CLOCK_BIN:-$top/target/release/anyway-clock}"
read -r -a engine <<< "${ANYWAY_TEST_ENGINE:-podman}"
[ -x "$bin" ] || { echo "test-first-install: no program at $bin (cargo build --release, or set ANYWAY_CLOCK_BIN)" >&2; exit 2; }
exec "${engine[@]}" run --rm --cap-add NET_ADMIN --security-opt label=disable \
    -v "$top":/src:ro -v "$bin":/bin-src/anyway-clock:ro \
    docker.io/library/debian:13 bash /src/scripts/test-first-install-inside.sh
