#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Words check: clocks are leader and follower (the standard's own roles:
# timeTransmitter / timeReceiver), never the old pair of words. "Grandmaster"
# stays. A hit is allowed only by a line of scripts/check-words-allowlist.txt:
#
#     PATH-GLOB <TAB> REGEX <TAB> REASON
#
# PATH-GLOB is a shell pattern for the file's path from the repository root
# (* also crosses /), REGEX an extended regular expression the hit's line must
# match, REASON why the word is a name fixed by a foreign schema or program, or
# no clock at all. An entry that allows nothing is an error, so the list cannot
# grow stale. In CHANGELOG.md only the Unreleased part is read (up to the first
# other "## " heading): released entries stay as they were written. The same
# script is in each Anyway repository.
#
#   scripts/check-words.sh              check the files git tracks
#   scripts/check-words.sh --self-test  the script's own tests
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# The two words, in a file path or a line, unless part of "grandmaster".
WORDS='(?i)(?<!grand)(master|slave)'
ALLOW=scripts/check-words-allowlist.txt
SELF=scripts/check-words.sh

check() {
    local root=$1 allow=$2 status=0 hits
    declare -a globs=() regexes=() used=()
    local g r reason
    if [ -f "$allow" ]; then
        while IFS=$'\t' read -r g r reason || [ -n "${g:-}" ]; do
            case "${g:-}" in '' | '#'*) continue ;; esac
            if [ -z "${r:-}" ] || [ -z "${reason:-}" ]; then
                echo "check-words: $allow: entry '$g' needs a path glob, a regex and a reason (tab separated)" >&2
                status=1
                continue
            fi
            globs+=("$g")
            regexes+=("$r")
            used+=(0)
        done <"$allow"
    fi
    allowed() { # path line
        local i ok=1
        for i in "${!globs[@]}"; do
            # shellcheck disable=SC2254
            case "$1" in
                ${globs[$i]}) if printf '%s\n' "$2" | grep -q -E -- "${regexes[$i]}"; then
                    used[i]=1
                    ok=0
                fi ;;
            esac
        done
        return $ok
    }
    local f
    while IFS= read -r -d '' f; do
        [ "$f" = "$SELF" ] && continue
        [ "$root/$f" = "$allow" ] && continue
        if printf '%s\n' "$f" | grep -q -P -- "$WORDS"; then
            if ! allowed "$f" "$f"; then
                echo "check-words: file name: $f" >&2
                status=1
            fi
        fi
        [ -f "$root/$f" ] || continue
        hits=$(grep -I -n -P -- "$WORDS" "$root/$f" 2>/dev/null || true)
        [ -n "$hits" ] || continue
        local n line limit=999999999
        case "$f" in
            CHANGELOG.md | */CHANGELOG.md)
                limit=$(awk '/^## / && !/^## Unreleased/ { print NR - 1; exit }' "$root/$f")
                limit=${limit:-999999999}
                ;;
        esac
        while IFS= read -r line; do
            n=${line%%:*}
            line=${line#*:}
            [ "$n" -le "$limit" ] || continue
            if ! allowed "$f" "$line"; then
                echo "check-words: $f:$n: ${line:0:160}" >&2
                status=1
            fi
        done <<<"$hits"
    done < <(git -C "$root" ls-files -z)
    local i
    for i in "${!globs[@]}"; do
        if [ "${used[$i]}" = 0 ]; then
            echo "check-words: $allow: entry allows nothing, remove it: ${globs[$i]}" >&2
            status=1
        fi
    done
    if [ "$status" != 0 ]; then
        echo "check-words: use leader and follower (timeTransmitter / timeReceiver for the standard's roles)," >&2
        echo "  or add a reason to $ALLOW if the name is fixed by a foreign schema or program." >&2
    fi
    return $status
}

self_test() {
    local d
    d=$(mktemp -d)
    trap 'rm -rf "$d"' RETURN
    git -C "$d" init -q
    mkdir -p "$d/scripts"
    printf 'a grandmaster and a Grandmasters list\nclock leader\n' >"$d/a.txt"
    : >"$d/allow.txt"
    git -C "$d" add -A
    check "$d" "$d/allow.txt" || { echo "self-test: clean tree failed" >&2; return 1; }
    local w1=ma w2=sla
    printf 'the %sster clock\n' "$w1" >"$d/b.txt"
    git -C "$d" add -A
    if check "$d" "$d/allow.txt" 2>/dev/null; then echo "self-test: a hit passed" >&2; return 1; fi
    printf 'b.txt\t%sster clock\tfixed by a foreign schema\n' "$w1" >"$d/allow.txt"
    check "$d" "$d/allow.txt" || { echo "self-test: allowed hit failed" >&2; return 1; }
    printf 'other.txt\t%sve\tnothing\n' "$w2" >>"$d/allow.txt"
    if check "$d" "$d/allow.txt" 2>/dev/null; then echo "self-test: stale entry passed" >&2; return 1; fi
    printf 'x\n' >"$d/${w2}ve.txt"
    printf 'b.txt\t%sster clock\tfixed by a foreign schema\n' "$w1" >"$d/allow.txt"
    git -C "$d" add -A
    if check "$d" "$d/allow.txt" 2>/dev/null; then echo "self-test: a file name passed" >&2; return 1; fi
    printf '## Unreleased\nfine\n## 1.0\nthe %sster clock\n' "$w1" >"$d/CHANGELOG.md"
    rm -f "$d/${w2}ve.txt" "$d/b.txt"
    : >"$d/allow.txt"
    git -C "$d" add -A
    check "$d" "$d/allow.txt" || { echo "self-test: a released entry was read" >&2; return 1; }
    printf '## Unreleased\nthe %sster clock\n## 1.0\n' "$w1" >"$d/CHANGELOG.md"
    git -C "$d" add -A
    if check "$d" "$d/allow.txt" 2>/dev/null; then echo "self-test: an Unreleased hit passed" >&2; return 1; fi
    echo "check-words: self-test ok"
}

case "${1:-}" in
    --self-test) self_test ;;
    '') check "$PWD" "$PWD/$ALLOW" && echo "check-words: ok" ;;
    *) echo "usage: $0 [--self-test]" >&2; exit 2 ;;
esac
