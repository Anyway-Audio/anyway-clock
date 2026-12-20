#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# The recorder: every 10 s, one journal line (tag anyway-clock-record)
# from `anyway-clock status`, so a long proving run leaves a record. It
# reads and logs only; `anyway-clock serve` is what announces the quality.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
require_root
load_site_env

install -D -m 0755 "$REPO_ROOT/monitor/anyway-clock-record" /usr/local/sbin/anyway-clock-record
install -m 0644 "$UNITS/anyway-clock-record.service" /etc/systemd/system/anyway-clock-record.service
install -m 0644 "$UNITS/anyway-clock-record.timer" /etc/systemd/system/anyway-clock-record.timer
# Keep the journal across reboots, so a 24 h record survives one.
install -d -m 0755 /var/log/journal
systemctl daemon-reload
# Before the services step there is no settings file and no program to
# ask: the files are installed and the timer stays off.
if [ -r "$ETC_DIR/clock.toml" ] && [ -x /usr/local/bin/anyway-clock ]; then
    systemctl enable --now anyway-clock-record.timer >/dev/null
    log "recorder on: journalctl -t anyway-clock-record -f"
else
    systemctl disable --now anyway-clock-record.timer >/dev/null 2>&1 || true
    log "recorder installed; its timer stays off until 06-ptp-services.sh has run"
fi
