#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# A reminder and a record, not proof of identity: checks that the people
# behind a pull request have signed the Contributor Licence Agreement
# (CLA.md), that is, have a line in CLA-SIGNATURES.
#
# - A pull request opened by the maintainer (TheChaseFiore) or by
#   Dependabot is exempt. The opener is GitHub's account of who opened it,
#   not anything a commit says.
# - Any other pull request: its opener and the author of every commit must
#   each have signed. A commit that carries the maintainer's address is not
#   exempt here: anyone can set a commit's email address.
#
# A maintainer still confirms that each login added to CLA-SIGNATURES is
# that person's own before merging.
#
# Input:
# - standard input: one line per commit: its id, a tab, and the GitHub
#   login of its author (empty when GitHub could not match the author's
#   email address to an account). CI makes it with
#     gh api "repos/OWNER/REPO/pulls/N/commits" --paginate \
#       --jq '.[] | [.sha, (.author.login // "")] | @tsv'
#   That API lists at most 250 commits, so 250 or more fail.
# - CLA_PR_OPENER: the login of whoever opened the pull request (required).
# - CLA_SIGNATURES: the signatures to check against (default:
#   CLA-SIGNATURES at the top of the repository). Each signature line is
#   "LOGIN VERSION [DATE]".
# - CLA_BASE_SIGNATURES (optional): the base branch's CLA-SIGNATURES. Then
#   every signature line there must still be in CLA_SIGNATURES (lines are
#   only added), every "# CLA version" line there must be in it unchanged
#   (a changed CLA.md is a new version line, never a new hash for an old
#   one), and the CLA versions that exist are taken from it.
#
# sha256 FILE: its SHA-256 (sha256sum, or shasum on macOS).
sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

# The CLA versions that exist are the header lines
# "# CLA version V: SHA-256 HASH" (HASH: of CLA.md, as published).
#
#   scripts/check-cla.sh --self-test   tests this script, and that CLA.md's
#                                      SHA-256 is the one recorded for the
#                                      latest version
#
# In CI this script is taken from the base branch, not the pull request.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

exempt=("thechasefiore" "dependabot[bot]")
max_commits=250

lower() { tr '[:upper:]' '[:lower:]' <<<"$1"; }

# versions FILE: the CLA versions recorded in a signatures file's header.
versions() {
  sed -n 's/^# CLA version \([0-9][0-9]*\.[0-9][0-9]*\): SHA-256 [0-9a-f]\{64\}$/\1/p' "$1"
}

# signature_lines FILE: its signature lines, comments and blanks removed,
# spaces squeezed.
signature_lines() {
  sed -e 's/#.*//' -e 's/[[:space:]][[:space:]]*/ /g' -e 's/^ //' -e 's/ $//' "$1" | grep -v '^$' || true
}

check() {
  local signatures=${CLA_SIGNATURES:-CLA-SIGNATURES}
  local base=${CLA_BASE_SIGNATURES:-}
  local opener=${CLA_PR_OPENER:-}
  local summary_file=${GITHUB_STEP_SUMMARY:-/dev/null}
  {
    echo "### CLA signatures"
    echo
    echo "A reminder and a record, not proof of identity: commit authors are named by their email address, which anyone can set. A maintainer confirms that each login added to CLA-SIGNATURES is that person's own (see CONTRIBUTING.md)."
    echo
  } >>"$summary_file"

  if [ ! -f "$signatures" ]; then
    echo "check-cla: $signatures is missing"
    return 1
  fi
  if [ -z "$opener" ]; then
    echo "check-cla: CLA_PR_OPENER is not set (the login of whoever opened the pull request)"
    return 1
  fi

  local bad=0 count=0 known line sha login l
  known=$(versions "${base:-$signatures}")
  if [ -z "$known" ]; then
    echo "::error::${base:-$signatures} records no CLA version (a line \"# CLA version V: SHA-256 HASH\")"
    return 1
  fi

  if [ -n "$base" ]; then
    while IFS= read -r line; do
      if ! grep -qxF -- "$line" "$signatures"; then
        echo "::error::the line \"$line\" of the base branch's CLA-SIGNATURES is changed or missing: a recorded CLA version is never edited; a changed CLA.md gets a new version line"
        bad=1
      fi
    done < <(grep '^# CLA version ' "$base" || true)
    while IFS= read -r line; do
      if ! signature_lines "$signatures" | grep -qxF -- "$line"; then
        echo "::error::the signature line \"$line\" of the base branch is missing: lines in CLA-SIGNATURES are only ever added"
        bad=1
      fi
    done < <(signature_lines "$base")
  fi

  local signed="" v
  while IFS= read -r line; do
    read -r login v _ <<<"$line"
    if ! grep -qxF -- "${v:-}" <<<"$known"; then
      echo "::error::CLA-SIGNATURES line \"$line\": write \"LOGIN VERSION [DATE]\", VERSION one of: $(tr '\n' ' ' <<<"$known")"
      bad=1
      continue
    fi
    signed+="$(lower "$login")"$'\n'
  done < <(signature_lines "$signatures")

  # The commits, read before any decision, so that the count is checked.
  local commits=()
  while IFS=$'\t' read -r sha login || [ -n "${sha:-}" ]; do
    [ -n "$sha" ] || continue
    commits+=("$sha"$'\t'"${login:-}")
  done
  count=${#commits[@]}
  if [ "$count" = 0 ]; then
    echo "check-cla: no commits read"
    return 1
  fi
  if [ "$count" -ge "$max_commits" ]; then
    echo "::error::$count commits: GitHub lists at most $max_commits, so some cannot be checked; split the pull request"
    echo "Failed: $count commits, at or over the $max_commits that can be checked." >>"$summary_file"
    return 1
  fi

  l=$(lower "$opener")
  for e in "${exempt[@]}"; do
    if [ "$l" = "$e" ]; then
      if [ "$bad" = 1 ]; then
        echo "Failed: see the errors above." >>"$summary_file"
        return 1
      fi
      echo "Opened by $opener: exempt." >>"$summary_file"
      echo "check-cla: opened by $opener, exempt"
      return 0
    fi
  done

  if ! grep -qxF -- "$l" <<<"$signed"; then
    echo "::error::the pull request was opened by $opener, who is not in CLA-SIGNATURES; read CLA.md and add your login there (see CONTRIBUTING.md)"
    bad=1
  fi
  local c
  for c in "${commits[@]}"; do
    sha=${c%%$'\t'*}
    login=${c#*$'\t'}
    if [ -z "$login" ]; then
      echo "::error::commit ${sha:0:12}: GitHub could not match its author's email address to an account; author it with an address linked to your account (see CONTRIBUTING.md)"
      bad=1
    elif ! grep -qxF -- "$(lower "$login")" <<<"$signed"; then
      echo "::error::commit ${sha:0:12}: its author, $login, is not in CLA-SIGNATURES (in a pull request opened by someone else, no author is exempt)"
      bad=1
    fi
  done
  if [ "$bad" = 1 ]; then
    echo "Failed: see the errors above." >>"$summary_file"
    return 1
  fi
  echo "The opener and every author of the $count commits are in CLA-SIGNATURES." >>"$summary_file"
  echo "check-cla: the opener and every author of the $count commits are in CLA-SIGNATURES"
}

self_test() {
  local t fails=0 hash latest recorded
  t=$(mktemp -d)
  trap 'rm -rf "$t"' RETURN
  local h='# CLA version 0.1: SHA-256 0000000000000000000000000000000000000000000000000000000000000000'
  printf '%s\n# a comment\nalice 0.1 2027-01-01\n' "$h" >"$t/base"
  printf '%s\nalice 0.1 2027-01-01\nBob 0.1\n' "$h" >"$t/pr"
  printf '%s\nbob 0.1\n' "$h" >"$t/dropped"
  printf '%s\nalice 0.1 2027-01-01\nbob 9.9\n' "$h" >"$t/badver"
  printf '%s\nalice 0.1 2027-01-01\nbob 0.1\n' "${h%0}1" >"$t/edited"
  printf 'alice 0.1 2027-01-01\nbob 0.1\n' >"$t/unversioned"
  printf '%s\n# CLA version 0.2: SHA-256 %s\nalice 0.1 2027-01-01\nbob 0.1\n' "$h" \
    1111111111111111111111111111111111111111111111111111111111111111 >"$t/newver"
  # expect WANT NAME OPENER COMMITS [SIGNATURES]: runs the check, WANT pass or fail.
  expect() {
    local want=$1 name=$2 opener=$3 commits=$4 sigs=${5:-$t/pr} got
    if printf '%b' "$commits" | CLA_PR_OPENER=$opener CLA_SIGNATURES=$sigs \
      CLA_BASE_SIGNATURES=$t/base GITHUB_STEP_SUMMARY=/dev/null check >/dev/null 2>&1; then
      got=pass
    else
      got=fail
    fi
    if [ "$got" = "$want" ]; then
      echo "ok: $name ($got)"
    else
      echo "FAIL: $name: wanted $want, got $got"
      fails=1
    fi
  }
  expect pass "maintainer's pull request, any author" TheChaseFiore 'a\tTheChaseFiore\nb\tstranger\n'
  expect pass "Dependabot's pull request" 'dependabot[bot]' 'a\tdependabot[bot]\n'
  expect pass "signed opener, signed authors, any case" bob 'a\tBOB\nb\talice\n'
  expect fail "maintainer's address in someone else's pull request" bob 'a\tTheChaseFiore\n'
  expect fail "Dependabot's name in someone else's pull request" bob 'a\tdependabot[bot]\n'
  expect fail "unsigned opener, signed authors" carol 'a\talice\n'
  expect fail "signed opener, an unsigned author" bob 'a\tbob\nb\tcarol\n'
  expect fail "an author GitHub cannot match" bob 'a\t\n'
  expect fail "no opener given" '' 'a\tbob\n'
  expect fail "no commits" bob ''
  expect fail "a base signature removed" bob 'a\tbob\n' "$t/dropped"
  expect fail "a version that does not exist" bob 'a\tbob\n' "$t/badver"
  expect fail "the recorded hash of a version edited" bob 'a\tbob\n' "$t/edited"
  expect fail "the recorded hash of a version edited, maintainer's pull request" TheChaseFiore 'a\tTheChaseFiore\n' "$t/edited"
  expect fail "a version line removed" bob 'a\tbob\n' "$t/unversioned"
  expect pass "a new version line beside the old one" bob 'a\tbob\n' "$t/newver"
  expect fail "250 commits" TheChaseFiore "$(for i in $(seq 250); do printf 'c%s\\tTheChaseFiore\\n' "$i"; done)"

  latest=$(versions CLA-SIGNATURES | tail -n 1)
  recorded=$(sed -n "s/^# CLA version $latest: SHA-256 \([0-9a-f]\{64\}\)$/\1/p" CLA-SIGNATURES)
  hash=$(sha256 CLA.md)
  if [ -n "$latest" ] && [ "$hash" = "$recorded" ]; then
    echo "ok: CLA.md is CLA version $latest as CLA-SIGNATURES records it"
  else
    echo "FAIL: CLA.md's SHA-256 is $hash, but CLA-SIGNATURES records ${recorded:-nothing} for version ${latest:-none}: a changed CLA.md is a new version, recorded there"
    fails=1
  fi
  return "$fails"
}

if [ "${1:-}" = "--self-test" ]; then
  if self_test; then echo "check-cla: self-test passed"; exit 0; fi
  echo "check-cla: self-test FAILED"
  exit 1
fi
check
