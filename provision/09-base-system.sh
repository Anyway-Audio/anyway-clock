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

# Firewall, with the PTP managers from site.env and the NTP clients from
# clock.toml ([ntp] allow, when serve = true). Syntax-check first; only
# then replace the live rules.
nft_conf="$(mktemp)"
nft_mgrs="$(mktemp)"
trap 'rm -f "$nft_conf" "$nft_mgrs"' EXIT
nft_with_managers "$FILES/nftables.conf" "${PTP_MANAGERS:-}" "$nft_mgrs" ||
    die "PTP_MANAGERS in site.env: addresses or prefixes, separated by spaces"
ntp_clients=""
if bin="$(anyway_clock_bin)"; then
    ntp_clients="$(ntp_clients_from_clock "$bin" "$SITE_CLOCK")" ||
        warn "$bin could not render $SITE_CLOCK's [ntp] (older than [ntp]?): NTP stays closed"
elif grep -q '^[[:space:]]*\[ntp\]' "$SITE_CLOCK" 2>/dev/null; then
    warn "no anyway-clock program yet: NTP stays closed until a run that has one"
fi
nft_with_ntp_clients "$nft_mgrs" "$ntp_clients" "$nft_conf" ||
    die "[ntp] allow in clock.toml: addresses or prefixes"
if aes70_enabled "$SITE_CLOCK"; then
    nft_with_aes70 "$nft_conf" "$nft_mgrs"
    cat "$nft_mgrs" > "$nft_conf"
    log "AES70 (TCP 65000, 65001) from private and link-local addresses"
fi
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
log "NTP (UDP 123) only from: $(printf '%s' "$ntp_clients" | tr '\n' ' ' | sed 's/ $//' | grep . || echo nobody)"
