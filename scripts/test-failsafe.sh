#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Tests for contrib/failsafe/anyway-clock-failsafe against a stand-in pmc
# and systemctl: no root, no ptp4l. The stand-in pmc keeps ptp4l's
# GRANDMASTER_SETTINGS_NP in a file and answers GET and SET in pmc's own
# output form (as captured from linuxptp 4.4; see the fixtures' README).
set -euo pipefail
top="$(cd "$(dirname "$0")/.." && pwd)"
failsafe="$top/contrib/failsafe/anyway-clock-failsafe"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fails=0
ok()   { printf 'ok   %s\n' "$1"; }
bad()  { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
same() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: got '$2', want '$3'"; fi; }

if sh -n "$failsafe"; then ok "syntax"; else bad "syntax"; fi
if command -v shellcheck >/dev/null; then
    if shellcheck -s sh "$failsafe" && shellcheck "$0"; then ok shellcheck; else bad shellcheck; fi
else
    echo "skip shellcheck (not installed)"
fi

# The stand-in pmc. State: $FAKE_STATE (one "name value" a line).
# $FAKE_MODE: ok, silent (no answer at all), refuse (SET answered with an
# error status), deaf (SET answered, nothing changed).
cat > "$work/pmc" <<'SH'
#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_LOG"
# pmc -u -b 0 -d DOMAIN -s SOCKET -i CLIENT COMMAND
[ "$1" = -u ] && [ "$2" = -b ] && [ "$3" = 0 ] && [ "$4" = -d ] && [ "$6" = -s ] && [ "$8" = -i ] || exit 2
cmd="${10}"
verb="${cmd%% *}"
echo "sending: $verb GRANDMASTER_SETTINGS_NP"
[ "$FAKE_MODE" = silent ] && exit 0
if [ "$verb" = SET ]; then
    if [ "$FAKE_MODE" = refuse ]; then
        printf '\t0a0000.fffe.000001-0 seq 0 RESPONSE MANAGEMENT_ERROR_STATUS \n'
        exit 0
    fi
    if [ "$FAKE_MODE" != deaf ]; then
        # shellcheck disable=SC2086
        set -- ${cmd#SET GRANDMASTER_SETTINGS_NP }
        : > "$FAKE_STATE"
        while [ $# -ge 2 ]; do printf '%s %s\n' "$1" "$2" >> "$FAKE_STATE"; shift 2; done
    fi
fi
printf '\t0a0000.fffe.000001-0 seq 0 RESPONSE MANAGEMENT GRANDMASTER_SETTINGS_NP \n'
while read -r k v; do printf '\t\t%-23s %s\n' "$k" "$v"; done < "$FAKE_STATE"
SH
cat > "$work/systemctl" <<'SH'
#!/bin/sh
# ptp4l's main PID is in $FAKE_PID_FILE; a restart gives it a new one.
case "$1" in
    show) cat "$FAKE_PID_FILE"; exit 0 ;;
esac
printf '%s\n' "$*" >> "$FAKE_SYSTEMCTL_LOG"
[ "$1" = is-active ] && [ "${FAKE_PTP4L_ACTIVE:-yes}" != yes ] && exit 3
[ "$1" = try-restart ] && echo $(($(cat "$FAKE_PID_FILE") + 1)) > "$FAKE_PID_FILE"
exit 0
SH
chmod +x "$work/pmc" "$work/systemctl"

cat > "$work/ptp4l.conf" <<'CONF'
# Rendered by anyway-clock from its settings file.
[global]
domainNumber              110
priority1                 255
offsetScaledLogVariance   0x3BFA
uds_address               WORK/run/ptp4l
uds_ro_address            WORK/run/ptp4l-ro

[eth1]
CONF
sed -i "s#WORK#$work#" "$work/ptp4l.conf"
mkdir -p "$work/run"

export FAKE_LOG="$work/pmc.log" FAKE_STATE="$work/state" FAKE_SYSTEMCTL_LOG="$work/systemctl.log"
export ANYWAY_PMC="$work/pmc" ANYWAY_SYSTEMCTL="$work/systemctl" ANYWAY_PTP4L_CONF="$work/ptp4l.conf"
export ANYWAY_HEARTBEAT="$work/heartbeat" ANYWAY_UPTIME="$work/uptime"
export ANYWAY_FAILSAFE_MARK="$work/state-dir/failsafe-restarted" FAKE_PID_FILE="$work/ptp4l.pid"

locked() {
    cat > "$FAKE_STATE" <<'STATE'
clockClass 6
clockAccuracy 0x21
offsetScaledLogVariance 0x3bfa
currentUtcOffset 37
leap61 0
leap59 0
currentUtcOffsetValid 1
ptpTimescale 1
timeTraceable 1
frequencyTraceable 1
timeSource 0x20
STATE
}
fresh_start() {
    cat > "$FAKE_STATE" <<'STATE'
clockClass 248
clockAccuracy 0xfe
offsetScaledLogVariance 0x3bfa
currentUtcOffset 37
leap61 0
leap59 0
currentUtcOffsetValid 0
ptpTimescale 0
timeTraceable 0
frequencyTraceable 0
timeSource 0xa0
STATE
}
reset() {
    : > "$FAKE_LOG"; : > "$FAKE_SYSTEMCTL_LOG"
    rm -f "$ANYWAY_HEARTBEAT" "$ANYWAY_FAILSAFE_MARK"
    echo 4000 > "$FAKE_PID_FILE"
    echo "1000.50 8000.00" > "$ANYWAY_UPTIME"
    export FAKE_MODE=ok FAKE_PTP4L_ACTIVE=yes
}
class()    { awk '$1 == "clockClass" { print $2 }' "$FAKE_STATE"; }
sets()     { grep -c ' SET GRANDMASTER_SETTINGS_NP' "$FAKE_LOG" || true; }
restarts() { grep -c '^try-restart anyway-ptp4l.service$' "$FAKE_SYSTEMCTL_LOG" || true; }
# ANYWAY_TEST_SH names the shell to run the script with (dash, say);
# unset, its own #!/bin/sh.
run()      { ${ANYWAY_TEST_SH:+"$ANYWAY_TEST_SH"} "$failsafe" "$@" 2> "$work/err"; }

want_set='SET GRANDMASTER_SETTINGS_NP clockClass 248 clockAccuracy 0xfe offsetScaledLogVariance 0x3BFA currentUtcOffset 37 leap61 0 leap59 0 currentUtcOffsetValid 0 ptpTimescale 0 timeTraceable 0 frequencyTraceable 0 timeSource 0xa0'

# --- stop: serve has just stopped (by hand, a crash, a config it refused).
reset; locked
run stop; rc=$?
same "stop: exit 0" "$rc" 0
same "stop: class 6 becomes 248" "$(class)" 248
same "stop: the whole set is the starting one" \
    "$(grep -c "^-u -b 0 -d 110 -s $work/run/ptp4l -i $work/run/anyway-clock-failsafe\.[0-9]* $want_set\$" "$FAKE_LOG")" 1
same "stop: nothing traceable, no valid offset, arbitrary timescale" \
    "$(tr '\n' ' ' < "$FAKE_STATE" | grep -c 'currentUtcOffsetValid 0 ptpTimescale 0 timeTraceable 0 frequencyTraceable 0 timeSource 0xa0')" 1
same "stop: ptp4l is not restarted when the SET is answered" "$(restarts)" 0
same "stop: it says what it did" "$(grep -c 'returned to class 248 (was class 6)' "$work/err")" 1
same "stop: no client socket is left" "$(find "$work/run" -name 'anyway-clock-failsafe.*' | wc -l)" 0

# A fresh heartbeat does not hold `stop` back: serve wrote it, then died.
reset; locked; echo "999 31" > "$ANYWAY_HEARTBEAT"
run stop
same "stop: a fresh heartbeat changes nothing" "$(class)" 248

# The crash loop: stop runs every two seconds. One SET, then nothing.
reset; locked
run stop; run stop; run stop
same "crash loop: one SET for three stops" "$(sets)" 1
same "crash loop: three GETs" "$(grep -c ' GET GRANDMASTER_SETTINGS_NP' "$FAKE_LOG")" 3

# After a reboot: ptp4l at its starting values, no heartbeat yet.
reset; fresh_start
run check; rc=$?
same "reboot: nothing to do, exit 0" "$rc,$(sets),$(restarts)" "0,0,0"
same "reboot: nothing said" "$(wc -c < "$work/err")" 0

# --- check: the timer, every ten seconds.
reset; locked; echo "990 31" > "$ANYWAY_HEARTBEAT"
run check
same "check: a fresh heartbeat leaves class 6" "$(class),$(wc -l < "$FAKE_LOG")" "6,0"
reset; locked; echo "969 31" > "$ANYWAY_HEARTBEAT"
run check
same "check: the last second of the lease still stands" "$(class)" 6
reset; locked; echo "968 31" > "$ANYWAY_HEARTBEAT"
run check
same "check: a second past the lease, 248" "$(class)" 248
same "check: it says why" "$(grep -c 'no fresh heartbeat' "$work/err")" 1
reset; locked
run check
same "check: no heartbeat at all, 248" "$(class)" 248
# A heartbeat cannot grant itself a long lease, come from the future, or
# be anything but two numbers.
for hb in "500 99999" "2000 31" "-5 31" "990" "990 x" "" "990 31 7; rm -rf /" "0x3de 31" "99999999999999999999 31"; do
    reset; locked; printf '%s\n' "$hb" > "$ANYWAY_HEARTBEAT"
    run check
    same "check: heartbeat '$hb' is not fresh" "$(class)" 248
done
reset; locked; echo "930 90" > "$ANYWAY_HEARTBEAT"
run check
same "check: the longest lease (interval 60 s) stands for 90 s" "$(class)" 6
reset; locked; echo "1000 31" > "$ANYWAY_HEARTBEAT"; echo "garbage" > "$ANYWAY_UPTIME"
run check
same "check: time since boot not readable, 248" "$(class)" 248

# --- ptp4l will not be told: restart it (it starts at 248 from its config).
for mode in refuse deaf; do
    reset; locked; FAKE_MODE=$mode
    run stop; rc=$?
    same "$mode: ptp4l is restarted" "$(restarts)" 1
    same "$mode: exit 0 after the restart" "$rc" 0
done
reset; locked; FAKE_MODE=silent
run check
same "silent: a running ptp4l that does not answer is restarted" "$(restarts)" 1
reset; locked; FAKE_MODE=silent; FAKE_PTP4L_ACTIVE=no
run check
same "silent: a stopped ptp4l is left stopped" "$(restarts)" 0
same "silent, stopped: only asked whether it runs" "$(cat "$FAKE_SYSTEMCTL_LOG")" "is-active --quiet anyway-ptp4l.service"

# A ptp4l that never answers (pmc broken, say) is restarted once, not
# every 10 s, and not every 2 s under a crash-looping serve: the one this
# script started is at class 248 and, never answering, cannot have been
# given more.
reset; locked; FAKE_MODE=silent
run check; run check; run stop; run check
same "silent: one restart for the same ptp4l, however often asked" "$(restarts)" 1
# It answered serve since (a fresh heartbeat): the mark is void, and a
# later silence is a new one.
echo "990 31" > "$ANYWAY_HEARTBEAT"; run check
same "silent: a fresh heartbeat clears the mark" "$([ -e "$ANYWAY_FAILSAFE_MARK" ] && echo kept || echo cleared)" cleared
rm -f "$ANYWAY_HEARTBEAT"; run check
same "silent: silent again after serve was healthy, restarted again" "$(restarts)" 2
# Something else restarted ptp4l (a new main PID): not the one marked.
echo 5000 > "$FAKE_PID_FILE"; run check
same "silent: another ptp4l instance is restarted" "$(restarts)" 3
# It answered this script since: the mark is void.
FAKE_MODE=ok; fresh_start; run check; FAKE_MODE=silent; run check
same "silent: silent again after answering, restarted again" "$(restarts)" 4
# The mark cannot be kept (no folder to write): restart every time, the
# safe side.
reset; locked; FAKE_MODE=silent
ANYWAY_FAILSAFE_MARK=/proc/nonexistent/mark run check; ANYWAY_FAILSAFE_MARK=/proc/nonexistent/mark run check
same "silent: without a mark every check restarts" "$(restarts)" 2

# serve stopped: its heartbeat no longer speaks for anybody, so the next
# check acts at once (a ptp4l that was deaf to the stop hook, say).
reset; locked; echo "995 31" > "$ANYWAY_HEARTBEAT"; FAKE_MODE=silent
run stop
same "stop: the heartbeat is removed" "$([ -e "$ANYWAY_HEARTBEAT" ] && echo kept || echo removed)" removed
FAKE_MODE=ok; echo 4500 > "$FAKE_PID_FILE"; locked; run check
same "stop: the next check lowers a claim the stop hook could not" "$(class)" 248

# A missing or odd config: defaults, never a command built from its text.
reset; locked
# shellcheck disable=SC2016
printf '[global]\ndomainNumber 110; touch %s/pwned\nuds_address %s/run/ptp4l\noffsetScaledLogVariance $(touch %s/pwned)\n' "$work" "$work" "$work" > "$work/odd.conf"
ANYWAY_PTP4L_CONF="$work/odd.conf" run stop
same "odd config: nothing from it is run" "$([ -e "$work/pwned" ] && echo run || echo not)" not
same "odd config: the domain and variance fall back" "$(grep -c -- "-d 0 -s $work/run/ptp4l .* offsetScaledLogVariance 0xffff " "$FAKE_LOG")" 1

if "$failsafe" 2>/dev/null; then bad "no mode is an error"; else ok "no mode is an error"; fi
if "$failsafe" frobnicate 2>/dev/null; then bad "an unknown mode is an error"; else ok "an unknown mode is an error"; fi

if [ "$fails" -ne 0 ]; then
    echo "test-failsafe: $fails failed"
    exit 1
fi
echo "test-failsafe: all passed"
