#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Tests for contrib/pulse-guard/anyway-clock-pulse-guard against a stand-in
# systemctl, journalctl and uptime: no root, no ts2phc. ANYWAY_TEST_SH names
# the shell to run it with (dash, say). Under a real systemd:
# scripts/test-units.sh.
set -euo pipefail
top="$(cd "$(dirname "$0")/.." && pwd)"
guard="$top/contrib/pulse-guard/anyway-clock-pulse-guard"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fails=0
ok()   { printf 'ok   %s\n' "$1"; }
bad()  { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
same() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: got '$2', want '$3'"; fi; }

if sh -n "$guard"; then ok "syntax"; else bad "syntax"; fi
if command -v shellcheck >/dev/null; then
    if shellcheck -s sh "$guard" && shellcheck "$0"; then ok shellcheck; else bad shellcheck; fi
else
    echo "skip shellcheck (not installed)"
fi

export FAKE="$work"
cat > "$work/systemctl" <<'SH2'
#!/bin/sh
if [ "$1" = show ]; then cat "$FAKE/unit"; exit 0; fi
echo "$*" >> "$FAKE/done"
SH2
cat > "$work/journalctl" <<'SH2'
#!/bin/sh
cat "$FAKE/journal"
exit "$(cat "$FAKE/journal-exit")"
SH2
chmod +x "$work/systemctl" "$work/journalctl"
export PATH="$work:$PATH" RUNTIME_DIRECTORY="$work/run" ANYWAY_TEST_UPTIME="$work/uptime"
mkdir "$work/run"

# started STATE SECONDS: the unit's state, and its start since boot.
started() { printf 'ActiveState=%s\nActiveEnterTimestampMonotonic=%s\n' "$1" "$(($2 * 1000000 + 484647))" > "$work/unit"; }
sample() { printf '[%5d.846123] clock ts2phc[655]: [%d.846] /dev/ptp0 offset %10d s2 freq     -41\n' "$1" "$1" "${2:--5}" >> "$work/journal"; }
fresh() { : > "$work/journal"; echo 0 > "$work/journal-exit"; : > "$work/done"; rm -f "$work/run/tries"; }
# at SECONDS: one run then; the number of restarts it asked for.
at() {
    echo "$1.52 100.00" > "$work/uptime"
    : > "$work/done"
    ${ANYWAY_TEST_SH:+"$ANYWAY_TEST_SH"} "$guard" > "$work/out"
    grep -c -- '--no-block try-restart anyway-ts2phc.service' "$work/done" || true
}

# The fault of 2027-01-01: started at 4.5 s, no line of ts2phc ever.
fresh; started active 4
echo '[    4.484647] clock systemd[1]: Started anyway-ts2phc.service - GNSS to network card clock.' > "$work/journal"
same "deaf from the start: not yet at 60 s" "$(at 60)" 0
same "deaf from the start: started again at 65 s" "$(at 65)" 1
same "and says so" "$(cat "$work/out")" "no pulse for 61 s: anyway-ts2phc.service restarted; next try after 120 s without one"

# Still nothing: the wait doubles, up to 16 minutes.
began=65
for wait in 120 240 480 960 960; do
    started active "$began"
    same "in vain: not before $wait s" "$(at $((began + wait - 1)))" 0
    same "in vain: again after $wait s" "$(at $((began + wait)))" 1
    began=$((began + wait))
done

# The pulse is back: left alone, and the next loss starts at a minute.
started active "$began"; sample $((began + 5))
same "pulse back: left alone" "$(at $((began + 20)))" 0
if [ -e "$work/run/tries" ]; then bad "pulse back: forgets the tries"; else ok "pulse back: forgets the tries"; fi
same "lost later: not after 59 s" "$(at $((began + 64)))" 0
same "lost later: after 60 s" "$(at $((began + 65)))" 1

# A healthy one, long after its start.
fresh; started active 11; for t in 5000 5001 5002; do sample $t 1234; done
same "healthy: left alone" "$(at 5003)" 0
same "healthy: silent" "$(cat "$work/out")" ""
# The start is newer than the last sample: that one is the old process's.
fresh; started active 5050; sample 5045
same "an old process's sample does not count" "$(at 5111)" 1
fresh; started active 5050; sample 5045
same "but the new one gets its minute" "$(at 5100)" 0
# Coasting is no pulse.
fresh; started active 10
echo '[  100.846123] clock ts2phc[655]: [100.846] /dev/ptp0 offset          3 s2 freq     -41 holdover' > "$work/journal"
same "holdover lines are no pulse" "$(at 110)" 1

# Not its business, or not known.
fresh; started inactive 4
same "stopped by hand: stays stopped" "$(at 500)" 0
fresh; started activating 4
same "starting: left alone" "$(at 500)" 0
fresh; started active 4; echo 1 > "$work/journal-exit"
same "journal unreadable: nothing is done" "$(at 500)" 0
fresh; started active 4; echo rubbish > "$work/run/tries"
same "a spoilt count starts at one minute" "$(at 65)" 1

[ "$fails" -eq 0 ] || { echo "test-pulse-guard: $fails failed"; exit 1; }
echo "test-pulse-guard: all passed"
