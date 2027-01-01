#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Check the PTP port: hardware timestamps and a PTP hardware clock; on the
# timehat profile also the patched igc and the GNSS serial port. Exit 0
# only when everything a grandmaster needs is there.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
require_root
load_site_env
profile="$(site_profile)"

ok=1
iface="$(resolve_iface)" || die "no interface bound to igc. Is the HAT seated, the overlay applied and the Pi rebooted?"
log "PTP interface: $iface"

if [ "$profile" = timehat ]; then
    if igc_patched; then
        log "igc module: patched (DKMS)"
    else
        warn "igc is the stock module; the pulse input may fail (03-igc-ppsfix.sh)"
        warn "THE STOCK igc STAMPS BOTH EDGES of the pulse: state the receiver's real width as gnss.pulse_width_ns in clock.toml (NEO-M9N: 100000000). The default, 500 ms, is for the patched igc only: with the stock one the falling edge can be taken for a second"
        ok=0
    fi
fi

out="$(ethtool -T "$iface")"
printf '%s\n' "$out" | sed 's/^/    /'
for cap in hardware-transmit hardware-receive hardware-raw-clock; do
    grep -q "$cap" <<<"$out" || { warn "ethtool -T lacks $cap"; ok=0; }
done
phc="$(printf '%s\n' "$out" | phc_index)"
if [ -z "$phc" ]; then
    warn "no PTP hardware clock on $iface"
    ok=0
else
    log "PHC: /dev/ptp${phc}"
fi
speed="$(ethtool "$iface" 2>/dev/null | awk '/Speed:/{print $2}')"
log "link speed: ${speed:-unknown} (the i226 is reported to need 1 Gb/s here; UNVERIFIED)"

if [ "$profile" = timehat ]; then
    tty="$(awk '/^\[gnss\]/{g=1;next} /^\[/{g=0} g && /^[[:space:]]*tty[[:space:]]*=/{sub(/^[^=]*=[[:space:]]*"/,""); sub(/".*/,""); print; exit}' "$SITE_CLOCK")"
    tty="${tty:-/dev/ttyAMA0}"
    if [ -e "$tty" ]; then
        log "GNSS serial port present: $tty"
    else
        warn "GNSS serial port $tty not present"
        ok=0
    fi
fi
if [ "$ok" -eq 1 ]; then
    log "NIC check PASSED"
else
    warn "NIC check FAILED"
    exit 1
fi
