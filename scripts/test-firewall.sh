#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# The firewall's PTP management rules, run for real but out of the way: in
# a private network namespace (in a user namespace too when not run as
# root; no network), the rendered
# provision/files/nftables.conf is loaded and PTP-shaped UDP packets are
# sent to it over a veth pair from a second private namespace, from one
# listed manager and one unlisted host. Documentation addresses only
# (RFC 5737). No ptp4l runs; nothing reaches a real network. NTP
# requests to UDP 123 are sent too: from a listed client network they
# pass, from elsewhere they are dropped.
#
# Skipped (exit 0) where nft, unshare, nsenter, ip or python3 is missing,
# or unprivileged user namespaces are not allowed.
set -euo pipefail
top="$(cd "$(dirname "$0")/.." && pwd)"

for c in nft unshare nsenter ip python3; do
    if ! command -v "$c" >/dev/null 2>&1; then
        echo "skip test-firewall: $c not installed"
        exit 0
    fi
done

if [ "${1:-}" != "--inside" ]; then
    # As root, a network namespace alone: a user namespace's root could not
    # read files owned by an unmapped user (the CI checkout).
    if [ "$(id -u)" -eq 0 ]; then
        exec unshare -n bash "$0" --inside
    fi
    if ! unshare -rn true 2>/dev/null; then
        echo "skip test-firewall: unprivileged user namespaces are not allowed here"
        exit 0
    fi
    exec unshare -rn bash "$0" --inside
fi

work="$(mktemp -d)"
peer=""
cleanup() {
    [ -n "$peer" ] && kill "$peer" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT
fails=0
ok()   { printf 'ok   %s\n' "$1"; }
bad()  { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
same() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: got '$2', want '$3'"; fi; }

# The clock's side here; the network's side in a second namespace.
ip link set lo up
ip link add clk0 type veth peer name net0
unshare -n sleep 60 &
peer=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
    [ "$(readlink /proc/$peer/ns/net)" != "$(readlink /proc/self/ns/net)" ] && break
    sleep 0.1
done
ip link set net0 netns "$peer"
ip addr add 192.0.2.1/24 dev clk0
ip link set clk0 up
nsenter -t "$peer" -n sh -c '
    ip link set lo up
    ip addr add 192.0.2.2/24 dev net0
    ip addr add 192.0.2.3/24 dev net0
    ip link set net0 up'

# shellcheck source=../provision/lib.sh
. "$top/provision/lib.sh"
nft_with_managers "$top/provision/files/nftables.conf" "192.0.2.2" "$work/mgrs.conf"
# NTP served to 192.0.2.2 only (a /32 standing for a client network).
nft_with_ntp_clients "$work/mgrs.conf" "192.0.2.2/32" "$work/nft.conf"
nft -f "$work/nft.conf"
ok "rendered rules load"
same "the listed manager is in the set" \
    "$(nft list set inet anyway_clock ptp_managers4 | grep -c '192.0.2.2')" 1

# A receiver on 319 and 320 that counts what arrives by source and
# messageType, until 1.5 s pass with nothing.
python3 -I - "$work/got" <<'PY' &
import select, socket, sys
socks = []
for port in (319, 320, 123):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("192.0.2.1", port))
    socks.append(s)
# A unicast Delay_Resp-shaped message (type 9) from this side's port 320 to
# the unlisted host's port 320: conntrack now holds a flow that a reply
# from 192.0.2.3:320 would match.
socks[1].sendto(bytes([0x09, 2]) + bytes(52), ("192.0.2.3", 320))
open(sys.argv[1] + ".ready", "w").close()
counts = {}
while True:
    r, _, _ = select.select(socks, [], [], 1.5)
    if not r:
        break
    for s in r:
        data, (src, _) = s.recvfrom(2048)
        key = "%s %d %d" % (src, s.getsockname()[1], data[0] & 0x0F)
        counts[key] = counts.get(key, 0) + 1
with open(sys.argv[1], "w") as f:
    for k in sorted(counts):
        f.write("%s %d\n" % (k, counts[k]))
PY
rx=$!
for _ in $(seq 50); do [ -e "$work/got.ready" ] && break; sleep 0.1; done

# From the network: per source, one Sync (type 0) to 319, one Announce
# (11) to 320, one management (13) to 320 and one to 319; then 100
# management messages at once from the listed manager.
nsenter -t "$peer" -n python3 -I - <<'PY'
import socket, time
def send(src, port, mtype, n=1, sport=0):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind((src, sport))
    msg = bytes([mtype, 2]) + bytes(52)
    for _ in range(n):
        s.sendto(msg, ("192.0.2.1", port))
    s.close()
for src in ("192.0.2.2", "192.0.2.3"):
    send(src, 319, 0x00)
    send(src, 320, 0x0B)
    send(src, 320, 0x0D)
    send(src, 319, 0x0D)
    # transportSpecific set (the high nibble): still management.
    send(src, 320, 0x1D)
# NTP client requests (first octet 0x23: version 4, mode 3) to 123.
for src in ("192.0.2.2", "192.0.2.3"):
    send(src, 123, 0x23)
# From port 320 of the unlisted host, inside the flow the clock began:
# management is still dropped, an Announce still passes.
send("192.0.2.3", 320, 0x0D, sport=320)
send("192.0.2.3", 320, 0x0B, sport=320)
time.sleep(0.2)
send("192.0.2.2", 320, 0x0D, 100)
PY
wait "$rx"
got() { awk -v k="$1" '$1" "$2" "$3 == k {print $4; f=1} END {if (!f) print 0}' "$work/got"; }

same "unlisted: Sync reaches 319" "$(got '192.0.2.3 319 0')" 1
same "unlisted: Announce reaches 320 (also inside a flow the clock began)" "$(got '192.0.2.3 320 11')" 2
same "unlisted: management to 320 is dropped, inside a conntrack flow too" "$(got '192.0.2.3 320 13')" 0
same "unlisted: management to 319 is dropped" "$(got '192.0.2.3 319 13')" 0
same "NTP from a listed client network reaches 123" "$(got '192.0.2.2 123 3')" 1
same "NTP from elsewhere is dropped" "$(got '192.0.2.3 123 3')" 0
same "listed: Sync reaches 319" "$(got '192.0.2.2 319 0')" 1
same "listed: management to 319 is let through" "$(got '192.0.2.2 319 13')" 1
mgmt="$(got '192.0.2.2 320 13')"
# 2 single ones plus the burst of 100; the limit lets about 40 through.
if [ "$mgmt" -ge 30 ] && [ "$mgmt" -le 50 ]; then
    ok "listed: a burst of 100 management messages is cut to $mgmt"
else
    bad "listed: a burst of 100 management messages gave $mgmt (want 30 to 50)"
fi
dropped="$(nft list counter inet anyway_clock ptp_management_dropped | awk '/packets/ {print $2}')"
# 4 unlisted (the 0x1D one and the in-flow one too), plus the listed
# burst's excess.
want=$((4 + 102 - mgmt))
same "the drop counter counts every dropped management message" "$dropped" "$want"

# The AES70 ports: shut in the rules above, and opened by clock.toml's
# [aes70] to private and link-local sources only. Documentation addresses
# are neither, so the network's side takes two link-local ones.
ip addr add 169.254.7.1/16 dev clk0
nsenter -t "$peer" -n ip addr add 169.254.7.2/16 dev net0
python3 -I - "$work/aes70.ready" <<'PY' &
import socket, sys, time
socks = [socket.create_server(("0.0.0.0", p)) for p in (65000, 65001, 65002)]
open(sys.argv[1], "w").close()
time.sleep(20)
PY
aes=$!
for _ in $(seq 50); do [ -e "$work/aes70.ready" ] && break; sleep 0.1; done
# reach SOURCE DESTINATION PORT: whether a connection is made within 0.5 s.
reach() {
    nsenter -t "$peer" -n python3 -I -c '
import socket, sys
try:
    socket.create_connection((sys.argv[2], int(sys.argv[3])), 0.5, (sys.argv[1], 0)).close()
    print("yes")
except OSError:
    print("no")' "$@"
}
same "AES70 off: 65000 and 65001 are shut" "$(reach 169.254.7.2 169.254.7.1 65000) $(reach 169.254.7.2 169.254.7.1 65001)" "no no"
nft_with_aes70 "$work/nft.conf" "$work/aes70.conf"
nft -f "$work/aes70.conf"
ok "the rules with AES70 load"
same "AES70 on: 65000 and 65001 are open to the link" "$(reach 169.254.7.2 169.254.7.1 65000) $(reach 169.254.7.2 169.254.7.1 65001)" "yes yes"
same "AES70 on: nothing else is" "$(reach 169.254.7.2 169.254.7.1 65002)" no
same "AES70 on: and not to other addresses" "$(reach 192.0.2.2 192.0.2.1 65000)" no
kill "$aes" 2>/dev/null || true

# Overlapping managers (a prefix and an address in it) still load.
nft_with_managers "$top/provision/files/nftables.conf" "192.0.2.0/24 192.0.2.2" "$work/overlap.conf"
nft -c -f "$work/overlap.conf"
ok "overlapping managers load (auto-merge)"

# No manager listed: the sets stay empty and the rules still load.
nft_with_managers "$top/provision/files/nftables.conf" "" "$work/none.conf"
nft -c -f "$work/none.conf"
ok "rules with no manager load"
same "no elements without managers" "$(grep -c 'elements' "$work/none.conf")" 0

if [ "$fails" -ne 0 ]; then
    echo "test-firewall: $fails failed"
    exit 1
fi
echo "test-firewall: all passed"
