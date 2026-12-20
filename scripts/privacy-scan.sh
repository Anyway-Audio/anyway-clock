#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Fails if the tracked files, or the files of any crate `cargo publish`
# would upload, hold private network detail. The scan itself is
# scripts/privacy-scan.py (Python 3.11 or later, standard library only);
# `scripts/privacy-scan.sh --help` says what it looks for.
#
# Usage: scripts/privacy-scan.sh [--no-packages] [--allowlist FILE] [--dir DIR]
#   --no-packages   scan the tracked files only, not the packaged crates
#   --allowlist F   use F as the allow-list (default scripts/privacy-allowlist.txt)
#   --dir DIR       scan every file under DIR instead of the repository
#                   (no git, no packages; for the script's own tests)
# Exit status: 0 clean, 1 findings, 2 a file or command it could not use.
# Optional: ANYWAY_CLOCK_PRIVACY_DENYLIST=<file of private strings, never committed>

set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
exec python3 -I "$here/privacy-scan.py" "$@"
