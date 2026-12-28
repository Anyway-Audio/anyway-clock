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
echo pmc >> "$FAKE_ORDER"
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
# ptp4l's invocation is in $FAKE_ID_FILE; a restart gives it a new one,
# unless $FAKE_RESTART is "slow" (the job is queued and not yet done).
case "$1" in
    show) cat "$FAKE_ID_FILE"; exit 0 ;;
esac
printf '%s\n' "$*" >> "$FAKE_SYSTEMCTL_LOG"
[ "$1" = is-active ] && [ "${FAKE_PTP4L_ACTIVE:-yes}" != yes ] && exit 3
if [ "$1" = --no-block ] && [ "$2" = try-restart ] && [ "${FAKE_RESTART:-now}" = now ]; then
    echo $(($(cat "$FAKE_ID_FILE") + 1)) > "$FAKE_ID_FILE"
fi
exit 0
SH
# The stand-in chronyc. $FAKE_CHRONY holds the card's options as
# `selectdata` prints them ("N----" noselect, "-----" selectable);
# "down" when chronyd is not there.
cat > "$work/chronyc" <<'SH'
#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_CHRONYC_LOG"
echo chronyc >> "$FAKE_ORDER"
opts="$(cat "$FAKE_CHRONY")"
[ "$opts" = down ] && { echo "506 Cannot talk to daemon"; exit 1; }
case "$*" in
    selectdata)
        echo "S Name/IP Address        Auth COpts EOpts Last Score     Interval  Leap"
        echo "======================================================================="
        echo "M GNSS                      N $opts $opts    0   1.0    +0ns    +0ns  N"
        ;;
    "selectopts GNSS +noselect") echo "N----" > "$FAKE_CHRONY"; echo "200 OK" ;;
    "selectopts GNSS -noselect") echo "-----" > "$FAKE_CHRONY"; echo "200 OK" ;;
    # What chronyd follows: the card until its measurements are dropped.
    "-c -n tracking") if [ -e "$FAKE_CHRONY.follows" ]; then echo "474E5353,GNSS,1,"; else echo "00000000,,0,"; fi ;;
    "-m reset sources burst 4/8") rm -f "$FAKE_CHRONY.follows"; echo "200 OK" ;;
    *) exit 2 ;;
esac
SH
chmod +x "$work/pmc" "$work/systemctl" "$work/chronyc"
printf 'server pool.example iburst\nrefclock PHC /dev/ptp-eth1 poll 0 dpoll -2 tai refid GNSS prefer noselect\n' > "$work/chrony-gated.conf"
printf 'server pool.example iburst\nrefclock PHC /dev/ptp-eth1 poll 0 dpoll -2 tai refid GNSS prefer\n' > "$work/chrony-plain.conf"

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
export ANYWAY_FAILSAFE_MARK="$work/state-dir/restarted" FAKE_ID_FILE="$work/ptp4l.id"
export ANYWAY_RAISED="$work/raised" FAKE_ORDER="$work/order"
export ANYWAY_NTP_GATE="$work/ntp-gate" ANYWAY_CHRONYC="$work/chronyc" ANYWAY_CHRONY_CONF="$work/chrony-plain.conf"
export FAKE_CHRONY="$work/chrony.opts" FAKE_CHRONYC_LOG="$work/chronyc.log"
mkdir -p "$work/state-dir"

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
    rm -rf "$ANYWAY_HEARTBEAT" "$ANYWAY_FAILSAFE_MARK" "$ANYWAY_NTP_GATE" "$ANYWAY_RAISED" "$work/state-dir"
    : > "$FAKE_ORDER"
    : > "$FAKE_CHRONYC_LOG"; echo "N----" > "$FAKE_CHRONY"
    echo 4000 > "$FAKE_ID_FILE"
    echo "1000.50 8000.00" > "$ANYWAY_UPTIME"
    export FAKE_MODE=ok FAKE_PTP4L_ACTIVE=yes FAKE_RESTART=now
    export ANYWAY_CHRONY_CONF="$work/chrony-plain.conf"
}
gated() { export ANYWAY_CHRONY_CONF="$work/chrony-gated.conf"; }
selectopts() { grep -c '^selectopts' "$FAKE_CHRONYC_LOG" || true; }
class()    { awk '$1 == "clockClass" { print $2 }' "$FAKE_STATE"; }
sets()     { grep -c ' SET GRANDMASTER_SETTINGS_NP' "$FAKE_LOG" || true; }
restarts() { grep -c '^--no-block try-restart anyway-ptp4l.service$' "$FAKE_SYSTEMCTL_LOG" || true; }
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
reset; locked; echo "961 90" > "$ANYWAY_HEARTBEAT"
run check
same "check: no lease is longer than 40 s, whatever it says" "$(class)" 6
reset; locked; echo "959 90" > "$ANYWAY_HEARTBEAT"
run check
same "check: a 90 s lease is over after 40 s" "$(class)" 248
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

# The restart never waits for its job: the stop hook runs inside
# anyway-clock's own stop job, which a ptp4l restart is ordered after, so
# a blocking restart there waits on itself.
reset; locked; FAKE_MODE=silent
run stop
same "restart: asked without waiting" "$(grep -c 'try-restart' "$FAKE_SYSTEMCTL_LOG"),$(restarts)" "1,1"

# A ptp4l that never answers (pmc broken, say) is restarted once, not
# every 10 s, and not every 2 s under a crash-looping serve. The mark
# names the instance that was running when the restart was asked for: a
# different instance, with the mark still there, was started since and
# has been given nothing (serve leaves a note before it raises, and the
# mark does not stand beside the note).
reset; locked; FAKE_MODE=silent
run check; run check; run stop; run check
same "silent: one restart, however often asked" "$(restarts)" 1
same "silent: the mark names the instance that was replaced" "$(cut -d' ' -f1 "$ANYWAY_FAILSAFE_MARK")" 4000
# The restart is still queued (the same instance runs): wait, then ask
# again once it has had 20 s.
reset; locked; FAKE_MODE=silent; FAKE_RESTART=slow
run check; run check
same "slow restart: not asked twice within 20 s" "$(restarts)" 1
echo "1021.00 8000.00" > "$ANYWAY_UPTIME"; run check
same "slow restart: asked again after 20 s" "$(restarts)" 2
# serve raised the new instance and died before a check saw its
# heartbeat; ptp4l is silent again. serve removed the mark before the
# raise, so this silence is a new one.
reset; locked; FAKE_MODE=silent
run check
echo 1001 > "$ANYWAY_RAISED"   # serve, before its SET
run check
same "raised since: a silent ptp4l is restarted again" "$(restarts)" 2
# The same, had serve not removed it: `stop` does, since a heartbeat was
# there (serve ran a whole pass against this ptp4l).
reset; locked; FAKE_MODE=silent
run check
echo "999 31" > "$ANYWAY_HEARTBEAT"; run stop
same "stop with a heartbeat: the old mark does not stand" "$(restarts)" 2
# A fresh heartbeat at a check clears the mark too.
reset; locked; FAKE_MODE=silent
run check; echo "990 31" > "$ANYWAY_HEARTBEAT"; run check
same "check: a fresh heartbeat clears the mark" "$([ -e "$ANYWAY_FAILSAFE_MARK" ] && echo kept || echo cleared)" cleared
rm -f "$ANYWAY_HEARTBEAT"; run check
same "check: silent again after serve was healthy, restarted again" "$(restarts)" 2
# It answered this script since: the mark is void.
reset; locked; FAKE_MODE=silent
run check; FAKE_MODE=ok; fresh_start; run check; FAKE_MODE=silent; run check
same "silent again after answering: restarted again" "$(restarts)" 2
# A mark that is not "<number> <number>" is no mark.
reset; locked; FAKE_MODE=silent
mkdir -p "$work/state-dir"; echo "junk" > "$ANYWAY_FAILSAFE_MARK"; run check
same "a junk mark: restarted" "$(restarts)" 1
# The mark is root's, in root's own folder, and never written through a
# name serve could plant: serve's folder holds only the note, which the
# script tests for and removes, and never reads or writes.
reset; locked; FAKE_MODE=silent
echo "precious" > "$work/victim"; ln -s "$work/victim" "$ANYWAY_RAISED"
run check; run check
same "a planted link as the note: the file it names is untouched" "$(cat "$work/victim")" precious
same "a planted link as the note: gone after the restart" "$([ -L "$ANYWAY_RAISED" ] && echo there || echo gone)" gone
reset; locked; FAKE_MODE=silent
mkdir -p "$work/state-dir"; ln -s "$work/victim" "$ANYWAY_FAILSAFE_MARK"
run check
same "a link where the mark goes is replaced, not written through" "$(cat "$work/victim"),$([ -L "$ANYWAY_FAILSAFE_MARK" ] && echo link || echo file)" "precious,file"
same "the mark's folder is root's alone" "$(stat -c %a "$work/state-dir")" 700
# A heartbeat or a gate that is not a plain file (a link to a root file,
# a pipe that would hold the script for ever) is no heartbeat, no gate.
reset; locked; echo "990 31" > "$work/hb-real"; ln -s "$work/hb-real" "$ANYWAY_HEARTBEAT"
run check
same "a heartbeat that is a link is not fresh" "$(class)" 248
reset; locked; mkfifo "$ANYWAY_HEARTBEAT"
run check
same "a heartbeat that is a pipe does not hold the check" "$(class)" 248
rm -f "$ANYWAY_HEARTBEAT"
reset; gated; locked; echo "-----" > "$FAKE_CHRONY"; echo "990 31" > "$ANYWAY_HEARTBEAT"
echo open > "$work/gate-real"; ln -s "$work/gate-real" "$ANYWAY_NTP_GATE"
run ntp
same "a gate that is a link is not open" "$(cat "$FAKE_CHRONY")" "N----"
rm -f "$ANYWAY_NTP_GATE"

# The mark cannot be kept (no folder to write): restart every time, the
# safe side.
reset; locked; FAKE_MODE=silent
ANYWAY_FAILSAFE_MARK=/proc/nonexistent/mark run check; ANYWAY_FAILSAFE_MARK=/proc/nonexistent/mark run check
same "silent: without a mark every check restarts" "$(restarts)" 2
# A ptp4l that answers but will not take the SET is known not to be at
# 248: restarted whatever the mark says.
reset; locked; FAKE_MODE=refuse
run check; run check
same "refuse: restarted at every check" "$(restarts)" 2

# serve stopped: its heartbeat no longer speaks for anybody, so the next
# check acts at once (a ptp4l that was deaf to the stop hook, say).
reset; locked; echo "995 31" > "$ANYWAY_HEARTBEAT"; FAKE_MODE=silent
run stop
same "stop: the heartbeat is removed" "$([ -e "$ANYWAY_HEARTBEAT" ] && echo kept || echo removed)" removed
FAKE_MODE=ok; echo 4500 > "$FAKE_ID_FILE"; locked; run check
same "stop: the next check lowers a claim the stop hook could not" "$(class)" 248

# --- NTP: chrony may select the card (stratum 1) only while serve asks
# for it ("open" in the gate file) and its heartbeat is fresh.
reset; fresh_start; echo "-----" > "$FAKE_CHRONY"
run stop; run check; run ntp
same "ntp: chrony is left alone when its config has no noselect card" "$(wc -l < "$FAKE_CHRONYC_LOG")" 0
reset; gated; locked; echo "-----" > "$FAKE_CHRONY"; echo open > "$ANYWAY_NTP_GATE"; echo "999 31" > "$ANYWAY_HEARTBEAT"
FAKE_MODE=silent run stop
same "ntp, stop: the card is noselect" "$(cat "$FAKE_CHRONY")" "N----"
same "ntp, stop: before anything is asked of ptp4l" "$(head -n 2 "$FAKE_CHRONYC_LOG" | tail -n 1),$([ -e "$ANYWAY_NTP_GATE" ] && echo kept || echo removed)" "selectopts GNSS +noselect,removed"
reset; gated; fresh_start; echo "-----" > "$FAKE_CHRONY"; echo open > "$ANYWAY_NTP_GATE"
run check
same "ntp, check: open without a heartbeat is closed" "$(cat "$FAKE_CHRONY")" "N----"
reset; gated; locked; echo open > "$ANYWAY_NTP_GATE"; echo "990 31" > "$ANYWAY_HEARTBEAT"
run check
same "ntp, check: open with a fresh heartbeat is opened (chronyd restarted, say)" "$(cat "$FAKE_CHRONY")" "-----"
run check; run check
same "ntp, check: nothing is sent when chrony already has it" "$(selectopts)" 1
echo closed > "$ANYWAY_NTP_GATE"; run ntp
same "ntp: serve asks for closed, closed at once" "$(cat "$FAKE_CHRONY")" "N----"
echo open > "$ANYWAY_NTP_GATE"; run ntp
same "ntp: serve asks for open, opened" "$(cat "$FAKE_CHRONY")" "-----"
for g in "" "open please" "OPEN" "open
open"; do
    echo "-----" > "$FAKE_CHRONY"; printf '%s\n' "$g" > "$ANYWAY_NTP_GATE"; run ntp
    same "ntp: gate '$g' is not open" "$(cat "$FAKE_CHRONY")" "N----"
done
echo "-----" > "$FAKE_CHRONY"; rm -f "$ANYWAY_NTP_GATE"; run ntp
same "ntp: no gate file is closed" "$(cat "$FAKE_CHRONY")" "N----"
reset; gated; locked; echo down > "$FAKE_CHRONY"; echo "990 31" > "$ANYWAY_HEARTBEAT"
run stop; rc=$?
same "ntp: chronyd not there, the class is still lowered" "$rc,$(class)" "0,248"

# noselect alone leaves chronyd on the card until an NTP source answers:
# it is made to let go, once, and only when it still follows the card.
resets() { grep -c '^-m reset sources' "$FAKE_CHRONYC_LOG" || true; }
reset; gated; locked; echo "-----" > "$FAKE_CHRONY"; : > "$FAKE_CHRONY.follows"; echo closed > "$ANYWAY_NTP_GATE"; echo "990 31" > "$ANYWAY_HEARTBEAT"
run ntp
same "ntp: closed, chronyd lets go of the card" "$(resets),$([ -e "$FAKE_CHRONY.follows" ] && echo follows || echo free)" "1,free"
run ntp; run check
same "ntp: closed and standing, nothing more is dropped" "$(resets)" 1
: > "$FAKE_CHRONY.follows"; run check
same "ntp, check: noselect already, but still followed: dropped" "$(resets)" 2
: > "$FAKE_CHRONY.follows"; echo open > "$ANYWAY_NTP_GATE"; run ntp
same "ntp: open, nothing is dropped" "$(resets)" 2
rm -f "$FAKE_CHRONY.follows"

# check: ptp4l first, then chrony, so a chronyd that hangs (3 s a
# command) does not hold the class back.
reset; gated; locked; echo "-----" > "$FAKE_CHRONY"
run check
same "check: ptp4l is lowered before chrony is asked" "$(head -n 1 "$FAKE_ORDER"),$(class),$(cat "$FAKE_CHRONY")" "pmc,248,N----"
# chrony's config cannot be read: whether it holds the card back is not
# known, so the card is closed all the same (and never opened).
reset; locked; echo "-----" > "$FAKE_CHRONY"; export ANYWAY_CHRONY_CONF="$work/no-such-chrony.conf"
run stop
same "ntp: config unreadable, closed anyway" "$(cat "$FAKE_CHRONY")" "N----"
echo open > "$ANYWAY_NTP_GATE"; echo "990 31" > "$ANYWAY_HEARTBEAT"; run ntp
same "ntp: config unreadable, never opened" "$(cat "$FAKE_CHRONY")" "N----"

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
