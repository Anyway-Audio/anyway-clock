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
# Fingerprint of everything a service reads, before and after, so a re-run
# that changes nothing restarts nothing (a restart drops the grandmaster
# and starts it again at class 248). Without [aes70]: no service of this
# step reads it, and turning the face on must not stop the clock. Taken before
# the program is replaced: a new program is a change too.
fingerprint() {
    fingerprint_of /usr/local/bin/anyway-clock /usr/local/sbin/anyway-clock-failsafe \
        <(clock_without_aes70 "$ETC_DIR/clock.toml") "$ETC_DIR"/ptp4l.conf \
        "$ETC_DIR"/ts2phc.conf /etc/systemd/system/anyway-*.service \
        /etc/systemd/system/anyway-*.timer /etc/systemd/system/anyway-*.path \
        /etc/systemd/system/anyway-clock.service.d/*.conf
}
before="$(fingerprint)"

bin="$(anyway_clock_bin)" ||
    die "no anyway-clock program: use a release (docs/installing.md), or build it (cargo build --release --locked, or for aarch64 elsewhere) and set ANYWAY_CLOCK_BIN in site.env"
if [ "$(readlink -f "$bin")" != /usr/local/bin/anyway-clock ]; then
    install_if_changed 0755 "$bin" /usr/local/bin/anyway-clock && log "installed $bin as /usr/local/bin/anyway-clock"
fi
log "$(/usr/local/bin/anyway-clock version)"

install -d -m 0755 "$ETC_DIR"
tmp="$(mktemp)"
tmp2="$(mktemp)"
trap 'rm -f "$tmp" "$tmp2"' EXIT
clock_with_iface "$SITE_CLOCK" "$iface" "$tmp"

# chrony before 4.7 (Debian 13 has 4.6) takes only a device path for
# `refclock PHC`, and /dev/ptpN numbers follow the probe order. A udev link
# named after the port, keyed on the port's PCI address, is stable across
# boots; chrony waits for it.
if [ "$profile" = timehat ]; then
    pci="$(basename "$(readlink -f "/sys/class/net/$iface/device")")"
    link="/dev/ptp-$iface"
    rule=/etc/udev/rules.d/70-anyway-clock-phc.rules
    printf '# Written by anyway-clock provision/06-ptp-services.sh: a stable name\n# for the clock of %s (chrony.conf names it).\nSUBSYSTEM=="ptp", KERNELS=="%s", SYMLINK+="ptp-%s", TAG+="systemd"\n' \
        "$iface" "$pci" "$iface" > "$tmp2"
    if install_if_changed 0644 "$tmp2" "$rule"; then
        udevadm control --reload
        udevadm trigger --action=add --subsystem-match=ptp
        udevadm settle --timeout=10 || true
        log "udev: $link for the clock of $iface ($pci)"
    fi
    [ -e "$link" ] || warn "$link is missing; chrony cannot read the card's clock until it exists"
    unit="$(systemd-escape --path "$link").device"
    printf '# Written by anyway-clock provision/06-ptp-services.sh.\n[Unit]\nWants=%s\nAfter=%s\n\n[Service]\nRestart=on-failure\nRestartSec=5\n' \
        "$unit" "$unit" > "$tmp2"
    install_if_changed 0644 "$tmp2" /etc/systemd/system/chrony.service.d/10-anyway-clock-phc.conf &&
        log "chrony waits for $link"
    cp "$tmp" "$tmp2"
    clock_with_phc "$tmp2" "$link" "$tmp"
fi
# A Pi's own port: its PTP filter left the requests of PTP 2.1 followers
# without a timestamp, and ptp4l does not answer those. Every packet is
# stamped instead, where the port can.
if [ "$profile" = plain-pi ] && ethtool -T "$iface" | stamps_all; then
    cp "$tmp" "$tmp2"
    clock_with_key "$tmp2" linuxptp stamp_all true "$tmp"
fi
# Checked before it is installed: a bad file stops here, and the one the
# services read stays.
/usr/local/bin/anyway-clock config --config "$tmp" >/dev/null
install_if_changed 0644 "$tmp" "$ETC_DIR/clock.toml" && log "settings installed: $ETC_DIR/clock.toml"
/usr/local/bin/anyway-clock config --config "$ETC_DIR/clock.toml" --out "$ETC_DIR"

# chrony.conf is a whole file (servers, drift file, step rule): it replaces
# the image's, which is kept once as .anyway-clock.orig.
if [ -f /etc/chrony/chrony.conf ] && [ ! -f /etc/chrony/chrony.conf.anyway-clock.orig ]; then
    cp -p /etc/chrony/chrony.conf /etc/chrony/chrony.conf.anyway-clock.orig
fi
chrony_changed=0
install_if_changed 0644 "$ETC_DIR/chrony.conf" /etc/chrony/chrony.conf && chrony_changed=1

# The user `serve` runs as, and the group ptp4l's read-write socket is
# open to. Before the units: they name both.
install_if_changed 0644 "$REPO_ROOT/contrib/sysusers.d/anyway-clock.conf" /etc/sysusers.d/anyway-clock.conf &&
    log "sysusers: anyway-clock"
systemd-sysusers /etc/sysusers.d/anyway-clock.conf
if ! getent passwd anyway-clock >/dev/null || ! getent group anyway-clock >/dev/null; then
    die "the user and group anyway-clock were not made (systemd-sysusers)"
fi

# The fail-safe: class 248 whenever serve is not running and healthy. A
# shell script on purpose: it works with a bad anyway-clock or clock.toml.
install_if_changed 0755 "$REPO_ROOT/contrib/failsafe/anyway-clock-failsafe" /usr/local/sbin/anyway-clock-failsafe &&
    log "fail-safe installed: /usr/local/sbin/anyway-clock-failsafe"
if [ "$profile" = timehat ]; then
    install_if_changed 0755 "$REPO_ROOT/contrib/pulse-guard/anyway-clock-pulse-guard" /usr/local/sbin/anyway-clock-pulse-guard &&
        log "pulse guard installed: /usr/local/sbin/anyway-clock-pulse-guard"
fi

units=(anyway-ptp4l anyway-clock)
[ "$profile" = timehat ] && units=(anyway-ts2phc "${units[@]}")
for u in "${units[@]}"; do
    install -m 0644 "$UNITS/$u.service" "/etc/systemd/system/$u.service"
done
# The guard's own units: its timer, and the helper that tells chronyd what
# serve asks for (serve is not root).
guard_units=(anyway-clock-failsafe.service anyway-clock-failsafe.timer
    anyway-clock-ntp-gate.service anyway-clock-ntp-gate.path)
guard_changed=0
for u in "${guard_units[@]}"; do
    install_if_changed 0644 "$UNITS/$u" "/etc/systemd/system/$u" && guard_changed=1
done

# timehat: ts2phc is started again when it runs and hears no pulse.
pulse_changed=0
if [ "$profile" = timehat ]; then
    for u in anyway-clock-pulse-guard.service anyway-clock-pulse-guard.timer; do
        install_if_changed 0644 "$UNITS/$u" "/etc/systemd/system/$u" && pulse_changed=1
    done
elif [ -e /etc/systemd/system/anyway-clock-pulse-guard.timer ]; then
    systemctl disable --now anyway-clock-pulse-guard.timer >/dev/null 2>&1 || true
    rm -f /etc/systemd/system/anyway-clock-pulse-guard.timer /etc/systemd/system/anyway-clock-pulse-guard.service
fi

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
# Serving NTP on timehat, chrony may select the card's clock only while
# GNSS is locked: serve asks, anyway-clock-ntp-gate tells chronyd, and the
# fail-safe takes it back when serve stops or dies. One more line for the
# case that the fail-safe script itself is gone or hangs: chronyd is told
# directly, first, when serve stops. (Only when serving: without the gate
# chrony uses the card as its own source and must keep it.) The stop
# hooks are listed again so that this one comes first.
gate=/etc/systemd/system/anyway-clock.service.d/20-ntp-gate.conf
if [ "$profile" = timehat ] && grep -qv '^[[:space:]]*\(#\|$\)' "$ETC_DIR/ntp-allow.txt" 2>/dev/null; then
    install -d -m 0755 "$(dirname "$gate")"
    printf '# Written by anyway-clock provision/06-ptp-services.sh: serving NTP, the\n# card is noselect whenever serve is not running, also without the\n# fail-safe script.\n[Service]\nExecStopPost=\nExecStopPost=-+/usr/bin/chronyc selectopts GNSS +noselect\nExecStopPost=-+/usr/local/sbin/anyway-clock-failsafe stop\n' > "$tmp2"
    install_if_changed 0644 "$tmp2" "$gate" && log "serving NTP: chrony gets noselect for the card whenever serve stops"
else
    rm -f "$gate"
fi
systemctl daemon-reload
systemctl enable "${units[@]/%/.service}" chrony.service \
    anyway-clock-failsafe.timer anyway-clock-ntp-gate.path >/dev/null
# `enable --now` and `start` leave a running unit on its old definition:
# restart the guard's when they changed, start them when they are not up.
if [ "$guard_changed" -eq 1 ]; then
    systemctl restart anyway-clock-failsafe.timer anyway-clock-ntp-gate.path
    log "fail-safe units (re)started"
else
    systemctl start anyway-clock-failsafe.timer anyway-clock-ntp-gate.path
fi
if [ "$profile" = timehat ]; then
    systemctl enable anyway-clock-pulse-guard.timer >/dev/null
    if [ "$pulse_changed" -eq 1 ]; then
        systemctl restart anyway-clock-pulse-guard.timer
    else
        systemctl start anyway-clock-pulse-guard.timer
    fi
fi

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
