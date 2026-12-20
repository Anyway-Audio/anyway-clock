#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Hostname, and a static address for the PTP port. The address is written
# only with NET_APPLY=yes and the values filled in.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
require_root
load_site_env

is_placeholder "${CLOCK_HOSTNAME:-}" && die "set CLOCK_HOSTNAME in site.env"
cur="$(hostnamectl --static 2>/dev/null || hostname)"
if [ "$cur" != "$CLOCK_HOSTNAME" ]; then
    hostnamectl set-hostname "$CLOCK_HOSTNAME"
    log "hostname set to $CLOCK_HOSTNAME"
else
    log "hostname already $CLOCK_HOSTNAME"
fi
# Images made with Raspberry Pi Imager carry a hostname in cloud-init's
# user-data; stop cloud-init from setting it back.
if [ -d /etc/cloud/cloud.cfg.d ]; then
    f=/etc/cloud/cloud.cfg.d/99-anyway-clock-hostname.cfg
    want='# Written by anyway-clock provision/05-identity-network.sh
preserve_hostname: true'
    if [ "$(cat "$f" 2>/dev/null)" != "$want" ]; then
        printf '%s\n' "$want" > "$f"
        log "cloud-init: preserve_hostname true"
    fi
fi

if [ "${NET_APPLY:-no}" != "yes" ]; then
    log "NET_APPLY is not yes: no static address (set it in site.env when ready)"
    exit 0
fi
is_placeholder "${PTP_ADDR_CIDR:-}" && die "set PTP_ADDR_CIDR in site.env"
iface="$(resolve_iface)" || die "PTP interface not found; run after the hardware is in and the Pi rebooted"

name="anyway-clock-${iface}"
args=(ipv4.method manual ipv4.addresses "$PTP_ADDR_CIDR" ipv6.method disabled
      connection.autoconnect yes 802-3-ethernet.auto-negotiate yes)
[ -n "${PTP_GATEWAY:-}" ] && args+=(ipv4.gateway "$PTP_GATEWAY")
[ -n "${PTP_DNS:-}" ] && args+=(ipv4.dns "$PTP_DNS")
if nmcli -t -f NAME connection show | grep -qx "$name"; then
    nmcli connection modify "$name" "${args[@]}"
else
    nmcli connection add type ethernet ifname "$iface" con-name "$name" "${args[@]}"
    need_reboot
fi
log "profile $name written; it comes up on reboot or with: nmcli connection up $name"
