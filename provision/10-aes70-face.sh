#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# The clock on Anyway Route's routing page (docs/aes70-face.md): installed
# and started when clock.toml says `enabled = true` in [aes70], stopped and
# taken away when it does not. Neither touches the clock's own services.
# 09-base-system.sh opens the firewall for it, by the same setting.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
require_root
load_site_env

SYSTEMD=/etc/systemd/system
units=(anyway-clock-role.socket anyway-clock-role@.service anyway-clock-aes70.service)
program=/usr/local/bin/anyway-clock-aes70
sysusers=/etc/sysusers.d/anyway-clock-aes70.conf
tmpfiles=/etc/tmpfiles.d/anyway-clock-aes70.conf

if ! aes70_enabled "$SITE_CLOCK"; then
    if [ -e "$SYSTEMD/anyway-clock-aes70.service" ] || [ -e "$program" ]; then
        systemctl disable --now anyway-clock-aes70.service anyway-clock-role.socket >/dev/null 2>&1 || true
        rm -f "${units[@]/#/$SYSTEMD/}" "$program" "$sysusers" "$tmpfiles"
        systemctl daemon-reload
        log "AES70 face off and taken away (the role kept stays)"
    else
        log "AES70 face off ([aes70] enabled in clock.toml)"
    fi
    exit 0
fi

clock="$(anyway_clock_bin)" || die "no anyway-clock program"
bin="$(dirname "$(readlink -f "$clock")")/anyway-clock-aes70"
[ -x "$bin" ] || die "[aes70] is enabled, and there is no anyway-clock-aes70 beside $clock (a release has it; or cargo build --release --locked -p anyway-clock-aes70)"

changed=0
put() { if install_if_changed "$@"; then changed=1; fi; }
# The role file's folder: `serve` makes it as it starts, and may not have yet.
getent passwd anyway-clock >/dev/null || die "no user anyway-clock: run 06-ptp-services.sh first"
put 0644 "$REPO_ROOT/contrib/sysusers.d/anyway-clock-aes70.conf" "$sysusers"
systemd-sysusers "$sysusers"
put 0644 "$REPO_ROOT/contrib/tmpfiles.d/anyway-clock-aes70.conf" "$tmpfiles"
systemd-tmpfiles --create "$tmpfiles"
put 0755 "$bin" "$program"
for u in "${units[@]}"; do put 0644 "$UNITS/$u" "$SYSTEMD/$u"; done
log "$("$program" version)"
# It reads the clock.toml 06-ptp-services.sh installed.
seen="$RUN_DIR/aes70-settings"
mkdir -p "$RUN_DIR"
if ! cmp -s "$ETC_DIR/clock.toml" "$seen"; then changed=1; fi
systemctl daemon-reload
systemctl enable anyway-clock-role.socket anyway-clock-aes70.service >/dev/null 2>&1
if [ "$changed" -eq 1 ] || ! systemctl is-active --quiet anyway-clock-aes70.service; then
    systemctl restart anyway-clock-role.socket anyway-clock-aes70.service
    log "AES70 face (re)started: the clock is on the routing page; any machine of the local subnets may set its role unless read_only = true"
else
    log "AES70 face: nothing changed"
fi
cp "$ETC_DIR/clock.toml" "$seen"
