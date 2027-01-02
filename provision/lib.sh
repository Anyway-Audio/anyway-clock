#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Shared helpers for the provisioning steps. Source it; do not run it.
# shellcheck shell=bash

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# The site folder: site.env (this machine's account, key, address, driver)
# and clock.toml (anyway-clock's settings). Not part of this repository:
# copy provision/site.example.env and examples/<profile>.toml into it.
SITE_DIR="${ANYWAY_SITE_DIR:-${REPO_ROOT}/site}"
SITE_ENV="${SITE_DIR}/site.env"
SITE_CLOCK="${SITE_DIR}/clock.toml"
# Used by the scripts that source this file.
# shellcheck disable=SC2034
FILES="${REPO_ROOT}/provision/files"
# shellcheck disable=SC2034
UNITS="${REPO_ROOT}/contrib/systemd"
# shellcheck disable=SC2034
ETC_DIR=/etc/anyway-clock
RUN_DIR=/run/anyway-clock-provision

log()  { printf '[%s] %s\n' "$(basename "$0")" "$*"; }
warn() { printf '[%s] WARNING: %s\n' "$(basename "$0")" "$*" >&2; }
die()  { printf '[%s] ERROR: %s\n' "$(basename "$0")" "$*" >&2; exit 1; }

require_root() { [ "$(id -u)" -eq 0 ] || die "run as root (sudo)"; }

load_site_env() {
    [ -r "$SITE_ENV" ] || die "missing $SITE_ENV (copy provision/site.example.env there)"
    [ -r "$SITE_CLOCK" ] || die "missing $SITE_CLOCK (copy examples/timehat.toml or examples/plain-pi.toml there)"
    # shellcheck disable=SC1090
    . "$SITE_ENV"
}

# A host name label: lower-case letters, digits and hyphens, 1 to 63, not
# starting or ending with a hyphen (RFC 1123 2.1). Anything else is
# refused before it reaches hostnamectl, /etc/hosts or a sed expression.
valid_hostname() {
    case "$1" in
        '' | -* | *- | *[!a-z0-9-]*) return 1 ;;
    esac
    [ "${#1}" -le 63 ]
}

# True when a value is unset, empty or still the CHANGEME placeholder.
is_placeholder() { [ -z "${1:-}" ] || [ "${1:-}" = "CHANGEME" ]; }

# A top-level string key of clock.toml (before the first [table]), or
# nothing. Enough for `profile` and `interface`; anyway-clock itself reads
# the file in full.
clock_key() {
    awk -v k="$1" -v q="'" '
        /^[[:space:]]*\[/ { exit }
        $0 ~ "^[[:space:]]*" k "[[:space:]]*=" {
            v = $0
            sub(/^[^=]*=[[:space:]]*/, "", v)
            sub(/[[:space:]]*#.*$/, "", v)
            gsub("^[\"" q "]|[\"" q "]$", "", v)
            print v
            exit
        }' "$SITE_CLOCK"
}

# timehat or plain-pi.
site_profile() {
    local p
    p="$(clock_key profile)"
    case "$p" in
        timehat|plain-pi) printf '%s\n' "$p" ;;
        *) die "profile '${p}' in $SITE_CLOCK: timehat or plain-pi" ;;
    esac
}

# The PTP interface. `interface = "auto"` in clock.toml means the one bound
# to the igc driver (the TimeHAT's i226); provisioning writes the name it
# finds into the installed copy.
resolve_iface() {
    local want p n
    want="$(clock_key interface)"
    if [ -n "$want" ] && [ "$want" != "auto" ]; then
        printf '%s\n' "$want"
        return 0
    fi
    for p in "${SYS_CLASS_NET:-/sys/class/net}"/*; do
        n="$(basename "$p")"
        if [ -L "$p/device/driver" ] && [ "$(basename "$(readlink -f "$p/device/driver")")" = "igc" ]; then
            printf '%s\n' "$n"
            return 0
        fi
    done
    return 1
}

# Write clock.toml with `interface = "auto"` replaced by a real name.
clock_with_iface() {
    local src="$1" iface="$2" dst="$3"
    awk -v i="$iface" '
        !done && /^[[:space:]]*\[/ { done = 1 }
        !done && /^[[:space:]]*interface[[:space:]]*=[[:space:]]*"auto"/ {
            print "interface = \"" i "\"   # auto: found by provisioning"
            done = 1
            next
        }
        { print }' "$src" > "$dst"
}

# The PTP hardware clock index in `ethtool -T` output (stdin), or nothing.
# ethtool before 6.12 or so prints "PTP Hardware Clock: 1"; newer ones
# (6.14 on Debian 13) print "Hardware timestamp provider index: 1".
phc_index() {
    awk -F': *' '
        /^[[:space:]]*(PTP Hardware Clock|Hardware timestamp provider index):/ {
            v = $2
            sub(/[[:space:]]+$/, "", v)
            if (v ~ /^[0-9]+$/) print v
            exit
        }'
}

# clock.toml ($1) with `KEY = VALUE` ($3, $4) in its table [$2], unless it
# names the key there already, written to $5.
clock_with_key() {
    awk -v t="$2" -v k="$3" -v v="$4" '
        function emit() { print k " = " v "   # added by provisioning"; done = 1 }
        /^[[:space:]]*\[/ {
            if (inc && !has && !done) emit()
            inc = ($0 ~ ("^[[:space:]]*\\[[[:space:]]*" t "[[:space:]]*\\][[:space:]]*(#.*)?$"))
            seen = seen || inc
        }
        inc && $0 ~ ("^[[:space:]]*" k "[[:space:]]*=") { has = 1 }
        { print }
        END {
            if (inc && !has && !done) emit()
            else if (!seen) { print ""; print "[" t "]"; emit() }
        }' "$1" > "$5"
}

# Chrony before 4.7 takes only a device path for `refclock PHC`.
clock_with_phc() { clock_with_key "$1" chrony phc "\"$2\"" "$3"; }

# Whether `ethtool -T` (stdin) says the port can stamp every packet it
# receives: the receive filter "all". A CM4's port cannot.
stamps_all() {
    awk '/Receive Filter Modes/ { f = 1; next }
         /^[^[:space:]]/ { f = 0 }
         f && $1 == "all" { found = 1 }
         END { exit !found }'
}

# The firewall with its PTP manager sets filled: nftables.conf ($1) with
# the addresses or prefixes in $2 (spaces or commas between them) written
# to $3. IPv4 and IPv6 go to their own sets. Fails, writing nothing, on a
# value that is not an address or prefix.
nft_with_managers() {
    local src="$1" list="$2" dst="$3" a v4="" v6="" mgrs=()
    IFS=', ' read -r -a mgrs <<< "$list"
    for a in "${mgrs[@]}"; do
        [ -n "$a" ] || continue
        if [[ "$a" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}(/[0-9]{1,2})?$ ]]; then
            v4="${v4:+$v4, }$a"
        elif [[ "$a" =~ ^[0-9A-Fa-f:]*:[0-9A-Fa-f:.]*(/[0-9]{1,3})?$ ]]; then
            v6="${v6:+$v6, }$a"
        else
            warn "PTP_MANAGERS: '$a' is not an IPv4 or IPv6 address or prefix"
            return 1
        fi
    done
    awk -v v4="$v4" -v v6="$v6" '
        /^[[:space:]]*# @PTP_MANAGERS4@$/ { if (v4 != "") { sub(/# @PTP_MANAGERS4@/, "elements = { " v4 " }") } }
        /^[[:space:]]*# @PTP_MANAGERS6@$/ { if (v6 != "") { sub(/# @PTP_MANAGERS6@/, "elements = { " v6 " }") } }
        { print }' "$src" > "$dst"
}

# The firewall's NTP client sets filled: nftables.conf ($1) with the
# addresses or prefixes in $2 (spaces, commas or newlines between them)
# written to $3, IPv4 and IPv6 to their own sets. Fails, writing nothing,
# on a value that is not an address or prefix. Empty: NTP stays closed.
nft_with_ntp_clients() {
    local src="$1" list="$2" dst="$3" a v4="" v6="" nets=()
    IFS=$', \n' read -r -d '' -a nets <<< "$list" || true
    for a in "${nets[@]}"; do
        [ -n "$a" ] || continue
        if [[ "$a" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}(/[0-9]{1,2})?$ ]]; then
            v4="${v4:+$v4, }$a"
        elif [[ "$a" =~ ^[0-9A-Fa-f:]*:[0-9A-Fa-f:.]*(/[0-9]{1,3})?$ ]]; then
            v6="${v6:+$v6, }$a"
        else
            warn "NTP clients: '$a' is not an IPv4 or IPv6 address or prefix"
            return 1
        fi
    done
    awk -v v4="$v4" -v v6="$v6" '
        /^[[:space:]]*# @NTP_CLIENTS4@$/ { if (v4 != "") { sub(/# @NTP_CLIENTS4@/, "elements = { " v4 " }") } }
        /^[[:space:]]*# @NTP_CLIENTS6@$/ { if (v6 != "") { sub(/# @NTP_CLIENTS6@/, "elements = { " v6 " }") } }
        { print }' "$src" > "$dst"
}

# The NTP client networks clock.toml serves, one a line: rendered by the
# anyway-clock program ($1) from the settings ($2), its ntp-allow.txt
# without comments. Prints nothing, and fails, when the program cannot
# render them (none yet, or one older than [ntp]): NTP then stays closed.
ntp_clients_from_clock() {
    local bin="$1" clock="$2" dir rc=0
    dir="$(mktemp -d)"
    if "$bin" config --config "$clock" --out "$dir" >/dev/null 2>&1 && [ -f "$dir/ntp-allow.txt" ]; then
        grep -v '^[[:space:]]*#' "$dir/ntp-allow.txt" | grep -v '^[[:space:]]*$' || true
    else
        rc=1
    fi
    rm -rf "$dir"
    return "$rc"
}

# Whether clock.toml ($1) turns the AES70 face on: `enabled = true` in its
# [aes70] section.
aes70_enabled() {
    awk '
        /^[[:space:]]*\[/ { inside = ($0 ~ /^[[:space:]]*\[aes70\][[:space:]]*(#.*)?$/) }
        inside && /^[[:space:]]*enabled[[:space:]]*=[[:space:]]*true[[:space:]]*(#.*)?$/ { on = 1 }
        END { exit !on }' "$1"
}

# clock.toml ($1) without its [aes70] section, comments and empty lines:
# what the clock's own services read.
clock_without_aes70() {
    [ -r "$1" ] || return 0
    awk '
        /^[[:space:]]*(#.*)?$/ { next }
        /^[[:space:]]*\[/ { inside = ($0 ~ /^[[:space:]]*\[aes70\][[:space:]]*(#.*)?$/) }
        !inside { print }' "$1"
}

# nftables.conf ($1) to $2 with the AES70 ports open, in place of the
# template's "# @AES70@" line: to private and link-local source addresses
# (RFC 1918, RFC 3927) only. The program itself narrows that to the subnets
# the machine is in.
nft_with_aes70() {
    awk '
        /^[[:space:]]*# @AES70@$/ {
            sub(/# @AES70@/, "")
            print $0 "tcp dport { 65000, 65001 } ip saddr { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16 } ct state new accept"
            next
        }
        { print }' "$1" > "$2"
}

# The anyway-clock program: ANYWAY_CLOCK_BIN from site.env, else a release
# build in this repository, else the one of an unpacked release, else one on
# PATH.
anyway_clock_bin() {
    local b
    for b in "${ANYWAY_CLOCK_BIN:-}" "${REPO_ROOT}/target/release/anyway-clock" "${REPO_ROOT}/anyway-clock" "$(command -v anyway-clock 2>/dev/null || true)"; do
        if [ -n "$b" ] && [ -x "$b" ]; then
            printf '%s\n' "$b"
            return 0
        fi
    done
    return 1
}

# Write a marked block into a file, replacing any earlier copy (idempotent).
# Returns 0 when the file changed, 1 when it was already so.
set_block() {
    local file="$1" tag="$2" body="$3" begin end tmp
    begin="# BEGIN anyway-clock ${tag}"
    end="# END anyway-clock ${tag}"
    tmp="$(mktemp)"
    if [ -f "$file" ]; then
        awk -v b="$begin" -v e="$end" '$0==b{skip=1;next} $0==e{skip=0;next} !skip' "$file" > "$tmp"
    fi
    printf '%s\n%s\n%s\n' "$begin" "$body" "$end" >> "$tmp"
    if ! cmp -s "$tmp" "$file" 2>/dev/null; then
        cp "$tmp" "$file"
        rm -f "$tmp"
        return 0
    fi
    rm -f "$tmp"
    return 1
}

# Install a file only when it differs. Returns 0 when it changed.
install_if_changed() {
    local mode="$1" src="$2" dst="$3"
    if cmp -s "$src" "$dst" 2>/dev/null; then
        return 1
    fi
    install -D -m "$mode" "$src" "$dst"
}

# A fingerprint of the files named (and of the ones that are there): the
# same text, the same fingerprint. At the first installation none of them
# exists yet.
fingerprint_of() {
    # cat fails on the first one that is not there, and pipefail would end
    # the script on it: that is no failure here.
    { cat "$@" 2>/dev/null || true; } | sha256sum
}

# A marker so provision.sh can say a reboot is needed.
need_reboot() { mkdir -p "$RUN_DIR" && : > "$RUN_DIR/reboot-needed"; }

# True when the DKMS-built igc is installed for the running kernel and is
# what the system loads.
igc_patched() {
    local k f
    k="$(uname -r)"
    dkms status igc 2>/dev/null | grep -q "${k}.*installed" || return 1
    # The module the kernel loads must be the DKMS one (igc.ko, .ko.xz or
    # .ko.zst under updates/dkms).
    f="$(modinfo -k "$k" -n igc 2>/dev/null)" || return 1
    case "$f" in "/lib/modules/${k}/updates/dkms/igc.ko"*) return 0 ;; *) return 1 ;; esac
}
