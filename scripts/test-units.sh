#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# The real units under a real systemd, in a Debian 13 container with the
# distribution's linuxptp and chrony: scripts/test-units-inside.sh. PTP
# goes out on the container's own loopback only, on domain 110, and
# chronyd runs without control of the clock (-x), from the first start on.
#
#   ANYWAY_CLOCK_BIN     the program, built for the container (glibc of
#                        Debian 13 or older), with anyway-ntpd,
#                        anyway-clock-aes70 and its example `ask`
#                        (examples/ask) beside it.
#                        Default: target/release/anyway-clock.
#   ANYWAY_TEST_ENGINE   the container command. Default: podman. CI uses
#                        "sudo podman" (its runner refuses unprivileged
#                        user namespaces).
#   ANYWAY_TEST_RUN_OPTS more options for `run`. CI gives --privileged:
#                        its runner's AppArmor profile for containers
#                        stops systemd as init otherwise.
set -euo pipefail
top="$(cd "$(dirname "$0")/.." && pwd)"
bin="${ANYWAY_CLOCK_BIN:-$top/target/release/anyway-clock}"
read -r -a engine <<< "${ANYWAY_TEST_ENGINE:-podman}"
read -r -a more <<< "${ANYWAY_TEST_RUN_OPTS:-}"
[ -x "$bin" ] || { echo "test-units: no program at $bin (cargo build --release, or set ANYWAY_CLOCK_BIN)" >&2; exit 2; }
[ -x "$(dirname "$bin")/anyway-ntpd" ] || { echo "test-units: no anyway-ntpd beside $bin (cargo build --release -p anyway-ntpd)" >&2; exit 2; }
for f in anyway-clock-aes70 examples/ask; do
    [ -x "$(dirname "$bin")/$f" ] || { echo "test-units: no $f beside $bin (cargo build --release -p anyway-clock-aes70 --bins --example ask)" >&2; exit 2; }
done
name="anyway-clock-units-$$"
# ANYWAY_TEST_KEEP=1 leaves the container (its name is printed) to look into.
cleanup() {
    if [ -n "${ANYWAY_TEST_KEEP:-}" ]; then echo "test-units: container kept: $name"; return; fi
    "${engine[@]}" rm -f "$name" >/dev/null 2>&1 || true
}
trap cleanup EXIT

# systemd as init needs to mount and to make namespaces for the units'
# confinement: SYS_ADMIN, and no label, mask or seccomp profile in its way.
"${engine[@]}" run -d --name "$name" --systemd=always --cap-add SYS_ADMIN \
    --security-opt label=disable --security-opt unmask=ALL --security-opt seccomp=unconfined \
    "${more[@]}" \
    -v "$top":/src:ro -v "$(dirname "$bin")":/bin-src:ro \
    docker.io/library/debian:13 sh -c '
        apt-get update -qq 2>&1 | tail -n 5
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
            systemd systemd-sysv dbus linuxptp chrony procps util-linux >/var/log/apt-test.log 2>&1 ||
            { echo "apt-get install failed:"; tail -n 20 /var/log/apt-test.log; }
        # chronyd without control of the clock before init can start it,
        # and from another path than its own. A host with chrony and
        # AppArmor (Ubuntu) has a profile for /usr/sbin/chronyd, which
        # holds in here too, --privileged or not, and lets no signal of
        # this systemd through, not even SIGKILL: the unit then stops and
        # the program goes on.
        cp /usr/sbin/chronyd /usr/local/sbin/chronyd
        mkdir -p /etc/systemd/system/chrony.service.d
        printf "[Unit]\nConditionCapability=\n[Service]\nExecStart=\nExecStart=!/usr/local/sbin/chronyd -x\n" \
            > /etc/systemd/system/chrony.service.d/90-test.conf
        ls -l /sbin/init
        exec /sbin/init' >/dev/null
# Up: the packages are in, init is systemd and the system bus answers
# (serve asks systemd over it). Not "is-system-running": one unit of the
# image that is slow or failed in a container is not this test's matter.
up=0
for _ in $(seq 1 150); do
    if "${engine[@]}" exec "$name" systemctl is-active --quiet basic.target dbus.service 2>/dev/null; then
        up=1
        break
    fi
    sleep 2
done
if [ "$up" -ne 1 ]; then
    echo "test-units: systemd did not come up in the container" >&2
    {
        "${engine[@]}" ps -a --filter "name=$name"
        "${engine[@]}" logs "$name" 2>&1 | tail -n 40
        "${engine[@]}" inspect --format 'exit {{.State.ExitCode}} oom {{.State.OOMKilled}} error "{{.State.Error}}"' "$name" 2>&1
        "${engine[@]}" exec "$name" sh -c 'ps -e -o pid,args | head -n 30; systemctl is-system-running; systemctl list-jobs --no-pager | head -n 20; systemctl --failed --no-pager | head -n 20' 2>&1
    } >&2 || true
    exit 2
fi
"${engine[@]}" exec -e ANYWAY_TEST_ONLY_SETUP="${ANYWAY_TEST_ONLY_SETUP:-}" "$name" bash /src/scripts/test-units-inside.sh
