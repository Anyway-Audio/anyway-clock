#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# The real units under a real systemd, in a Debian 13 container with the
# distribution's linuxptp and chrony: scripts/test-units-inside.sh. PTP
# goes out on the container's own loopback only, on domain 110, and
# chronyd runs without control of the clock (-x).
#
#   ANYWAY_CLOCK_BIN     the program, built for the container (glibc of
#                        Debian 13 or older). Default: target/release.
#   ANYWAY_TEST_ENGINE   the container command. Default: podman. CI uses
#                        "sudo podman" (its runner refuses unprivileged
#                        user namespaces).
set -euo pipefail
top="$(cd "$(dirname "$0")/.." && pwd)"
bin="${ANYWAY_CLOCK_BIN:-$top/target/release/anyway-clock}"
read -r -a engine <<< "${ANYWAY_TEST_ENGINE:-podman}"
[ -x "$bin" ] || { echo "test-units: no program at $bin (cargo build --release, or set ANYWAY_CLOCK_BIN)" >&2; exit 2; }
name="anyway-clock-units-$$"
cleanup() { "${engine[@]}" rm -f "$name" >/dev/null 2>&1 || true; }
trap cleanup EXIT

# systemd as init needs to mount and to make namespaces for the units'
# confinement: SYS_ADMIN, and no label, mask or seccomp profile in its way.
"${engine[@]}" run -d --name "$name" --systemd=always --cap-add SYS_ADMIN \
    --security-opt label=disable --security-opt unmask=ALL --security-opt seccomp=unconfined \
    -v "$top":/src:ro -v "$(dirname "$bin")":/bin-src:ro \
    docker.io/library/debian:13 sh -c '
        apt-get update -qq >/dev/null 2>&1
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
            systemd systemd-sysv dbus linuxptp chrony procps util-linux >/tmp/apt.log 2>&1
        exec /sbin/init' >/dev/null
up=0
for _ in $(seq 1 120); do
    state="$("${engine[@]}" exec "$name" systemctl is-system-running 2>/dev/null || true)"
    case "$state" in running | degraded) up=1; break ;; esac
    sleep 2
done
[ "$up" -eq 1 ] || { echo "test-units: systemd did not come up in the container" >&2; "${engine[@]}" logs "$name" 2>&1 | tail -n 20 >&2; exit 2; }
"${engine[@]}" exec "$name" bash /src/scripts/test-units-inside.sh
