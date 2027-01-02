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

scripts=("$top"/provision/*.sh "$top"/monitor/anyway-clock-record "$top"/scripts/test-firewall.sh "$top"/scripts/test-first-install.sh "$top"/scripts/test-first-install-inside.sh)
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

    # ethtool -T: the old line, the new one (ethtool 6.14), and none.
    same "phc_index, old ethtool" "$(printf 'Capabilities:\n\thardware-raw-clock\nPTP Hardware Clock: 1\n' | phc_index)" 1
    same "phc_index, new ethtool" "$(printf 'Capabilities:\n\thardware-raw-clock\nHardware timestamp provider index: 0\nHardware timestamp provider qualifier: Precise (IEEE 1588 quality)\n' | phc_index)" 0
    same "phc_index, no clock" "$(printf 'PTP Hardware Clock: none\n' | phc_index)" ""

    printf 'profile = "timehat"\n[chrony]\nservers = ["pool.ntp.org"]\n\n[linuxptp]\npmc = "/usr/sbin/pmc"\n' > "$work/c1.toml"
    clock_with_phc "$work/c1.toml" /dev/ptp-eth1 "$work/c1.out"
    same "clock_with_phc in [chrony]" "$(awk '/^\[chrony\]/{c=1;next} /^\[/{c=0} c && /^phc = "\/dev\/ptp-eth1"/{n++} END{print n+0}' "$work/c1.out")" 1
    same "clock_with_phc keeps the rest" "$(grep -c 'pmc = ' "$work/c1.out")" 1
    printf 'profile = "timehat"\n' > "$work/c2.toml"
    clock_with_phc "$work/c2.toml" /dev/ptp-eth1 "$work/c2.out"
    same "clock_with_phc adds [chrony]" "$(grep -c '^\[chrony\]$' "$work/c2.out"),$(grep -c '^phc = ' "$work/c2.out")" "1,1"
    printf '[chrony]\nphc = "/dev/ptp7"\n' > "$work/c3.toml"
    clock_with_phc "$work/c3.toml" /dev/ptp-eth1 "$work/c3.out"
    same "clock_with_phc keeps a stated phc" "$(cat "$work/c3.out")" "$(cat "$work/c3.toml")"

    printf '[linuxptp]\nstamp_all = false\n' > "$work/c4.toml"
    clock_with_key "$work/c4.toml" linuxptp stamp_all true "$work/c4.out"
    same "clock_with_key keeps a stated stamp_all" "$(cat "$work/c4.out")" "$(cat "$work/c4.toml")"
    clock_with_key "$work/c2.toml" linuxptp stamp_all true "$work/c5.out"
    same "clock_with_key adds [linuxptp]" "$(tail -2 "$work/c5.out")" "$(printf '[linuxptp]\nstamp_all = true   # added by provisioning')"
    printf '[ linuxptp ]\npmc = "pmc"\n' > "$work/c6.toml"
    clock_with_key "$work/c6.toml" linuxptp stamp_all true "$work/c6.out"
    same "clock_with_key knows a table with spaces in its brackets" "$(grep -c linuxptp "$work/c6.out"),$(grep -c '^stamp_all' "$work/c6.out")" "1,1"
    modes() { printf 'Hardware Transmit Timestamp Modes:\n\toff\n\ton\nHardware Receive Filter Modes:\n\tnone\n'; printf '\t%s\n' "$@"; }
    modes ptpv2-event all | stamps_all && ok "stamps_all: a port that can" || bad "stamps_all: a port that can"
    modes 'all                   (HWTSTAMP_FILTER_ALL)' | stamps_all && ok "stamps_all: an older ethtool's words" || bad "stamps_all: an older ethtool's words"
    modes ptpv2-event | stamps_all && bad "stamps_all: a port that cannot" || ok "stamps_all: a port that cannot"

    nf="$top/provision/files/nftables.conf"
    nft_with_managers "$nf" "192.0.2.20, 198.51.100.0/24 2001:db8::20" "$work/nft.conf"
    same "managers: IPv4 set" "$(grep -c 'elements = { 192.0.2.20, 198.51.100.0/24 }' "$work/nft.conf")" 1
    same "managers: IPv6 set" "$(grep -c 'elements = { 2001:db8::20 }' "$work/nft.conf")" 1
    same "managers: nothing else changes" "$(diff "$nf" "$work/nft.conf" | grep -c '^[<>]')" 4
    nft_with_managers "$nf" "" "$work/nft-none.conf"
    same "managers: none leaves the file as it is" "$(cmp -s "$nf" "$work/nft-none.conf" && echo same)" same
    for junk in "host.example" "192.0.2.1; flush ruleset" "*" "192.0.2.1}"; do
        if nft_with_managers "$nf" "$junk" "$work/nft-junk.conf" 2>/dev/null; then
            bad "managers: '$junk' is refused"
        else
            ok "managers: '$junk' is refused"
        fi
    done
    nft_with_ntp_clients "$nf" $'192.0.2.0/24\n198.51.100.7\n2001:db8::/32' "$work/nft-ntp.conf"
    same "ntp clients: IPv4 set" "$(grep -c 'elements = { 192.0.2.0/24, 198.51.100.7 }' "$work/nft-ntp.conf")" 1
    same "ntp clients: IPv6 set" "$(grep -c 'elements = { 2001:db8::/32 }' "$work/nft-ntp.conf")" 1
    same "ntp clients: nothing else changes" "$(diff "$nf" "$work/nft-ntp.conf" | grep -c '^[<>]')" 4
    nft_with_ntp_clients "$nf" "" "$work/nft-ntp-none.conf"
    same "ntp clients: none leaves NTP closed" "$(cmp -s "$nf" "$work/nft-ntp-none.conf" && echo same)" same
    for junk in "ntp.example" "192.0.2.0/24; flush ruleset" "192.0.2.1}"; do
        if nft_with_ntp_clients "$nf" "$junk" "$work/nft-junk.conf" 2>/dev/null; then
            bad "ntp clients: '$junk' is refused"
        else
            ok "ntp clients: '$junk' is refused"
        fi
    done
    # nft refuses overlapping intervals unless the set merges them (a
    # PTP_MANAGERS prefix and an address inside it, say).
    same "every interval set merges overlaps" "$(grep -c 'flags interval' "$nf"),$(grep -c '^[[:space:]]*auto-merge$' "$nf")" "4,4"
    same "UDP 123 only from the NTP client sets" \
        "$(grep -c 'udp dport 123' "$nf"),$(grep -c 'udp dport 123 ip6\? saddr @ntp_clients[46] accept' "$nf")" "2,2"
    # The AES70 face: its one setting, and what turning it on changes.
    printf 'profile = "timehat"\nenabled = true\n[ntp]\nserve = true\n[aes70] # the page\nname = "x"\nenabled = true # on\n[gnss]\nbaud = 1\n' > "$work/aes-on.toml"
    sed 's/^enabled = true # on/# enabled = true/' "$work/aes-on.toml" > "$work/aes-off.toml"
    if aes70_enabled "$work/aes-on.toml"; then ok "aes70: on"; else bad "aes70: on"; fi
    if aes70_enabled "$work/aes-off.toml"; then bad "aes70: off when commented out"; else ok "aes70: off when commented out"; fi
    for e in "$top"/examples/*.toml; do
        if aes70_enabled "$e"; then bad "aes70: off in $(basename "$e")"; else ok "aes70: off in $(basename "$e")"; fi
    done
    same "aes70: the clock's own settings are the same, on or off" \
        "$(clock_without_aes70 "$work/aes-on.toml")" "$(clock_without_aes70 "$work/aes-off.toml")"
    same "aes70: the other sections stay" "$(clock_without_aes70 "$work/aes-on.toml" | grep -c 'serve\|baud\|^enabled')" 3
    nft_with_aes70 "$nf" "$work/nft-aes70.conf"
    same "aes70: one rule, in place of its mark" "$(diff "$nf" "$work/nft-aes70.conf" | grep -c '^[<>]')" 2
    same "the ports are shut in the template" "$(grep -vc '^ *#' "$nf") $(grep -v '^ *#' "$nf" | grep -c 6500)" "$(grep -vc '^ *#' "$nf") 0"
    # The program renders ntp-allow.txt; a fake one stands in here.
    fake="$work/fake-anyway-clock"
    printf '#!/bin/sh\n# config --config FILE --out DIR\nmkdir -p "$5"; printf "# header\\n\\n192.0.2.0/24\\n2001:db8::/32\\n" > "$5/ntp-allow.txt"\n' > "$fake"
    chmod +x "$fake"
    same "ntp clients from the program" "$(ntp_clients_from_clock "$fake" "$site/clock.toml" | tr '\n' ' ')" "192.0.2.0/24 2001:db8::/32 "
    printf '#!/bin/sh\necho "unknown field ntp" >&2; exit 1\n' > "$fake"
    if out="$(ntp_clients_from_clock "$fake" "$site/clock.toml")"; then
        bad "ntp clients: a program that refuses the settings is a failure"
    else
        same "ntp clients: a program that refuses the settings gives none" "$out" ""
    fi
    same "the management rule matches messageType 13" \
        "$(grep -c 'iif != "lo" udp dport { 319, 320 } @th,68,4 13 jump ptp_management' "$nf")" 1

    # The first installation: none of the files is there, and the script
    # runs under pipefail (cat's failure ended 06 on the first run).
    # An upgrade must restart the services: the program is fingerprinted
    # before the new one takes its place.
    first="$(grep -nE '^before=|^ +install_if_changed 0755 "\$bin"' "$REPO_ROOT/provision/06-ptp-services.sh" | head -1)"
    case "$first" in
        *before=*) ok "the services' fingerprint is taken before the program is replaced" ;;
        *) bad "the services' fingerprint is taken before the program is replaced" ;;
    esac
    fp_none="$( (set -o pipefail; fingerprint_of "$work/none-1" "$work/none-d"/*.service) 2>&1 )" && rc=0 || rc=$?
    same "fingerprint of files that are not there: succeeds" "$rc" 0
    same "fingerprint of files that are not there: the empty one" "$fp_none" "$(printf '' | sha256sum)"
    printf 'a\n' > "$work/fp-a"
    printf 'b\n' > "$work/fp-b"
    fp_a="$(fingerprint_of "$work/fp-a" "$work/none-1")"
    if [ "$fp_a" != "$fp_none" ] && [ "$fp_a" = "$(fingerprint_of "$work/none-1" "$work/fp-a")" ] \
        && [ "$fp_a" != "$(fingerprint_of "$work/fp-a" "$work/fp-b")" ]; then
        ok "fingerprint changes with the files that are there"
    else
        bad "fingerprint changes with the files that are there"
    fi

    if is_placeholder CHANGEME && is_placeholder "" && ! is_placeholder x; then ok is_placeholder; else bad is_placeholder; fi

    for name in clock anyway-clock-1 a 0a "$(printf 'a%.0s' $(seq 63))"; do
        if valid_hostname "$name"; then ok "hostname '$name' is taken"; else bad "hostname '$name' is taken"; fi
    done
    for name in "" -clock clock- Clock "clock.example" "a b" 'x/;s/.*/pwned/' 'a\tb' "a&b" "$(printf 'a%.0s' $(seq 64))"; do
        if valid_hostname "$name"; then bad "hostname '$name' is refused"; else ok "hostname '$name' is refused"; fi
    done

    if ANYWAY_CLOCK_BIN="$work/none" PATH=/nonexistent REPO_ROOT="$work" anyway_clock_bin >/dev/null; then
        bad "anyway_clock_bin fails when there is none"
    else
        ok "anyway_clock_bin fails when there is none"
    fi
    mkdir -p "$work/release"
    printf '#!/bin/sh\n' >"$work/release/anyway-clock"
    chmod 755 "$work/release/anyway-clock"
    if [ "$(ANYWAY_CLOCK_BIN="" PATH=/nonexistent REPO_ROOT="$work/release" anyway_clock_bin)" = "$work/release/anyway-clock" ]; then
        ok "anyway_clock_bin takes the program of an unpacked release"
    else
        bad "anyway_clock_bin takes the program of an unpacked release"
    fi
    exit "$fails"
) || fails=$((fails + $?))

# The recorder, against a stand-in program.
cat > "$work/fake-clock" <<'SH'
#!/bin/sh
cat <<'OUT'
anyway-clock  profile timehat  interface eth1  domain 0
PTP       port leader, leading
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
    "rc=1 | PTP port leader, leading | Announces priority1 128 priority2 128, class 6, accuracy 0x22, variance 0xFFFF | Honest locked to GNSS: class 6, accuracy 0x22, variance 0xFFFF | WARN chrony not following the card's clock"

if [ "$fails" -ne 0 ]; then
    echo "test-provision: $fails failed"
    exit 1
fi
echo "test-provision: all passed"
