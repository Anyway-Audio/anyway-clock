#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Anyway Route's routing page and this clock, end to end, in two network
# namespaces joined by a veth pair (link-local addresses: the engine lists only what is on the local network):
#   the clock     the real ptp4l (software timestamps, domain 110, setting no
#                 clock), `anyway-clock serve`, anyway-clock-aes70, and
#                 `anyway-clock pin --request` behind a socket as systemd
#                 gives it
#   the computer  the real `anyway-route run`, serving its page
# and test-aes70-route.mjs, which is the page's own code under node: it must
# find the clock by itself (DNS-SD), read it, and set its role.
# Nothing leaves the namespaces.
#
#   ANYWAY_ROUTE       the program anyway-route
#   ANYWAY_ROUTE_PAGE  the folder its page was built into (target/page)
#   BIN                this workspace's programs (default target/debug)
#
# Skipped (exit 0) where a part is missing.
set -euo pipefail
top="$(cd "$(dirname "$0")/.." && pwd)"
bin="${BIN:-$top/target/debug}"
skip() { echo "skip test-aes70-route: $*"; exit 0; }
for c in unshare nsenter ip node ptp4l pmc systemd-socket-activate; do
    command -v "$c" >/dev/null 2>&1 || skip "$c not installed"
done
[ -x "${ANYWAY_ROUTE:-}" ] || skip "ANYWAY_ROUTE names no program"
[ -r "${ANYWAY_ROUTE_PAGE:-}/page.mjs" ] || skip "ANYWAY_ROUTE_PAGE has no page.mjs"
if [ "${1:-}" != --inside ]; then
    unshare -rn true 2>/dev/null || skip "unprivileged user namespaces are not allowed here"
    # A PID namespace: whatever is started ends with this script.
    exec unshare -rmnupf --mount-proc --kill-child bash "$0" --inside
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
hostname test-clock
# /sys of this network namespace, where the face reads the port's address.
mount -t sysfs none /sys
ip link set lo up
ip link add clk0 type veth peer name net0
unshare -n sleep 600 &
there=$!
until [ "$(readlink /proc/$there/ns/net)" != "$(readlink /proc/self/ns/net)" ]; do sleep 0.1; done
ip link set net0 netns "$there"
ip addr add 169.254.7.1/16 dev clk0
ip link set clk0 up
computer() { nsenter -t "$there" -n "$@"; }
computer sh -c 'ip link set lo up; ip addr add 169.254.7.2/16 dev net0; ip link set net0 up'

mkdir "$work/state" "$work/run" "$work/route"
cat > "$work/clock.toml" <<TOML
profile = "plain-pi"
interface = "clk0"
domain = 110
priority1 = 128
[linuxptp]
uds = "$work/run/rw"
uds_ro = "$work/run/ro"
[aes70]
enabled = true
name = "Roof clock"
TOML
"$bin/anyway-clock" config --config "$work/clock.toml" --out "$work" >/dev/null
export XDG_RUNTIME_DIR="$work/run"
ptp4l -f "$work/ptp4l.conf" -S --free_running=1 >"$work/ptp4l.log" 2>&1 &
common=(--config "$work/clock.toml" --state "$work/state")
"$bin/anyway-clock" serve "${common[@]}" --runtime "$work/run" --without-failsafe >"$work/serve.log" 2>&1 &
systemd-socket-activate --accept --inetd -l "$work/role.sock" \
    "$bin/anyway-clock" pin --request --state "$work/state" >"$work/role.log" 2>&1 &
"$bin/anyway-clock-aes70" run "${common[@]}" --role-socket "$work/role.sock" >"$work/face.log" 2>&1 &
face=$!
computer "$ANYWAY_ROUTE" run --interface 169.254.7.2 --domain 110 --no-speakers --no-version-check --name Console \
    --patch "$work/route/patch.toml" --page "$ANYWAY_ROUTE_PAGE" >"$work/route.log" 2>&1 &

[ -z "${SHOW_LOGS:-}" ] || { sleep 5; grep -E "VmRSS|Threads" "/proc/$face/status"; }
rc=0
computer env FACE_PID="$face" ROLE_FILE="$work/state/role" \
    timeout 120 node "$top/scripts/test-aes70-route.mjs" "$ANYWAY_ROUTE_PAGE" ws://169.254.7.2:8080/ || rc=$?
if [ "$rc" -ne 0 ] || [ -n "${SHOW_LOGS:-}" ]; then
    for l in ptp4l serve role face route; do tail -n 15 "$work/$l.log" | sed "s/^/    $l | /"; done
fi
exit "$rc"
