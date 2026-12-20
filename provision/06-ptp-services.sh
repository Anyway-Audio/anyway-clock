#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# The clock's services. anyway-clock renders ptp4l.conf, ts2phc.conf
# (timehat) and chrony.conf from clock.toml; this step installs the
# program, the settings, the rendered files and the systemd units from
# contrib/systemd, and starts them once the NIC check passes (before that
# they would only restart in a loop).
set -euo pipefail
. "$(dirname "$0")/lib.sh"
require_root
load_site_env
profile="$(site_profile)"

iface="$(resolve_iface)" || die "PTP interface not found; finish the earlier steps and reboot first"
bin="$(anyway_clock_bin)" ||
    die "no anyway-clock program: build it (cargo build --release --locked, or for aarch64 elsewhere) and set ANYWAY_CLOCK_BIN in site.env"
if [ "$(readlink -f "$bin")" != /usr/local/bin/anyway-clock ]; then
    install_if_changed 0755 "$bin" /usr/local/bin/anyway-clock && log "installed $bin as /usr/local/bin/anyway-clock"
fi
log "$(/usr/local/bin/anyway-clock version)"

# Fingerprint of everything a service reads, before and after, so a re-run
# that changes nothing restarts nothing (a restart drops the grandmaster
# and starts it again at class 248).
fingerprint() {
    cat /usr/local/bin/anyway-clock "$ETC_DIR"/clock.toml "$ETC_DIR"/ptp4l.conf \
        "$ETC_DIR"/ts2phc.conf /etc/systemd/system/anyway-*.service \
        /etc/systemd/system/anyway-clock.service.d/*.conf 2>/dev/null | sha256sum
}
before="$(fingerprint)"

install -d -m 0755 "$ETC_DIR"
tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT
clock_with_iface "$SITE_CLOCK" "$iface" "$tmp"
install_if_changed 0644 "$tmp" "$ETC_DIR/clock.toml" && log "settings installed: $ETC_DIR/clock.toml"
# Renders and checks the settings in one go: a bad file stops here.
/usr/local/bin/anyway-clock config --config "$ETC_DIR/clock.toml" --out "$ETC_DIR"

# chrony.conf is a whole file (servers, drift file, step rule): it replaces
# the image's, which is kept once as .anyway-clock.orig.
if [ -f /etc/chrony/chrony.conf ] && [ ! -f /etc/chrony/chrony.conf.anyway-clock.orig ]; then
    cp -p /etc/chrony/chrony.conf /etc/chrony/chrony.conf.anyway-clock.orig
fi
chrony_changed=0
install_if_changed 0644 "$ETC_DIR/chrony.conf" /etc/chrony/chrony.conf && chrony_changed=1

units=(anyway-ptp4l anyway-clock)
[ "$profile" = timehat ] && units=(anyway-ts2phc "${units[@]}")
for u in "${units[@]}"; do
    install -m 0644 "$UNITS/$u.service" "/etc/systemd/system/$u.service"
done

# SERVE_ARGS from site.env: a drop-in that adds them to `serve`.
dropin=/etc/systemd/system/anyway-clock.service.d/10-site.conf
if [ -n "${SERVE_ARGS:-}" ]; then
    case "$SERVE_ARGS" in
        *[!A-Za-z0-9\ .:_/\[\]-]*) die "SERVE_ARGS: letters, digits, spaces and . : _ / [ ] - only" ;;
    esac
    base="$(sed -n 's/^ExecStart=//p' "$UNITS/anyway-clock.service")"
    install -d -m 0755 "$(dirname "$dropin")"
    printf '# Written by anyway-clock provision/06-ptp-services.sh from SERVE_ARGS.\n[Service]\nExecStart=\nExecStart=%s %s\n' \
        "$base" "$SERVE_ARGS" > "$dropin"
    log "serve options: $SERVE_ARGS"
else
    rm -f "$dropin"
fi
systemctl daemon-reload
systemctl enable "${units[@]/%/.service}" chrony.service >/dev/null

if "$(dirname "$0")/04-nic-check.sh" >/dev/null 2>&1; then
    after="$(fingerprint)"
    stopped=0
    for u in "${units[@]}"; do
        systemctl is-active --quiet "$u.service" || stopped=1
    done
    if [ "$before" != "$after" ] || [ "$stopped" -eq 1 ]; then
        systemctl restart "${units[@]/%/.service}"
        log "services (re)started: ${units[*]} (domain from $ETC_DIR/clock.toml)"
    else
        log "nothing changed: services left running"
    fi
    if [ "$chrony_changed" -eq 1 ]; then systemctl restart chrony.service; fi
else
    warn "NIC check failed: services enabled but NOT started. Fix, then run again."
fi
