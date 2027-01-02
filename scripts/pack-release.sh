#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Packs a release archive: the program, and what installs it (the units, the
# provisioning scripts, the examples, the docs), laid out as the repository
# is, so that provision/provision.sh runs from the unpacked folder. Only
# files git tracks are taken, so no site/ folder ever is. anyway-ntpd is left
# out: nothing installs it yet.
#
# The AES70 face, anyway-clock-aes70, is taken from beside PROGRAM.
#
# Usage: scripts/pack-release.sh VERSION TARGET PROGRAM OUTDIR
set -euo pipefail
[ $# -eq 4 ] || { echo "usage: pack-release.sh VERSION TARGET PROGRAM OUTDIR" >&2; exit 2; }
version=$1 target=$2 program=$3
mkdir -p "$4"
out="$(cd "$4" && pwd)"
program="$(realpath "$program")"
face="$(dirname "$program")/anyway-clock-aes70"
cd "$(dirname "$0")/.."

said="$("$program" version)"
[ "$said" = "anyway-clock $version" ] || { echo "pack-release: $program says '$said', not 'anyway-clock $version'" >&2; exit 1; }
said="$("$face" version)"
[ "$said" = "anyway-clock-aes70 $version" ] || { echo "pack-release: $face says '$said', not 'anyway-clock-aes70 $version'" >&2; exit 1; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
name="anyway-clock-$version-$target"
mkdir "$work/$name"
git ls-files -z -- contrib provision monitor examples docs \
    LICENSE NOTICE README.md CHANGELOG.md COMMERCIAL.md TRADEMARKS.md SECURITY.md \
    ':!docs/wiki' ':!*anyway-ntpd*' |
    tar --null -T - -cf - | tar -xf - -C "$work/$name"
install -m 755 "$program" "$work/$name/anyway-clock"
install -m 755 "$face" "$work/$name/anyway-clock-aes70"
python3 -I scripts/third-party-notices.py --target "$target" -o "$work/$name/THIRD-PARTY-NOTICES.txt"
tar -C "$work" --owner=0 --group=0 --numeric-owner -czf "$out/$name.tar.gz" "$name"
echo "pack-release: $out/$name.tar.gz"
