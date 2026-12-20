#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Fails if a tracked source file (Rust, shell, Python, C, Objective-C, Swift, the
# routing page's HTML, CSS and JavaScript, or a workflow) does not carry the
# licence header in its first ten lines, as CONTRIBUTING.md asks: an
# `SPDX-License-Identifier: AGPL-3.0-or-later` line and a `Copyright` line.
# Manifests, lock files, text and documentation are not source files here.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
missing=0
while IFS= read -r f; do
  head=$(head -n 10 "$f")
  if ! grep -q 'SPDX-License-Identifier: AGPL-3.0-or-later$' <<<"$head"; then
    echo "check-licence-notice: no 'SPDX-License-Identifier: AGPL-3.0-or-later' line in the first ten lines: $f"
    missing=1
  elif ! grep -q 'Copyright (C) [0-9]' <<<"$head"; then
    echo "check-licence-notice: no 'Copyright (C) <year> <holder>' line in the first ten lines: $f"
    missing=1
  fi
done < <(git ls-files -- '*.rs' '*.sh' '*.py' '*.c' '*.h' '*.m' '*.swift' '*.html' '*.css' '*.mjs' '*.js' '.github/workflows/*.yml')
if [ "$missing" = 1 ]; then
  echo "check-licence-notice: add the header (see CONTRIBUTING.md, \"Licence of contributions\")"
  exit 1
fi
echo "check-licence-notice: every source file carries the header"
