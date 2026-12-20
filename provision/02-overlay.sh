#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Boot configuration for the TimeHAT (timehat profile): the PCIe x1 link
# the i226 sits on, and the UART the GNSS module talks on. Idempotent;
# edits only a marked block in config.txt, after keeping a copy.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
require_root
load_site_env
[ "$(site_profile)" = timehat ] || { log "not the timehat profile: nothing to do"; exit 0; }

CFG="${BOOT_CONFIG:-/boot/firmware/config.txt}"
[ -f "$CFG" ] || die "$CFG not found (Raspberry Pi OS Bookworm or later on a Pi 5?)"
grep -q 'Raspberry Pi 5' /proc/device-tree/model 2>/dev/null ||
    warn "this does not report as a Pi 5; the TimeHAT needs a Pi 5"

# pciex1 turns on the external PCIe connector (the TimeHAT has no HAT+
# EEPROM to ask for it). pciex1-compat-pi5,mmio-hi moves the 32-bit
# outbound window up (/boot/firmware/overlays/README); the TimeHAT
# project's NixOS example sets it because the i226 needs it. uart0 is the
# GPIO 14/15 UART (header pins 8 and 10), where the HAT routes the GNSS
# module's NMEA; on a Pi 5 it appears as /dev/ttyAMA0 (the console stays on
# the debug UART, ttyAMA10). raspi-config sets the same dtparam on a Pi 5.
BODY='dtparam=pciex1
dtoverlay=pciex1-compat-pi5,mmio-hi
enable_uart=1
dtparam=uart0=on'

backup="${CFG}.anyway-clock.orig"
[ -f "$backup" ] || cp -p "$CFG" "$backup"
if set_block "$CFG" timehat "$BODY"; then
    log "config.txt updated (copy of the original: $backup)"
    need_reboot
else
    log "config.txt already up to date"
fi

# Free the UART from the login console: hardware serial on, console off.
if command -v raspi-config >/dev/null; then
    raspi-config nonint do_serial_cons 1 || warn "do_serial_cons failed"
    raspi-config nonint do_serial_hw 0 || warn "do_serial_hw failed"
fi
log "the GNSS serial port appears after a reboot (gnss.tty in clock.toml)"
