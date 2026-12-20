#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Tests scripts/privacy-scan.sh against the planted cases in
# scripts/privacy-scan-fixtures/ (which the real scan skips, file by
# file, by path entries) and against cases made here at run time (an
# unreadable file, a binary file, file names with non-ASCII letters and a
# colon, a listed file that is missing): every file in found/ is a
# finding of the kind its first line names; clean/ passes; the scan fails
# closed (status 2) on a file it cannot read or find; allow-list entries
# need a reason and pass exactly their count; the deny-list finds its
# words, in any case, without printing them, and its absence is said.

set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
scan="$here/privacy-scan.sh"
fix="$here/privacy-scan-fixtures"
work=$(mktemp -d)
trap 'chmod -R u+rwX "$work"; rm -rf "$work"' EXIT
failed=0
fail() { echo "FAIL: $*"; failed=1; }
pass() { echo "ok:   $*"; }

# Runs the scan; sets status and out. $1 = folder, rest = more arguments.
run() {
  set +e
  out=$(ANYWAY_CLOCK_PRIVACY_DENYLIST=${DENY:-} "$scan" --dir "$1" --allowlist "$work/none" "${@:2}" 2>&1)
  status=$?
  set -e
}
show() { echo "$out" | sed 's/^/      /'; }
fresh() { rm -rf "$work/$1" && mkdir -p "$work/$1"; }

for f in "$fix"/found/*; do
  name=$(basename "$f")
  want=$(sed -n '1s/^expect: //p' "$f")
  fresh one && cp "$f" "$work/one/"
  run "$work/one"
  if [ "$status" = 1 ] && grep -qF "$name:2: $want:" <<<"$out"; then
    pass "found/$name: $want"
  else
    fail "found/$name: wanted '$want' on line 2 and status 1, got status $status:"; show
  fi
done

run "$fix/clean"
if [ "$status" = 0 ] && grep -q 'deny-list not given, generic patterns only' <<<"$out"; then
  pass "clean/ passes, and says no deny-list was given"
else
  fail "clean/: wanted status 0, got $status:"; show
fi

# Fails closed: a file it cannot read is an error, not a pass.
if [ "$(id -u)" != 0 ]; then
  fresh locked && cp "$fix/found/ipv4-ten.txt" "$work/locked/secret.txt" && chmod 000 "$work/locked/secret.txt"
  run "$work/locked"
  if [ "$status" = 2 ] && grep -q 'cannot read secret.txt' <<<"$out"; then
    pass "an unreadable file stops the scan with status 2"
  else
    fail "unreadable: wanted status 2, got $status:"; show
  fi
  chmod 600 "$work/locked/secret.txt"
else
  echo "skip: unreadable-file case (running as root)"
fi

# A binary file is scanned as text, and named.
fresh bin && printf 'PK\003\004\000\000gateway 10.20.30.40\000\377\376' >"$work/bin/blob.bin"
run "$work/bin"
if [ "$status" = 1 ] && grep -q 'blob.bin:1: private IPv4 address: 10.20.30.40' <<<"$out" &&
  grep -q 'binary, scanned as text: blob.bin' <<<"$out"; then
  pass "a binary file is scanned as text and listed"
else
  fail "binary: got status $status:"; show
fi

# File names with non-ASCII letters and a colon, in a folder and in git
# (where `git ls-files` would quote the first without -z).
fresh names && cp "$fix/found/ipv4-ten.txt" "$work/names/naïve résumé.txt" && cp "$fix/found/mail.txt" "$work/names/a:b.txt"
run "$work/names"
if [ "$status" = 1 ] && grep -qF 'naïve résumé.txt:2: private IPv4 address: 10.20.30.40' <<<"$out" &&
  grep -qF 'a:b.txt:2: mail address: jane.doe@mailhost.net' <<<"$out"; then
  pass "file names with non-ASCII letters and a colon are scanned"
else
  fail "names: got status $status:"; show
fi
fresh repo && git -C "$work/repo" init -q && cp "$work/names/"* "$work/repo/" && git -C "$work/repo" add -A
: >"$work/allow-empty.txt"
set +e
out=$(cd "$work/repo" && "$scan" --no-packages --allowlist "$work/allow-empty.txt" 2>&1); status=$?
set -e
if [ "$status" = 1 ] && grep -qF 'naïve résumé.txt:2: private IPv4 address' <<<"$out" && grep -qF 'a:b.txt:2: mail address' <<<"$out"; then
  pass "git mode: tracked files with such names are scanned"
else
  fail "git names: got status $status:"; show
fi
rm "$work/repo/a:b.txt"
set +e
out=$(cd "$work/repo" && "$scan" --no-packages --allowlist "$work/allow-empty.txt" 2>&1); status=$?
set -e
if [ "$status" = 2 ] && grep -qF 'listed but not found: a:b.txt' <<<"$out"; then
  pass "git mode: a tracked file missing from the tree stops the scan with status 2"
else
  fail "git missing: got status $status:"; show
fi

# Allow-list entries: a reason each, and exactly their count.
fresh allow/found && cp "$fix/found/ipv4-home.txt" "$fix/found/ipv4-ten.txt" "$work/allow/found/"
set +e
out=$("$scan" --dir "$work/allow" --allowlist "$fix/allow-match.txt" 2>&1); status=$?
set -e
if [ "$status" = 1 ] && ! grep -q '192\.168\.1\.50' <<<"$out" && grep -q '10\.20\.30\.40' <<<"$out"; then
  pass "a match entry passes its token, at its count, and nothing else"
else
  fail "allow-match: got status $status:"; show
fi
echo "and again: 192.168.1.50" >>"$work/allow/found/ipv4-home.txt"
set +e
out=$("$scan" --dir "$work/allow" --allowlist "$fix/allow-match.txt" 2>&1); status=$?
set -e
if [ "$status" = 1 ] && grep -q 'ipv4-home.txt:3: private IPv4 address: 192.168.1.50 (allow-list .* allows 1, found 2)' <<<"$out"; then
  pass "a new occurrence of an allowed token fails"
else
  fail "allow-count new: got status $status:"; show
fi
cp "$fix/found/ipv4-home.txt" "$work/allow/found/"
set +e
out=$("$scan" --dir "$work/allow" --allowlist "$fix/allow-count-high.txt" 2>&1); status=$?
set -e
if [ "$status" = 1 ] && grep -q 'allows 2, found 1' <<<"$out"; then
  pass "an entry whose count is not met fails"
else
  fail "allow-count high: got status $status:"; show
fi
set +e
out=$("$scan" --dir "$work/allow" --allowlist "$fix/allow-no-reason.txt" 2>&1); status=$?
set -e
if [ "$status" = 2 ] && grep -q "no ' -- reason'" <<<"$out"; then
  pass "an entry with no reason is refused"
else
  fail "allow-no-reason: wanted status 2, got $status:"; show
fi

# The deny-list.
fresh deny && cp "$fix/deny/planted.txt" "$work/deny/"
DENY="$fix/deny/denylist.txt" run "$work/deny"
if [ "$status" = 1 ] && grep -q 'planted.txt:1: deny-list entry (text not shown)' <<<"$out" &&
  ! grep -qi 'bench-desk-seven' <<<"$out"; then
  pass "the deny-list finds its word and does not print it"
else
  fail "deny-list: got status $status:"; show
fi
run "$work/deny"
if [ "$status" = 0 ]; then pass "without the deny-list the same file passes"; else fail "deny-list absent: status $status"; show; fi
DENY="$work/no-such-file" run "$work/deny"
if [ "$status" = 2 ]; then pass "a deny-list that cannot be read stops the scan"; else fail "deny-list unreadable: status $status"; show; fi

# The scan does not stop at the first file: two findings in two files.
fresh two && cp "$fix/found/mail.txt" "$fix/found/mac-dash.txt" "$work/two/"
run "$work/two"
if [ "$status" = 1 ] && grep -q 'FOUND 2' <<<"$out"; then pass "two files, two findings"; else fail "two:"; show; fi

if [ "$failed" = 1 ]; then echo "test-privacy-scan: FAILED"; exit 1; fi
echo "test-privacy-scan: all passed"
