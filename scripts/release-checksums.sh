#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Downloads the published .crate file of each crate@version given, checks
# its SHA-256 against the `cksum` in the registry's sparse index, and
# writes SHA256SUMS (the format `sha256sum -c` reads) for the release
# page. Fails, and writes nothing, if any file differs from the index.
#
# Usage: scripts/release-checksums.sh [-o DIR] crate@version ...
#   e.g. scripts/release-checksums.sh anyway-dns@0.1.0-beta.8 anyway-stream-proto@0.1.0-beta.8
#
# Environment:
#   CRATES_INDEX_URL  sparse index root (default https://index.crates.io)
#   CRATES_DL_URL     download root (default: the "dl" of the index's
#                     config.json, which is https://static.crates.io/crates
#                     for crates.io; a "dl" with {crate} markers is not
#                     supported). Files are read from
#                     $CRATES_DL_URL/<name>/<name>-<version>.crate
#
# -o DIR is where the .crate files and SHA256SUMS go (default ./release-assets).
# DIR is not touched unless every file matches; any SHA256SUMS already there
# is removed first on success only.

set -euo pipefail

index="${CRATES_INDEX_URL:-https://index.crates.io}"
index="${index%/}"
out="release-assets"

usage() { sed -n '6,24p' "$0" | sed 's/^# \{0,1\}//'; }
while getopts "o:h" opt; do
  case "$opt" in
    o) out="$OPTARG" ;;
    h) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done
shift $((OPTIND - 1))
if [ "$#" -eq 0 ]; then
  echo "release-checksums: give at least one crate@version" >&2
  exit 2
fi

if command -v sha256sum >/dev/null 2>&1; then
  sha256() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
  sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
  echo "release-checksums: need sha256sum or shasum" >&2
  exit 2
fi

fetch() { curl --fail --silent --show-error --location --retry 3 "$@"; }

dl="${CRATES_DL_URL:-}"
if [ -z "$dl" ]; then
  dl=$(fetch "$index/config.json" | sed -n 's/.*"dl" *: *"\([^"]*\)".*/\1/p')
  if [ -z "$dl" ]; then
    echo "release-checksums: no \"dl\" in $index/config.json; set CRATES_DL_URL" >&2
    exit 1
  fi
fi
dl="${dl%/}"

# The index path of a crate name (lower case): 1/a, 2/ab, 3/a/abc, ab/cd/name.
index_path() {
  local n="$1"
  case "${#n}" in
    1) echo "1/$n" ;;
    2) echo "2/$n" ;;
    3) echo "3/${n:0:1}/$n" ;;
    *) echo "${n:0:2}/${n:2:2}/$n" ;;
  esac
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
sums="$tmp/SHA256SUMS"
: >"$sums"
bad=0

# Each crate@version once: a repeat would move the file twice.
dups=$(printf '%s\n' "$@" | sort | uniq -d)
if [ -n "$dups" ]; then
  echo "release-checksums: repeated: $dups" >&2
  exit 2
fi

for spec in "$@"; do
  name="${spec%@*}"
  vers="${spec#*@}"
  if [ "$name" = "$spec" ] || [ -z "$name" ] || [ -z "$vers" ] \
    || [[ ! "$name" =~ ^[A-Za-z0-9_-]+$ ]] || [[ ! "$vers" =~ ^[0-9A-Za-z.+-]+$ ]]; then
    echo "release-checksums: bad spec '$spec' (want crate@version)" >&2
    exit 2
  fi
  lname=$(LC_ALL=C tr 'A-Z' 'a-z' <<<"$name")
  file="$name-$vers.crate"

  # crates.io writes one compact JSON object per line, so the version and
  # its closing quote match exactly; that is a format assumption.
  line=$(fetch "$index/$(index_path "$lname")" | grep -F "\"vers\":\"$vers\"" || true)
  want=$(sed -n 's/.*"cksum":"\([0-9a-f]\{64\}\)".*/\1/p' <<<"$line" | head -n1)
  if [ -z "$want" ]; then
    echo "FAIL $file: no cksum for that version in the index" >&2
    bad=1
    continue
  fi
  if grep -q '"yanked":true' <<<"$line"; then
    echo "note $file: yanked in the index"
  fi

  fetch -o "$tmp/$file" "$dl/$name/$file"
  got=$(sha256 "$tmp/$file")
  if [ "$got" = "$want" ]; then
    echo "ok   $file  $got"
    printf '%s  %s\n' "$got" "$file" >>"$sums"
  else
    echo "FAIL $file: downloaded $got, index says $want" >&2
    bad=1
  fi
done

if [ "$bad" != 0 ]; then
  echo "release-checksums: mismatch or missing entry; nothing written" >&2
  exit 1
fi

mkdir -p "$out"
rm -f "$out/SHA256SUMS"
for spec in "$@"; do
  f="${spec%@*}-${spec#*@}.crate"
  mv -f "$tmp/$f" "$out/$f"
done
LC_ALL=C sort -k2 "$sums" >"$out/SHA256SUMS"
echo "release-checksums: $# crate(s) match the index; wrote $out/SHA256SUMS"
echo "check later with: (cd $out && sha256sum -c SHA256SUMS)"
