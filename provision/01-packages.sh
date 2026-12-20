#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Packages. Idempotent. Needs the network. Needs no TimeHAT: dkms and the
# kernel headers only prepare the igc build of the timehat profile.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
require_root
load_site_env
profile="$(site_profile)"

export DEBIAN_FRONTEND=noninteractive
log "apt update"
apt-get update -q

# linuxptp: ptp4l, ts2phc, pmc, run as packaged programs. chrony: the
# system clock (NTP now; the card's clock once the services run). ethtool:
# the hardware timestamp check. nftables: the firewall. tzdata: the
# leap-seconds list. unattended-upgrades: security updates.
PKGS=(linuxptp chrony ethtool nftables tzdata jq curl ca-certificates
      unattended-upgrades apt-listchanges network-manager)
if [ "$profile" = timehat ]; then
    PKGS+=(dkms unzip)
    # Headers for the running kernel (the DKMS build is for `uname -r`);
    # the image-wide meta packages only when that one is not offered.
    for h in "linux-headers-$(uname -r)" linux-headers-rpi-2712 raspberrypi-kernel-headers; do
        if apt-cache show "$h" >/dev/null 2>&1; then
            PKGS+=("$h")
            break
        fi
    done
fi
log "installing: ${PKGS[*]}"
apt-get install -y -q "${PKGS[@]}"

for c in ptp4l ts2phc pmc ethtool chronyc nft; do
    command -v "$c" >/dev/null || die "$c not found after install"
done
[ "$profile" = timehat ] && { command -v dkms >/dev/null || die "dkms not found after install"; }
# 08-security runs before this step on a fresh image, when the updater is
# not installed yet; make sure it is on either way.
systemctl enable --now unattended-upgrades.service >/dev/null 2>&1 ||
    warn "could not enable unattended-upgrades.service"
log "linuxptp: $(ptp4l -v 2>&1 | head -1)"
