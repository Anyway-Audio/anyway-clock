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
# sudo resolves its own host name: keep the 127.0.1.1 line on the new name.
if grep -q '^127\.0\.1\.1[[:space:]]' /etc/hosts; then
    if ! grep -qE "^127\.0\.1\.1[[:space:]]+${CLOCK_HOSTNAME}([[:space:]]|\$)" /etc/hosts; then
        sed -i "s/^127\.0\.1\.1[[:space:]].*/127.0.1.1\t${CLOCK_HOSTNAME}/" /etc/hosts
        log "/etc/hosts: 127.0.1.1 is $CLOCK_HOSTNAME"
    fi
else
    printf '127.0.1.1\t%s\n' "$CLOCK_HOSTNAME" >> /etc/hosts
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
if ! iface="$(resolve_iface)"; then
    # On the timehat profile the i226 appears only after the overlay and a
    # reboot; the run after that writes the profile.
    warn "PTP interface not found yet: no static address this run (it is written once the port exists)"
    exit 0
fi

name="anyway-clock-${iface}"
args=(ipv4.method manual ipv4.addresses "$PTP_ADDR_CIDR" ipv6.method disabled
      connection.autoconnect yes 802-3-ethernet.auto-negotiate yes)
# Empty values clear what an earlier run set.
args+=(ipv4.gateway "${PTP_GATEWAY:-}" ipv4.dns "${PTP_DNS:-}")
if nmcli -t -f NAME connection show | grep -qx "$name"; then
    nmcli connection modify "$name" "${args[@]}"
else
    nmcli connection add type ethernet ifname "$iface" con-name "$name" "${args[@]}"
    need_reboot
fi
log "profile $name written; it comes up on reboot or with: nmcli connection up $name"
