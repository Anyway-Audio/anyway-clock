#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# The words rule: clocks are leader and follower, never master and slave
# ("grandmaster" stays; the standard's own roles are timeTransmitter and
# timeReceiver). This fails on a tracked text line that has "master" or
# "slave" in any case, in a name, a comment or a text, unless
# scripts/check-words-allow.txt lets it by.
#
# The allowlist has one entry a line: PATH, TAB, TEXT, TAB, REASON. A line
# of that file is let by when it contains TEXT; an empty TEXT lets the whole
# file. A reason is required. Only these belong there: a name a foreign
# program or schema fixes (linuxptp's and chrony's own options and output,
# AES70 and NMOS names), a master that is no clock (a git branch, a licence
# text), the old spelling a command option or a file still accepts, and
# released text (the CHANGELOG's old entries).
#
# The same script is in every Anyway repository.
#
# Usage: scripts/check-words.sh [--self-test]

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

allow=${CHECK_WORDS_ALLOW:-scripts/check-words-allow.txt}

scan() {
  git grep -I -n -i -e master -e slave -- ':!Cargo.lock' ':!*/Cargo.lock' \
    ':!scripts/check-words.sh' ":!$allow" |
    awk -v allow="$allow" '
      BEGIN {
        FS = "\t"
        while ((getline line < allow) > 0) {
          if (line ~ /^#/ || line == "") continue
          n = split(line, f, "\t")
          if (n < 3 || f[3] == "") {
            printf "%s: entry without a reason: %s\n", allow, line > "/dev/stderr"
            bad = 1
            continue
          }
          cnt++
          path[cnt] = f[1]; text[cnt] = f[2]
        }
      }
      {
        i = index($0, ":"); p = substr($0, 1, i - 1)
        rest = substr($0, i + 1); j = index(rest, ":"); body = substr(rest, j + 1)
        low = tolower(body)
        gsub(/grandmaster/, "", low)
        if (low !~ /master|slave/) next
        for (k = 1; k <= cnt; k++)
          if (path[k] == p && (text[k] == "" || index(body, text[k]))) next
        print
        found = 1
      }
      END { exit (found || bad) ? 1 : 0 }'
}

if [ "${1:-}" = "--self-test" ]; then
  dir=$(mktemp -d)
  trap 'rm -rf "$dir"' EXIT
  git init -q "$dir"
  mkdir -p "$dir/scripts"
  printf 'a grandmaster follows\nthe m%s clock\n' aster > "$dir/x.txt"
  (cd "$dir" && git add x.txt && CHECK_WORDS_ALLOW=none bash "$OLDPWD/scripts/check-words.sh" >/dev/null 2>&1) && {
    echo "self-test: a master line was let by" >&2; exit 1; }
  printf 'x.txt\tthe m%sclock\tbecause\n' 'aster ' > "$dir/allow"
  (cd "$dir" && git add x.txt && CHECK_WORDS_ALLOW=allow bash "$OLDPWD/scripts/check-words.sh" >/dev/null) || {
    echo "self-test: an allowed line failed" >&2; exit 1; }
  printf 'x.txt\tthe m%sclock\t\n' 'aster ' > "$dir/allow"
  (cd "$dir" && CHECK_WORDS_ALLOW=allow bash "$OLDPWD/scripts/check-words.sh" >/dev/null 2>&1) && {
    echo "self-test: an entry with no reason was accepted" >&2; exit 1; }
  echo "check-words: self-test passed"
  exit 0
fi

if scan; then
  echo "check-words: no master or slave"
else
  echo "check-words: the lines above use master or slave; write leader and follower (see scripts/check-words.sh)" >&2
  exit 1
fi
