#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Tests for provision/ and monitor/ that need no root and no Pi: syntax,
# shellcheck when it is installed, and the helpers in provision/lib.sh.
set -euo pipefail
top="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fails=0
ok()   { printf 'ok   %s\n' "$1"; }
bad()  { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
same() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: got '$2', want '$3'"; fi; }

scripts=("$top"/provision/*.sh "$top"/monitor/anyway-clock-record)
for f in "${scripts[@]}"; do
    if bash -n "$f"; then ok "syntax $(basename "$f")"; else bad "syntax $(basename "$f")"; fi
done
if command -v shellcheck >/dev/null; then
    if shellcheck -x -P "$top/provision" "${scripts[@]}"; then ok shellcheck; else bad shellcheck; fi
else
    echo "skip shellcheck (not installed)"
fi

site="$work/site"
mkdir -p "$site"
: > "$site/site.env"
cat > "$site/clock.toml" <<'TOML'
# a comment
profile = "timehat"   # the hardware
interface = "auto"

[gnss]
interface = "not this one"
tty = "/dev/ttyAMA0"
TOML

(
    fails=0
    export ANYWAY_SITE_DIR="$site"
    # shellcheck source=../provision/lib.sh
    . "$top/provision/lib.sh"

    same "clock_key profile" "$(clock_key profile)" timehat
    same "site_profile" "$(site_profile)" timehat
    same "clock_key interface" "$(clock_key interface)" auto
    same "clock_key tty is not top-level" "$(clock_key tty)" ""

    printf "profile = 'plain-pi'\ninterface = 'eth0'\n" > "$work/single.toml"
    same "single quotes" "$(SITE_CLOCK="$work/single.toml" clock_key profile)" plain-pi
    same "a named interface is kept" "$(SITE_CLOCK="$work/single.toml" resolve_iface)" eth0

    printf 'profile = "rubidium"\ninterface = "eth0"\n' > "$work/badprofile.toml"
    if (SITE_CLOCK="$work/badprofile.toml" site_profile) 2>/dev/null; then
        bad "an unknown profile is refused"
    else
        ok "an unknown profile is refused"
    fi

    # A fake /sys/class/net: eth0 on another driver, eth1 on igc.
    net="$work/net"
    mkdir -p "$work/drivers/macb" "$work/drivers/igc" "$net/eth0/device" "$net/eth1/device" "$net/lo"
    ln -s "$work/drivers/macb" "$net/eth0/device/driver"
    ln -s "$work/drivers/igc" "$net/eth1/device/driver"
    same "auto finds the igc port" "$(SYS_CLASS_NET="$net" resolve_iface)" eth1
    rm "$net/eth1/device/driver"
    if SYS_CLASS_NET="$net" resolve_iface >/dev/null; then
        bad "auto without an igc port fails"
    else
        ok "auto without an igc port fails"
    fi

    clock_with_iface "$SITE_CLOCK" eth1 "$work/installed.toml"
    same "the installed copy names the port" "$(SITE_CLOCK="$work/installed.toml" clock_key interface)" eth1
    same "only the top-level interface changes" \
        "$(grep -c 'interface = "not this one"' "$work/installed.toml")" 1
    same "the rest is kept" "$(diff "$SITE_CLOCK" "$work/installed.toml" | grep -c '^[<>]')" 2

    f="$work/config.txt"
    printf 'arm_64bit=1\n' > "$f"
    if set_block "$f" timehat 'dtparam=pciex1'; then ok "set_block writes"; else bad "set_block writes"; fi
    if set_block "$f" timehat 'dtparam=pciex1'; then bad "set_block twice changes nothing"; else ok "set_block twice changes nothing"; fi
    set_block "$f" timehat 'dtparam=pciex1
enable_uart=1' || true
    same "set_block replaces its block" "$(grep -c 'BEGIN anyway-clock timehat' "$f"),$(grep -c '^enable_uart=1$' "$f"),$(head -1 "$f")" "1,1,arm_64bit=1"

    printf 'a\n' > "$work/src"
    if install_if_changed 0644 "$work/src" "$work/dst/x"; then ok "install_if_changed installs"; else bad "install_if_changed installs"; fi
    if install_if_changed 0644 "$work/src" "$work/dst/x"; then bad "install_if_changed twice"; else ok "install_if_changed twice"; fi

    if is_placeholder CHANGEME && is_placeholder "" && ! is_placeholder x; then ok is_placeholder; else bad is_placeholder; fi

    if ANYWAY_CLOCK_BIN="$work/none" PATH=/nonexistent REPO_ROOT="$work" anyway_clock_bin >/dev/null; then
        bad "anyway_clock_bin fails when there is none"
    else
        ok "anyway_clock_bin fails when there is none"
    fi
    exit "$fails"
) || fails=$((fails + $?))

# The recorder, against a stand-in program.
cat > "$work/fake-clock" <<'SH'
#!/bin/sh
cat <<'OUT'
anyway-clock  profile timehat  interface eth1  domain 0
PTP       port master, leading
Announces priority1 128 priority2 128, class 6, accuracy 0x22, variance 0xFFFF
Honest    locked to GNSS: class 6, accuracy 0x22, variance 0xFFFF
          class 6: locked to a primary reference; accuracy within 250 ns
Role      auto (lock for a pin: locked to GNSS)

PASS  ptp4l         leading
WARN  chrony        not following the card's clock
OUT
exit 1
SH
chmod +x "$work/fake-clock"
same "recorder line" "$(ANYWAY_CLOCK="$work/fake-clock" "$top/monitor/anyway-clock-record" --print)" \
    "rc=1 | PTP port master, leading | Announces priority1 128 priority2 128, class 6, accuracy 0x22, variance 0xFFFF | Honest locked to GNSS: class 6, accuracy 0x22, variance 0xFFFF | WARN chrony not following the card's clock"

if [ "$fails" -ne 0 ]; then
    echo "test-provision: $fails failed"
    exit 1
fi
echo "test-provision: all passed"
