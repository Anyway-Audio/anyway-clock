#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Unattended security updates (no automatic reboot) and SSH by key only.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
require_root
load_site_env

install -m 0644 "$FILES/unattended-upgrades.conf" /etc/apt/apt.conf.d/52anyway-clock-unattended
systemctl enable --now unattended-upgrades.service >/dev/null 2>&1 || true
log "unattended security updates on; no automatic reboot; kernel and firmware held (the patched igc is built per kernel)"

# SSH by key only. Lockout guard: install the key first, and leave password
# login alone unless the admin account's authorized_keys really has it.
is_placeholder "${ADMIN_USER:-}"       && die "set ADMIN_USER in site.env"
is_placeholder "${ADMIN_SSH_PUBKEY:-}" && die "set ADMIN_SSH_PUBKEY in site.env (a public key line)"
id "$ADMIN_USER" >/dev/null 2>&1 || die "user $ADMIN_USER does not exist"
case "$ADMIN_SSH_PUBKEY" in
    ssh-ed25519\ *|ssh-rsa\ *|ecdsa-sha2-*|sk-ssh-ed25519@*\ *|sk-ecdsa-sha2-*) ;;
    *) die "ADMIN_SSH_PUBKEY does not look like a public key line" ;;
esac
home="$(getent passwd "$ADMIN_USER" | cut -d: -f6)"
install -d -m 0700 -o "$ADMIN_USER" -g "$(id -gn "$ADMIN_USER")" "$home/.ssh"
ak="$home/.ssh/authorized_keys"
touch "$ak"
grep -qxF "$ADMIN_SSH_PUBKEY" "$ak" || printf '%s\n' "$ADMIN_SSH_PUBKEY" >> "$ak"
chown "$ADMIN_USER:$(id -gn "$ADMIN_USER")" "$ak"
chmod 0600 "$ak"
grep -qxF "$ADMIN_SSH_PUBKEY" "$ak" || die "key not installed; leaving password login alone"

install -d -m 0755 /etc/ssh/sshd_config.d
install -m 0644 "$FILES/sshd-keys-only.conf" /etc/ssh/sshd_config.d/10-anyway-clock.conf
if sshd -t; then
    systemctl reload ssh.service 2>/dev/null || systemctl reload sshd.service
    log "SSH: keys only. Keep this session open and try a second login before closing it."
else
    rm -f /etc/ssh/sshd_config.d/10-anyway-clock.conf
    die "sshd -t failed; reverted"
fi
