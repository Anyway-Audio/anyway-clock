#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Checks a release tag before anything is published from it: the checkout
# is that tag's commit, the tag is `v<version>` for the one version every
# published crate of the workspace has, and the commit is on main
# (origin/main, or main where there is no remote).
#
# With a commit as well, the tag need not exist yet: the checkout must be
# that commit, given by its full id, and everything else is checked as it
# will be for the tag. That is the dry run before the tag is made; a
# pushed tag cannot be moved.
#
# Usage: scripts/check-release-tag.sh v0.1.0-beta.8 [COMMIT]

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
tag=${1:?usage: scripts/check-release-tag.sh TAG [COMMIT]}
given=${2:-}

versions=$(python3 -I scripts/workspace-crates.py order | awk '{ print $2 }' | sort -u)
if [ "$(wc -l <<<"$versions")" != 1 ] || [ -z "$versions" ]; then
  echo "check-release-tag: the published crates do not share one version:" $versions >&2
  exit 1
fi
if [ "$tag" != "v$versions" ]; then
  echo "check-release-tag: the tag is $tag, but the workspace's version is $versions (want v$versions)" >&2
  exit 1
fi
if [ -n "$given" ]; then
  if ! [[ "$given" =~ ^[0-9a-f]{40}$ ]]; then
    echo "check-release-tag: the commit must be a full commit id (40 hex digits)" >&2
    exit 1
  fi
  commit=$given
  what="commit $commit, to be tagged $tag,"
else
  commit=$(git rev-parse --verify --quiet "refs/tags/$tag^{commit}") || {
    echo "check-release-tag: there is no tag $tag here" >&2
    exit 1
  }
  what=$tag
fi
if [ "$(git rev-parse HEAD)" != "$commit" ]; then
  if [ -n "$given" ]; then
    echo "check-release-tag: HEAD is not the given commit $given" >&2
  else
    echo "check-release-tag: HEAD is not the commit of $tag" >&2
  fi
  exit 1
fi
main=origin/main
git rev-parse --verify --quiet "$main" >/dev/null || main=main
if ! git merge-base --is-ancestor "$commit" "$main"; then
  echo "check-release-tag: $tag ($commit) is not on $main" >&2
  exit 1
fi
if ! grep -q "^## $versions\b" CHANGELOG.md; then
  echo "check-release-tag: CHANGELOG.md has no section '## $versions'" >&2
  exit 1
fi
echo "check-release-tag: $what is version $versions, on $main, with its CHANGELOG section"
