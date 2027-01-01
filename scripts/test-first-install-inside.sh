#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Run by scripts/test-first-install.sh as root in a clean Debian 13
# container: provision/provision.sh for each profile on a system that has
# none of it yet, then again. /src is the repository (read-only),
# /bin-src/anyway-clock the program.
set -uo pipefail

fails=0
ok()  { echo "ok   $*"; }
bad() { echo "FAIL $*"; fails=$((fails + 1)); }
same() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: got '$2', want '$3'"; fi; }

export DEBIAN_FRONTEND=noninteractive
# The repository is read-only: work on a copy, as a checkout would be.
cp -a /src /work
install -m 0755 /bin-src/anyway-clock /usr/local/bin/anyway-clock.test
# The tools the steps need that the image lacks, and the stand-ins for what
# needs systemd or the hardware.
apt-get update -qq >/dev/null 2>&1
apt-get install -y -qq --no-install-recommends systemd openssh-server procps >/var/log/apt-pre.log 2>&1 ||
    { echo "apt-get install failed:"; tail -n 20 /var/log/apt-pre.log; exit 2; }
stub=/usr/local/bin
for c in systemctl hostnamectl udevadm; do
    # shellcheck disable=SC2016
    printf '#!/bin/sh\necho "%s $*" >> /var/log/stubs.log\n[ "$1" = show ] && echo 0\n[ "$1" = is-active ] && exit 3\nexit 0\n' "$c" > "$stub/$c"
    chmod +x "$stub/$c"
done
useradd -m admin

# Before anything: the facts a first installation meets.
if [ ! -e /etc/anyway-clock ] && [ ! -e /etc/systemd/system/anyway-clock.service ] && [ ! -e /etc/chrony ]; then
    ok "a system with none of it"
else
    bad "the container is not clean"
fi

# The steps to run: all of them, or (the TimeHAT's overlay and driver steps
# need a Raspberry Pi) the services and the recorder only.
run_profile() {
    local profile="$1" steps="${2:-}" site="/site-$1"
    mkdir -p "$site"
    cat > "$site/site.env" <<ENV
CLOCK_HOSTNAME=test-clock
ADMIN_USER=admin
ADMIN_SSH_PUBKEY="ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOnotarealkeyonlyforthistest0000000000000 test"
PTP_ADDR_CIDR=192.0.2.10/24
NET_APPLY=no
ANYWAY_CLOCK_BIN=/usr/local/bin/anyway-clock.test
ENV
    sed 's/^interface = .*/interface = "eth0"/' "/work/examples/$profile.toml" > "$site/clock.toml"
    export ANYWAY_SITE_DIR="$site"
    local out rc run=(/work/provision/provision.sh)
    if [ -n "$steps" ]; then run=(bash -c "for s in $steps; do /work/provision/\$s.sh || exit 1; done"); fi
    out="$("${run[@]}" 2>&1)" && rc=0 || rc=$?
    same "$profile: the first run ends well" "$rc" 0
    [ "$rc" -eq 0 ] || echo "$out" | tail -n 25 | sed "s/^/    [$profile] /"
    out="$("${run[@]}" 2>&1)" && rc=0 || rc=$?
    [ "$rc" -eq 0 ] || echo "$out" | tail -n 25 | sed "s/^/    [$profile, second run] /"
    same "$profile: the second run ends well" "$rc" 0
}

run_profile plain-pi
first_conf="$(cat /etc/chrony/chrony.conf)"
there=0
for f in /etc/anyway-clock/clock.toml /etc/anyway-clock/chrony.conf /usr/local/sbin/anyway-clock-failsafe /etc/systemd/system/anyway-clock.service; do
    [ -e "$f" ] && there=$((there + 1))
done
same "the clock's own files are there" "$there" 4
if getent passwd anyway-clock >/dev/null && getent group anyway-clock >/dev/null; then
    ok "the user and group are made"
else
    bad "the user and group are made"
fi

# Debian 13: no right/ zones, chrony 4.6 with leapseclist.
same "tzdata has no right/ zones" "$([ -e /usr/share/zoneinfo/right/UTC ] && echo there || echo none)" none
same "chrony.conf reads the leap-seconds list" \
    "$(grep -c '^leapseclist /usr/share/zoneinfo/leap-seconds.list$' /etc/chrony/chrony.conf)" 1
same "chrony.conf has no leapsectz" "$(grep -c '^leapsectz' /etc/chrony/chrony.conf)" 0
if chronyd -p -f /etc/chrony/chrony.conf >/tmp/chrony-parsed 2>&1; then
    ok "chronyd accepts chrony.conf"
else
    bad "chronyd refuses chrony.conf: $(head -n 3 /tmp/chrony-parsed)"
fi
same "the second run left chrony.conf alone" "$(cat /etc/chrony/chrony.conf)" "$first_conf"

run_profile timehat '06-ptp-services 07-monitoring'
same "timehat: chrony.conf has the card's clock and the list" \
    "$(grep -c '^refclock PHC .* tai refid GNSS\|^leapseclist /usr/share/zoneinfo/leap-seconds.list$' /etc/chrony/chrony.conf)" 2
if chronyd -p -f /etc/chrony/chrony.conf >/tmp/chrony-parsed 2>&1; then
    ok "timehat: chronyd accepts chrony.conf"
else
    bad "timehat: chronyd refuses chrony.conf: $(head -n 3 /tmp/chrony-parsed)"
fi
out="$(/usr/local/bin/anyway-clock.test status --config /etc/anyway-clock/clock.toml 2>&1)" || true
if echo "$out" | grep -q 'no leap seconds known'; then
    bad "status: leap seconds are known after a first installation"
else
    ok "status: nothing about leap seconds after a first installation"
fi
# An old chrony.conf (leapsectz of a zone this tzdata does not have) in
# place of ours: status says why the card's clock is not used.
cp /etc/chrony/chrony.conf /tmp/chrony.conf.good
mkdir -p /old
printf 'pool pool.ntp.org iburst\nleapsectz right/UTC\n' > /etc/chrony/chrony.conf
out="$(/usr/local/bin/anyway-clock.test status --config /etc/anyway-clock/clock.toml 2>&1)" || true
while IFS= read -r line; do echo "    [old chrony.conf] $line"; done <<< "$out"
if echo "$out" | grep -E '^(WARN|FAIL) +system clock .*does not use the card.s clock .*no leap seconds known \(/usr/share/zoneinfo/right/UTC is missing\)' >/dev/null; then
    ok "status: chrony without leap seconds is not a pass, with the reason"
else
    bad "status: no warning for chrony without leap seconds"
fi
cp /tmp/chrony.conf.good /etc/chrony/chrony.conf

if [ "$fails" -ne 0 ]; then
    echo "test-first-install: $fails failed"
    exit 1
fi
echo "test-first-install: all passed"
