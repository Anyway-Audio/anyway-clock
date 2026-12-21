#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# The base of an always-on appliance: journal limits, the hardware
# watchdog, chrony, the firewall. Needs no TimeHAT and no reboot.
# Idempotent. Serves no PTP.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
require_root
load_site_env

# Journal: persistent, with size limits.
install -d -m 0755 /etc/systemd/journald.conf.d /var/log/journal
if install_if_changed 0644 "$FILES/journald.conf" /etc/systemd/journald.conf.d/60-anyway-clock.conf; then
    systemctl restart systemd-journald.service
    log "journald: persistent, 1 GiB cap"
else
    log "journald already configured"
fi

# The SoC's hardware watchdog, petted by systemd (no extra daemon).
[ -e /dev/watchdog ] || warn "/dev/watchdog missing; the watchdog setting will do nothing"
if install_if_changed 0644 "$FILES/watchdog.conf" /etc/systemd/system.conf.d/60-anyway-clock-watchdog.conf; then
    systemctl daemon-reexec
    log "watchdog: $(systemctl show -p RuntimeWatchdogUSec --value)"
else
    log "watchdog already configured ($(systemctl show -p RuntimeWatchdogUSec --value))"
fi

# chrony keeps the system clock: on NTP until the services step gives it
# the card's clock as its reference (chrony.conf rendered by anyway-clock).
systemctl enable --now chrony.service >/dev/null 2>&1 || warn "chrony could not be enabled"
log "system clock: chrony"

# Firewall, with the PTP managers from site.env. Syntax-check first; only
# then replace the live rules.
nft_conf="$(mktemp)"
trap 'rm -f "$nft_conf"' EXIT
nft_with_managers "$FILES/nftables.conf" "${PTP_MANAGERS:-}" "$nft_conf" ||
    die "PTP_MANAGERS in site.env: addresses or prefixes, separated by spaces"
nft -c -f "$nft_conf" || die "nftables.conf failed the syntax check"
if ! cmp -s "$nft_conf" /etc/nftables.conf; then
    [ -f /etc/nftables.conf.anyway-clock.orig ] ||
        cp -p /etc/nftables.conf /etc/nftables.conf.anyway-clock.orig 2>/dev/null || true
    install -m 0755 "$nft_conf" /etc/nftables.conf
    log "firewall rules written"
fi
systemctl enable nftables.service >/dev/null 2>&1
systemctl restart nftables.service
log "firewall on: in = SSH, PTP 319/320, mDNS, DHCP replies, ICMP, IGMP; the rest dropped"
log "PTP management (messageType 13) only from: ${PTP_MANAGERS:-nobody}"
