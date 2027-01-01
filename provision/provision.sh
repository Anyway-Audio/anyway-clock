#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# One-flow provisioning of a Raspberry Pi clock. Run on the Pi:
#
#   sudo ./provision/provision.sh            the whole appliance
#   sudo ./provision/provision.sh --pre-hat  only what needs no TimeHAT
#
# It reads site/site.env and site/clock.toml (or ANYWAY_SITE_DIR). Safe to
# re-run any number of times. If it asks for a reboot, reboot and run it
# again; the second pass starts the services.
#
# The services start on the domain clock.toml names: set a free proving
# domain there first (docs/proving.md).
#
# --pre-hat: SSH keys only, packages, hostname, base system (journald,
# watchdog, firewall, chrony on NTP), unattended upgrades, the recorder's
# files. Never touches config.txt, never builds the igc driver, never
# installs or starts ptp4l or ts2phc, needs no reboot. Serves no PTP.
#
# A site may add checks of its own: an executable site/pre-provision runs
# first, with the mode (full or pre-hat) as its argument, and stops the run
# when it fails.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
. "$here/lib.sh"
require_root

mode=full
case "${1:-}" in
    --pre-hat) mode=pre-hat ;;
    "") ;;
    *) echo "usage: $0 [--pre-hat]" >&2; exit 2 ;;
esac

load_site_env
profile="$(site_profile)"
if [ -x "$SITE_DIR/pre-provision" ]; then
    echo "=== site pre-provision ($mode) ==="
    ANYWAY_SITE_DIR="$SITE_DIR" "$SITE_DIR/pre-provision" "$mode" ||
        die "site/pre-provision refused the run"
fi

rm -f "$RUN_DIR/reboot-needed"
run() { echo "=== $1 ==="; "$here/$1.sh"; }

# Security first: it checks the SSH key before touching passwords.
# 05 with NET_APPLY=no only sets the hostname, so it needs no HAT.
for s in 08-security 01-packages 05-identity-network 09-base-system; do
    run "$s"
done

if [ "$mode" = pre-hat ]; then
    run 07-monitoring
    echo
    echo "Pre-HAT stage done. Nothing serves PTP. With the hardware in place, fill"
    echo "the igc and PTP_ADDR_CIDR values in site.env and run without --pre-hat."
    exit 0
fi

if [ "$profile" = timehat ]; then
    run 02-overlay
    run 03-igc-ppsfix
fi

if [ -e "$RUN_DIR/reboot-needed" ]; then
    echo
    echo "A reboot is needed (overlay, driver or network). Run: sudo reboot"
    echo "Then run this script again to finish."
    exit 0
fi

# 06 runs the NIC check itself and installs everything either way, but
# starts the services only when it passes.
run 04-nic-check || warn "NIC check failed: the services are installed but not started"
for s in 06-ptp-services 10-aes70-face 07-monitoring; do
    run "$s"
done
echo
echo "Done. Run: sudo anyway-clock status    (then docs/proving.md)"
