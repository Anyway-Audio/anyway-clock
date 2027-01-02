#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Run by scripts/test-units.sh as root inside a container whose init is
# systemd: installs this repo's units, sysusers file and fail-safe script
# as provisioning does, with stand-ins for the hardware only, and checks
# that no good claim outlives `serve`:
#   ptp4l   the real one, software timestamps on loopback, domain 110
#   ts2phc  a script that logs a locked sample a second while
#           /run/fake-pulse exists, under the real unit's confinement
#   chronyd the real one with no control of the clock (-x; its drop-in is
#           there before init, from test-units.sh) and a card
#           that needs no hardware (refclock SHM, refid GNSS, noselect)
# /src is the repo, /bin-src has the programs (anyway-clock, anyway-ntpd,
# anyway-clock-aes70) and examples/ask, a controller.
set -uo pipefail

fails=0
ok() { echo "ok   $*"; }
bad() { echo "FAIL $*"; fails=$((fails + 1)); }
uds=/run/anyway-ptp4l/ptp4l
get() { timeout 4 pmc -u -b 0 -d 110 -s "${2:-$uds}" "GET $1" 2>/dev/null; }
class() { get GRANDMASTER_SETTINGS_NP "${1:-$uds}" | awk '$1 == "clockClass" { print $2 }'; }
priority1() { get PRIORITY1 | awk '$1 == "priority1" { print $2 }'; }
card() { chronyc selectdata 2>/dev/null | awk '$2 == "GNSS" { print $4 }'; }
instance() { systemctl show -p InvocationID --value anyway-ptp4l; }
# within SECONDS COMMAND...: true once the command is, tried 5 times a second.
within() {
    local n=$(($1 * 5))
    shift
    while [ "$n" -gt 0 ]; do
        "$@" && return 0
        sleep 0.2
        n=$((n - 1))
    done
    return 1
}
is_class() { [ "$(class)" = "$1" ]; }
is_card() { [ "$(card)" = "$1" ]; }
# expect NAME SECONDS COMMAND...
expect() {
    local name="$1" secs="$2" t0=$SECONDS
    shift 2
    if within "$secs" "$@"; then ok "$name ($((SECONDS - t0)) s)"; else
        bad "$name: not within $secs s (class '$(class)', card '$(card)')"
        journalctl -b -q --no-pager -o cat -n 15 -u anyway-clock -u anyway-clock-failsafe -u anyway-clock-ntp-gate -u anyway-ptp4l | grep -v '^/dev/ptp1' | sed 's/^/     | /'
    fi
}
healthy() { expect "$1: class 6 again" 30 is_class 6; }
# After a loss class 6 waits for two minutes without a gap (lock.rs).
back() { expect "$1: class 6 again, once back for two minutes" 150 is_class 6; }

# --- install, as provision/06-ptp-services.sh does.
install -d /etc/anyway-clock
cat > /etc/anyway-clock/clock.toml <<'TOML'
profile = "timehat"
interface = "lo"
domain = 110
[gnss]
sanity = false
[ntp]
serve = true
allow = ["192.0.2.0/24"]
TOML
install -m 0755 /bin-src/anyway-clock /usr/local/bin/anyway-clock
anyway-clock config --config /etc/anyway-clock/clock.toml --out /etc/anyway-clock >/dev/null || bad "config renders"
install -D -m 0644 /src/contrib/sysusers.d/anyway-clock.conf /etc/sysusers.d/anyway-clock.conf
systemd-sysusers /etc/sysusers.d/anyway-clock.conf
install -m 0755 /src/contrib/failsafe/anyway-clock-failsafe /usr/local/sbin/anyway-clock-failsafe
install -m 0755 /src/contrib/pulse-guard/anyway-clock-pulse-guard /usr/local/sbin/anyway-clock-pulse-guard
for u in anyway-ptp4l.service anyway-ts2phc.service anyway-clock.service anyway-clock-failsafe.service \
    anyway-clock-failsafe.timer anyway-clock-ntp-gate.service anyway-clock-ntp-gate.path \
    anyway-clock-pulse-guard.service anyway-clock-pulse-guard.timer; do
    install -m 0644 "/src/contrib/systemd/$u" "/etc/systemd/system/$u"
done
# The stand-ins.
dropin() { install -d "/etc/systemd/system/$1.d" && printf '%b' "$2" > "/etc/systemd/system/$1.d/90-test.conf"; }
dropin anyway-ptp4l.service '[Service]\nExecStart=\nExecStart=/usr/sbin/ptp4l -f /etc/anyway-clock/ptp4l.conf -S\n'
dropin anyway-ts2phc.service '[Service]\nExecStart=\nExecStart=/usr/local/bin/fake-ts2phc\nSyslogIdentifier=ts2phc\n'
cat > /usr/local/bin/fake-ts2phc <<'SH'
#!/bin/sh
# /run/fake-deaf: the card forgot the pulse of the ts2phc that runs; a new
# start asks for it again (the file is this start's, or an earlier one's).
deaf() { [ -e /run/fake-deaf ] && [ "$(stat -c %Y /run/fake-deaf)" -ge "$born" ]; }
born="$(date +%s)"
while :; do
    [ -e /run/fake-pulse ] && ! deaf && echo "/dev/ptp1 offset          3 s2 freq   -8719"
    sleep 1
done
SH
chmod +x /usr/local/bin/fake-ts2phc
touch /run/fake-pulse
# The card as the rendered chrony.conf has it when serving NTP: noselect.
grep -q '^refclock .* refid GNSS .*noselect' /etc/anyway-clock/chrony.conf || bad "the rendered chrony.conf holds the card back"
printf 'refclock SHM 0 refid GNSS noselect\ncmdport 0\n' > /etc/chrony/chrony.conf
# Serving NTP: the drop-in provisioning writes (chronyd told first).
dropin_gate='[Service]\nExecStopPost=\nExecStopPost=-+/usr/bin/chronyc selectopts GNSS +noselect\nExecStopPost=-+/usr/local/sbin/anyway-clock-failsafe stop\n'
install -d /etc/systemd/system/anyway-clock.service.d
printf '%b' "$dropin_gate" > /etc/systemd/system/anyway-clock.service.d/20-ntp-gate.conf
systemctl daemon-reload
systemctl restart chrony || bad "chronyd starts"
systemctl enable --now anyway-clock-failsafe.timer anyway-clock-ntp-gate.path anyway-ts2phc anyway-ptp4l anyway-clock >/dev/null 2>&1 ||
    bad "the units start"

# --- A. healthy.
expect "A locked: class 6" 30 is_class 6
same() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: got '$2', want '$3'"; fi; }
# said NAME SECONDS TEXT: serve's journal of the last SECONDS has TEXT.
said() {
    local text
    # (Read whole first: with pipefail, a grep that stops at its first
    # match fails the pipe.)
    text="$(journalctl -b -q --no-pager -o cat -u anyway-clock --since "-${2}s")"
    if printf '%s\n' "$text" | grep "$3" >/dev/null; then ok "$1"; else
        bad "$1: no '$3' in"
        journalctl -b -q --no-pager -o cat -u anyway-clock -u anyway-clock-failsafe --since "-${2}s" | tail -n 15 | sed 's/^/     | /'
    fi
}
same "A priority1 raised from 255 once locked" "$(priority1)" 128
expect "A chrony may select the card" 15 is_card "-----"
pid="$(systemctl show -p MainPID --value anyway-clock)"
same "A serve is not root" "$(ps -o user= -p "$pid" | tr -d ' ')" anyway-clock
same "A serve has no capability" "$(awk '$1 == "CapEff:" { print $2 }' "/proc/$pid/status")" 0000000000000000
same "A the read-write socket is root's and the group's" "$(stat -c '%U:%G %a' $uds)" "root:anyway-clock 660"
runuser -u nobody -- timeout 4 pmc -u -b 0 -d 110 -s $uds -i /tmp/stranger 'SET PRIORITY1 5' >/dev/null 2>&1
same "A a stranger's SET changes nothing" "$(priority1)" 128

# (ANYWAY_TEST_ONLY_SETUP=1, with ANYWAY_TEST_KEEP=1: stop here.)
[ -n "${ANYWAY_TEST_ONLY_SETUP:-}" ] && exit 0

# --- P. the AES70 face, as provision/10-aes70-face.sh installs it: a user
# of its own that reads ptp4l and may not write to it, a role set over the
# network that `serve` applies, and a clock that runs on through all of it.
# (Not announced here: DNS-SD is tried in network namespaces,
# scripts/test-aes70-route.sh.)
ptp4l_was="$(instance)"
dropin anyway-clock-aes70.service '[Service]\nExecStart=\nExecStart=/usr/local/bin/anyway-clock-aes70 run --config /etc/anyway-clock/clock.toml --no-announce\n'
install -d /root/site
: > /root/site/site.env
# face on|off: clock.toml so, and the provisioning step.
face() {
    sed -i '/^\[aes70\]/,$d' /etc/anyway-clock/clock.toml
    [ "$1" = off ] || printf '[aes70]\nenabled = true\nname = "Test clock"\n' >> /etc/anyway-clock/clock.toml
    cp /etc/anyway-clock/clock.toml /root/site/clock.toml
    ANYWAY_SITE_DIR=/root/site ANYWAY_CLOCK_BIN=/bin-src/anyway-clock /src/provision/10-aes70-face.sh 2>&1
}
face off >/dev/null
if [ -e /usr/local/bin/anyway-clock-aes70 ] || id anyway-clock-aes70 >/dev/null 2>&1; then bad "P off: nothing installed"; else ok "P off: nothing installed"; fi
face on > /run/face.log || { bad "P the provisioning step"; cat /run/face.log; }
pid="$(systemctl show -p MainPID --value anyway-clock-aes70)"
face on | grep -q 'nothing changed' || bad "P a second run says that nothing changed"
same "P a second run restarts nothing" "$(systemctl show -p MainPID --value anyway-clock-aes70)" "$pid"
ask() { timeout 10 /bin-src/examples/ask 127.0.0.1:65000 "$@" 2>&1; }
field() { ask | tr ' ' '\n' | sed -n "s/^$1=//p"; }
is_field() { [ "$(field "$1")" = "$2" ]; }
expect "P a controller reads the class ptp4l announces" 10 is_field class 6
# (Its port listens for a while first, and leads nobody meanwhile.)
expect "P it leads" 20 is_field role 1
same "P the role kept is automatic" "$(field kept)" 250
same "P the priority1 in force is ptp4l's" "$(field priority1)" "$(priority1)"
pid="$(systemctl show -p MainPID --value anyway-clock-aes70)"
same "P the face runs as its own user" "$(ps -o user:32= -p "$pid" | tr -d ' ')" anyway-clock-aes70
same "P the face has no capability" "$(awk '$1 == "CapEff:" { print $2 }' "/proc/$pid/status")" 0000000000000000
same "P the face is not in the clock's group" "$(id -nG anyway-clock-aes70)" anyway-clock-aes70
as_face() { runuser -u anyway-clock-aes70 -- "$@" >/dev/null 2>&1; }
as_face timeout 4 pmc -u -b 0 -d 110 -s $uds -i /run/anyway-clock-aes70/t 'SET PRIORITY1 5'
same "P the face's user cannot SET anything" "$(priority1)" 128
if as_face sh -c 'echo primary > /var/lib/anyway-clock/role'; then bad "P the face's user cannot write the role"; else ok "P the face's user cannot write the role"; fi
same "P the role socket is root's and the face's" "$(stat -c '%U:%G %a' /run/anyway-clock-role.sock)" "root:anyway-clock-aes70 660"
out="$(ask primary)"
case "$out" in kept=1\ *) ok "P a role set over AES70 is kept" ;; *) bad "P a role set over AES70 is kept: $out" ;; esac
same "P the role file is the clock's user's" "$(stat -c '%U %a' /var/lib/anyway-clock/role) $(cat /var/lib/anyway-clock/role)" "anyway-clock 644 primary"
is_priority1() { [ "$(priority1)" = "$1" ]; }
expect "P serve takes it" 10 is_priority1 1
expect "P the face shows it in force" 10 is_field priority1 1
systemctl restart anyway-clock-aes70
expect "P the role stands over a restart of the face" 10 is_field kept 1
same "P ptp4l was not restarted" "$(instance)" "$ptp4l_was"
systemctl restart anyway-ptp4l
expect "P the role is taken again by a ptp4l started anew" 30 is_priority1 1
healthy P
ask auto >/dev/null
expect "P unpinned: 128 again" 10 is_priority1 128
face off >/dev/null || bad "P the provisioning step takes it away"
same "P taken away" "$(systemctl is-active anyway-clock-aes70 anyway-clock-role.socket | sort -u) $(ls /etc/systemd/system | grep -c 'aes70.service$\|clock-role')" "inactive 0"
sleep 2
same "P without the face the clock is as it was" "$(class) $(priority1)" "6 128"

# --- B. stop.
systemctl stop anyway-clock
expect "B stop: class 248" 2 is_class 248
expect "B stop: the card is noselect" 2 is_card "N----"
systemctl start anyway-clock
healthy B
expect "B chrony has the card again" 15 is_card "-----"

# --- C. crash.
pkill -9 -x anyway-clock
expect "C kill -9: class 248" 2 is_class 248
healthy C

# --- D. a settings file serve refuses: the crash loop.
cp /etc/anyway-clock/clock.toml /root/good.toml
echo 'profil = "typo"' >> /etc/anyway-clock/clock.toml
systemctl restart anyway-clock 2>/dev/null
expect "D bad settings: class 248" 3 is_class 248
sleep 8
same "D still 248 after 8 s of the loop" "$(class)" 248
same "D the card stays noselect" "$(card)" "N----"
cp /root/good.toml /etc/anyway-clock/clock.toml
healthy D

# --- E. pulse lost: the class and NTP follow at once, by serve itself.
rm /run/fake-pulse
not6() { [ -n "$(class)" ] && [ "$(class)" != 6 ]; }
expect "E pulse lost: class 6 is left" 8 not6
expect "E pulse lost: the card is noselect" 3 is_card "N----"
touch /run/fake-pulse
sleep 20
same "E the pulse is back: not class 6 at once" "$(class)" 187
same "E the pulse is back: the card is still noselect" "$(card)" "N----"
back E
expect "E chrony has the card again" 15 is_card "-----"

# --- E2. the card forgets the pulse (a reset): ts2phc runs and hears
# nothing, until the guard starts it again.
same "E2 ts2phc waits for the network" "$(systemctl show -p After --value anyway-ts2phc | tr ' ' '\n' | grep -cx network-online.target)" 1
same "E2 the guard's timer came with ts2phc" "$(systemctl is-active anyway-clock-pulse-guard.timer)" active
ts2phc_start() { systemctl show -p InvocationID --value anyway-ts2phc; }
first="$(ts2phc_start)"
systemctl start anyway-clock-pulse-guard.service
same "E2 a ts2phc that hears the pulse is left alone" "$(ts2phc_start)" "$first"
touch /run/fake-deaf
new_start() { [ "$(ts2phc_start)" != "$first" ]; }
sleep 30
same "E2 not started again after 30 s" "$(ts2phc_start)" "$first"
expect "E2 started again" 75 new_start
back E2
second="$(ts2phc_start)"
rm /run/fake-deaf
systemctl start anyway-clock-pulse-guard.service
same "E2 and then left alone" "$(ts2phc_start)" "$second"
same "E2 it said so once" "$(journalctl -b -q --no-pager -o cat -u anyway-clock-pulse-guard | grep -c 'restarted')" 1
expect "E2 chrony has the card again" 15 is_card "-----"

# --- F. a ptp4l that does not answer, and `systemctl stop anyway-clock`:
# the stop hook asks for the restart and does not wait for it (waiting
# would be waiting for this very stop job).
before="$(instance)"
kill -STOP "$(systemctl show -p MainPID --value anyway-ptp4l)"
t0=$SECONDS
timeout 60 systemctl stop anyway-clock
took=$((SECONDS - t0))
if [ "$took" -le 15 ]; then ok "F stop with a silent ptp4l returns ($took s)"; else bad "F stop with a silent ptp4l took $took s"; fi
replaced() { [ -n "$(instance)" ] && [ "$(instance)" != "$before" ] && is_class 248; }
expect "F the silent ptp4l is replaced by one at class 248" 20 replaced
t0=$SECONDS
timeout 40 systemctl start anyway-clock-failsafe.service
took=$((SECONDS - t0))
if [ "$took" -le 12 ]; then ok "F the guard's check is not held up ($took s)"; else bad "F the guard's check took $took s"; fi
systemctl start anyway-clock
healthy F

# --- G. the guard restarts a silent ptp4l (and marks it); serve raises
# the new one; serve dies and ptp4l is silent again. The mark must not
# say "already restarted": class 6 would stand.
systemctl stop anyway-clock
before="$(instance)"
kill -STOP "$(systemctl show -p MainPID --value anyway-ptp4l)"
systemctl start anyway-clock-failsafe.service
expect "G the guard replaces the silent ptp4l" 20 replaced
systemctl start anyway-clock
healthy G
same "G serve left its note before it raised" "$([ -f /run/anyway-clock/raised ] && echo there || echo missing)" there
same "G the guard's mark is in a folder of root's alone" "$(stat -c '%U %a' /run/anyway-clock-failsafe)" "root 700"
before="$(instance)"
echo 'profil = "typo"' >> /etc/anyway-clock/clock.toml   # serve does not come back
kill -STOP "$(systemctl show -p MainPID --value anyway-ptp4l)"
pkill -9 -x anyway-clock
expect "G silent again with class 6 in it: replaced again, class 248" 60 replaced
cp /root/good.toml /etc/anyway-clock/clock.toml
healthy G

# --- H. the stop hook fails and serve stays dead: the timer alone takes
# back the class and the card.
install -d /run/systemd/system/anyway-clock.service.d
printf '[Service]\nExecStopPost=\nExecStopPost=-+/bin/false\nRestart=no\n' > /run/systemd/system/anyway-clock.service.d/99-break.conf
systemctl daemon-reload
systemctl restart anyway-clock
healthy H
expect "H chrony has the card" 15 is_card "-----"
pkill -9 -x anyway-clock
sleep 1
same "H a second after the kill nothing has lowered it" "$(class)" 6
expect "H the timer alone: class 248" 47 is_class 248
expect "H the timer alone: the card is noselect" 3 is_card "N----"
rm /run/systemd/system/anyway-clock.service.d/99-break.conf
systemctl daemon-reload
systemctl restart anyway-clock
healthy H

# --- I. serve hung: the watchdog, then the stop hook.
kill -STOP "$(systemctl show -p MainPID --value anyway-clock)"
expect "I serve hung: class 248" 47 is_class 248
healthy I

# --- J. no guard timer: serve gives ptp4l nothing above what it starts
# with, and takes back what stands.
# (As on an install from before the guard: no timer unit at all.
# anyway-clock.service wants the timer, and would start one that exists.)
systemctl stop anyway-clock-failsafe.timer
mv /etc/systemd/system/anyway-clock-failsafe.timer /root/
systemctl daemon-reload
systemctl restart anyway-clock
sleep 6
same "J without the timer: class 248 with a locked pulse" "$(class)" 248
same "J without the timer: the card is noselect" "$(card)" "N----"
said "J serve says why" 10 withheld
mv /root/anyway-clock-failsafe.timer /etc/systemd/system/
systemctl daemon-reload
systemctl start anyway-clock-failsafe.timer
systemctl restart anyway-clock
healthy J

# --- K. the program replaced, the configs not rendered again: ptp4l
# listens on another socket with class 6. serve sets it back and refuses.
systemctl stop anyway-clock
sed -i 's#^uds_address .*#uds_address /run/anyway-ptp4l/old#' /etc/anyway-clock/ptp4l.conf
systemctl restart anyway-ptp4l
old=/run/anyway-ptp4l/old
answers_old() { [ "$(class $old)" = 248 ]; }
expect "K ptp4l on the old socket" 15 answers_old
timeout 4 pmc -u -b 0 -d 110 -s $old 'SET GRANDMASTER_SETTINGS_NP clockClass 6 clockAccuracy 0xfe offsetScaledLogVariance 0xffff currentUtcOffset 37 leap61 0 leap59 0 currentUtcOffsetValid 1 ptpTimescale 1 timeTraceable 1 frequencyTraceable 1 timeSource 0x20' >/dev/null
same "K class 6 left standing there" "$(class $old)" 6
systemctl start anyway-clock 2>/dev/null
is_old_248() { [ "$(class $old)" = 248 ]; }
expect "K serve sets the unreachable ptp4l back" 10 is_old_248
sleep 3
said "K serve says what to do" 15 'another version'
same "K it stays 248 while serve refuses" "$(class $old)" 248
anyway-clock config --config /etc/anyway-clock/clock.toml --out /etc/anyway-clock >/dev/null
systemctl restart anyway-ptp4l anyway-clock
healthy K

# --- M. the fail-safe script is gone (the timer runs and its check fails
# every time): serve sees a guard that does not work and gives nothing.
mv /usr/local/sbin/anyway-clock-failsafe /root/
expect "M no script: serve takes class 6 back itself" 50 is_class 248
said "M serve says why" 90 'withheld'
text="$(anyway-clock status --config /etc/anyway-clock/clock.toml 2>/dev/null || true)"
case "$text" in *"Fail-safe MISSING"*) ok "M status says so" ;; *) bad "M status says so" ;; esac
# Without the script only the drop-in's own line can tell chronyd.
systemctl stop anyway-clock
expect "M no script, serve stopped: the card is noselect all the same" 3 is_card "N----"
systemctl start anyway-clock
mv /root/anyway-clock-failsafe /usr/local/sbin/
expect "M the script back: class 6 again" 50 is_class 6

# --- N. the configs rendered again, but a ptp4l from old units still
# runs on linuxptp's default socket with class 6, and ours is silent.
systemctl stop anyway-ptp4l
sed 's#^uds_address .*#uds_address /var/run/ptp4l#; s#^uds_ro_address .*#uds_ro_address /var/run/ptp4lro#' /etc/anyway-clock/ptp4l.conf > /root/old-ptp4l.conf
systemd-run --quiet --unit old-ptp4l /usr/sbin/ptp4l -f /root/old-ptp4l.conf -S
old=/var/run/ptp4l
expect "N the old ptp4l answers on its socket" 15 answers_old
# (Under old units serve is root and reaches that socket; here it runs
# under this version's unit, so the socket is opened to its group.)
chgrp anyway-clock $old
timeout 4 pmc -u -b 0 -d 110 -s $old 'SET GRANDMASTER_SETTINGS_NP clockClass 6 clockAccuracy 0xfe offsetScaledLogVariance 0xffff currentUtcOffset 37 leap61 0 leap59 0 currentUtcOffsetValid 1 ptpTimescale 1 timeTraceable 1 frequencyTraceable 1 timeSource 0x20' >/dev/null
same "N class 6 left standing there" "$(class $old)" 6
expect "N serve sets the old ptp4l back" 70 is_old_248
systemctl stop old-ptp4l
rm -f /var/run/ptp4l /var/run/ptp4lro
systemctl start anyway-ptp4l
healthy N

# --- L. the guard is quiet while all is well, and the script runs under
# this system's sh.
same "L /bin/sh here" "$(readlink -f /bin/sh)" /usr/bin/dash
sleep 12
same "L no line from the guard in 10 healthy seconds" "$(journalctl -b -q --no-pager -u anyway-clock-failsafe -u anyway-clock-ntp-gate --since -10s | wc -l)" 0
same "L nothing failed" "$(systemctl --failed --no-legend --plain | grep -c anyway)" 0

# --- O. anyway-ntpd under its own unit and the steering drop-in. It must
# see other users' processes, or it can never take the clock over; and it
# must not take it over here, in a container, where it sees only these.
# (Last: the drop-in's Conflicts= stops chronyd.)
install -m 0755 /bin-src/anyway-ntpd /usr/local/bin/anyway-ntpd
install -m 0644 /src/contrib/sysusers.d/anyway-ntpd.conf /etc/sysusers.d/anyway-ntpd.conf
systemd-sysusers /etc/sysusers.d/anyway-ntpd.conf
install -d /etc/anyway-ntpd
install -m 0644 /src/contrib/systemd/anyway-ntpd.service /etc/systemd/system/anyway-ntpd.service
ntpd_said() { journalctl -b -q --no-pager -o cat -u anyway-ntpd _SYSTEMD_INVOCATION_ID="$(systemctl show -p InvocationID --value anyway-ntpd)" | grep -F "$1" >/dev/null; }
ntpd_expect() {
    if within 15 ntpd_said "$2"; then ok "$1"; else
        bad "$1: no '$2' in"
        journalctl -b -q --no-pager -o cat -n 10 -u anyway-ntpd | sed 's/^/     | /'
    fi
}
# The others go first: ptp4l runs with -S here and so counts as one that
# steers the system clock.
systemctl stop anyway-clock-pulse-guard.timer anyway-clock-failsafe.timer anyway-clock anyway-clock-failsafe anyway-ts2phc anyway-ptp4l chrony
# A unit that is stopped is not a program that has ended: see
# test-units.sh. One chronyd that steers would be found below, and rightly.
same "O every chronyd was without control of the clock" \
    "$(journalctl -b -q --no-pager -o cat -t chronyd | grep -c 'Disabled control of system clock')" \
    "$(journalctl -b -q --no-pager -o cat -t chronyd | grep -c 'version .* starting')"
if pgrep -x chronyd >/dev/null; then
    bad "O chronyd is there after its unit was stopped:"
    for p in $(pgrep -x chronyd); do
        echo "     | $p, since $(ps -o lstart= -p "$p"), AppArmor '$(cat "/proc/$p/attr/current" 2>/dev/null)', $(cat "/proc/$p/cgroup"): $(tr '\0' ' ' < "/proc/$p/cmdline")"
    done
    journalctl -b -q --no-pager -o cat -n 12 -u chrony | sed 's/^/     | /'
else ok "O chronyd ended with its unit"; fi
printf 'listen = ["127.0.0.1:123"]\nallow = ["127.0.0.0/8"]\n' > /etc/anyway-ntpd/ntpd.toml
systemctl daemon-reload
systemctl start anyway-ntpd
ntpd_expect "O serving only, under its unit" "answering on [127.0.0.1:123]"
systemctl stop anyway-ntpd
install -D -m 0644 /src/contrib/systemd/anyway-ntpd-steer.conf /etc/systemd/system/anyway-ntpd.service.d/steer.conf
printf '[client]\nservers = ["127.0.0.1:9"]\nsteer = "system"\nbench_steer_system = true\n' > /etc/anyway-ntpd/ntpd.toml
systemctl daemon-reload
systemctl start anyway-ntpd
ntpd_expect "O steering is refused in a container" "this is a container"
systemctl stop anyway-ntpd
# A program of root's with an NTP daemon's name.
install -m 0755 "$(readlink -f /usr/bin/sleep)" /usr/local/bin/ntpd
systemd-run --quiet --unit other-ntpd /usr/local/bin/ntpd 600
systemctl start anyway-ntpd
ntpd_expect "O another user's ntpd is seen under the drop-in" "ntpd (pid "
systemctl stop anyway-ntpd
# The same with the processes hidden, as anyway-ntpd.service alone has it:
# shows that the step before tests the drop-in.
# (Named to come after steer.conf.)
printf '[Service]\nProtectProc=invisible\n' > /etc/systemd/system/anyway-ntpd.service.d/zz-test.conf
systemctl daemon-reload
systemctl start anyway-ntpd
ntpd_expect "O and is not with ProtectProc=invisible" "may be there unseen"
systemctl stop anyway-ntpd other-ntpd

if [ "$fails" -ne 0 ]; then
    echo "test-units: $fails failed"
    exit 1
fi
echo "test-units: all passed"
