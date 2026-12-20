#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Build and install the patched igc driver with DKMS (timehat profile).
# The TimeHAT project publishes a zip per kernel series; this repository
# does not contain it. Without the patch, ts2phc's pulse request on the
# i226 is refused ("Operation not supported"; community report, UNVERIFIED).
set -euo pipefail
. "$(dirname "$0")/lib.sh"
require_root
load_site_env
[ "$(site_profile)" = timehat ] || { log "not the timehat profile: nothing to do"; exit 0; }

is_placeholder "${IGC_PPSFIX_ZIP_URL:-}" && die "set IGC_PPSFIX_ZIP_URL in site.env (the zip for $(uname -r))"
is_placeholder "${IGC_PPSFIX_SHA256:-}"  && die "set IGC_PPSFIX_SHA256 in site.env (the hash of the zip you read)"
is_placeholder "${IGC_DKMS_VERSION:-}"   && die "set IGC_DKMS_VERSION in site.env"

if igc_patched; then
    log "patched igc ${IGC_DKMS_VERSION} already installed"
    exit 0
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
zip="$work/igc.zip"
log "downloading the driver zip"
curl -fsSL --proto '=https' -o "$zip" "$IGC_PPSFIX_ZIP_URL"
echo "${IGC_PPSFIX_SHA256}  ${zip}" | sha256sum -c - || die "SHA-256 mismatch; refusing to build"

mkdir -p "$work/src"
unzip -q "$zip" -d "$work/src"
conf="$(find "$work/src" -name dkms.conf | head -1)"
[ -n "$conf" ] || die "no dkms.conf in the zip"
cd "$(dirname "$conf")"
dkms add . 2>&1 | tail -2 || true
dkms build --force igc -v "$IGC_DKMS_VERSION"
dkms install --force igc -v "$IGC_DKMS_VERSION"

# Make sure the DKMS module is the one the initramfs loads: keep the stock
# module as .bak and put the DKMS build in its place. UNVERIFIED step.
stock="$(modinfo -n igc 2>/dev/null || true)"
dkmsko="/lib/modules/$(uname -r)/updates/dkms/igc.ko.xz"
if [ -f "$dkmsko" ] && [ -n "$stock" ] && [ "$stock" != "$dkmsko" ] && [ -f "$stock" ]; then
    [ -f "${stock}.bak" ] || cp -p "$stock" "${stock}.bak"
    cp -p "$dkmsko" "$stock"
fi
depmod -a
update-initramfs -u -k "$(uname -r)"
need_reboot
log "patched igc installed; reboot, then run provision.sh again"
