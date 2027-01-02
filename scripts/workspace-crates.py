#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

"""What this workspace publishes, read from `cargo metadata`: never typed.

Usage: scripts/workspace-crates.py COMMAND

  order         every published crate, one per line, in publish order (a
                crate after every workspace crate it depends on):
                "name version manifest-path stability semver-features"
                (semver-features is a comma list, or "-")
  unpublished   the same lines, but only for versions that are not on
                crates.io yet (asks the sparse index, so needs the network)
  new-names     the same lines, but only for crates whose name has never
                been published: crates.io gives a trusted publisher only
                to a crate that exists, so the owner publishes the first
                version of each by hand (RELEASING.md, "A new crate")
  self-test     test the ordering and the checks on made-up metadata

Each published crate says how settled its API is, in its manifest:

    [package.metadata.anyway]
    stability = "frozen"        # or "settling"
    semver-features = ["std"]   # optional: features the semver check adds

A published crate without `stability` fails every command, so a new
crate cannot be released before someone has decided.

Standard library only. Run with `python3 -I`.
"""

import json
import subprocess
import sys
import urllib.error
import urllib.request

STABILITIES = ("frozen", "settling")
INDEX = "https://index.crates.io"


def fail(text):
    print("workspace-crates: " + text, file=sys.stderr)
    sys.exit(1)


def metadata():
    cmd = ["cargo", "metadata", "--format-version", "1", "--no-deps"]
    return json.loads(subprocess.run(cmd, check=True, capture_output=True, text=True).stdout)


def published(meta):
    """The workspace's packages that may be published, by name."""
    members = set(meta["workspace_members"])
    out = {}
    for p in meta["packages"]:
        if p["id"] not in members:
            continue
        # `publish = false` is an empty list; no key is None (any registry).
        if p.get("publish") == []:
            continue
        out[p["name"]] = p
    return out


def ordered(crates):
    """Names in publish order: a dependency before its dependents, names in
    alphabetical order where the graph leaves a choice. Dev-dependencies
    count too: `cargo publish` resolves them unless they have no version."""
    needs = {}
    for name, p in crates.items():
        needs[name] = sorted({d["name"] for d in p["dependencies"]
                              if d["name"] in crates and d["name"] != name})
    done, order = set(), []
    while len(order) < len(crates):
        ready = [n for n in sorted(crates) if n not in done and all(d in done for d in needs[n])]
        if not ready:
            left = sorted(set(crates) - done)
            fail("the crates depend on each other in a circle: " + ", ".join(left))
        done.add(ready[0])
        order.append(ready[0])
    return order


def describe(p, root):
    meta = (p.get("metadata") or {}).get("anyway") or {}
    stability = meta.get("stability")
    if stability not in STABILITIES:
        fail("%s: [package.metadata.anyway] stability must be one of %s (it is %r)"
             % (p["name"], ", ".join(STABILITIES), stability))
    features = meta.get("semver-features") or []
    for f in features:
        if f not in p["features"]:
            fail("%s: semver-features names %r, which is not a feature" % (p["name"], f))
    manifest = p["manifest_path"]
    if manifest.startswith(root + "/"):
        manifest = manifest[len(root) + 1:]
    return "%s %s %s %s %s" % (p["name"], p["version"], manifest, stability,
                               ",".join(features) or "-")


def on_crates_io(name, version):
    """Whether name@version is in the sparse index."""
    return version in (index_versions(name) or ())


def index_versions(name):
    """The versions of `name` in the sparse index; None when the name has
    never been published."""
    n = name.lower()
    if len(n) == 1:
        path = "1/" + n
    elif len(n) == 2:
        path = "2/" + n
    elif len(n) == 3:
        path = "3/%s/%s" % (n[0], n)
    else:
        path = "%s/%s/%s" % (n[:2], n[2:4], n)
    request = urllib.request.Request("%s/%s" % (INDEX, path),
                                     headers={"User-Agent": "release-check"})
    try:
        with urllib.request.urlopen(request, timeout=30) as answer:
            lines = answer.read().decode().splitlines()
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return None
        fail("crates.io's index answered %d for %s" % (e.code, name))
    except OSError as e:
        fail("could not reach crates.io's index for %s: %s" % (name, e))
    return [json.loads(line)["vers"] for line in lines if line.strip()]


def self_test():
    def pkg(name, deps=(), publish=None, stability="frozen"):
        return {"id": name, "name": name, "version": "1.0.0", "publish": publish,
                "manifest_path": "/w/crates/%s/Cargo.toml" % name, "features": {"std": []},
                "metadata": {"anyway": {"stability": stability}} if stability else None,
                "dependencies": [{"name": d, "kind": None, "path": "/w/crates/" + d}
                                 if d.startswith("anyway-b") or d.startswith("anyway-a") or d.startswith("anyway-c")
                                 else {"name": d, "kind": "dev"} for d in deps]}
    meta = {"workspace_root": "/w",
            "workspace_members": ["anyway-c", "anyway-a", "anyway-b", "anyway-private"],
            "packages": [pkg("anyway-c", ["anyway-b", "libc"]), pkg("anyway-a"),
                         pkg("anyway-b", ["anyway-a"]), pkg("anyway-private", publish=[])]}
    crates = published(meta)
    assert sorted(crates) == ["anyway-a", "anyway-b", "anyway-c"], crates
    assert ordered(crates) == ["anyway-a", "anyway-b", "anyway-c"]
    assert describe(crates["anyway-c"], "/w") == "anyway-c 1.0.0 crates/anyway-c/Cargo.toml frozen -"
    print("workspace-crates: self-test passed")


def main():
    command = sys.argv[1] if len(sys.argv) == 2 else ""
    if command == "self-test":
        self_test()
        return
    if command not in ("order", "unpublished", "new-names"):
        print(__doc__.strip(), file=sys.stderr)
        sys.exit(2)
    meta = metadata()
    crates = published(meta)
    lines = []
    for name in ordered(crates):
        line = describe(crates[name], meta["workspace_root"])
        if command == "unpublished" and on_crates_io(name, crates[name]["version"]):
            continue
        if command == "new-names" and index_versions(name) is not None:
            continue
        lines.append(line)
    # Nothing to say is no line at all, not an empty one.
    for line in lines:
        print(line)


if __name__ == "__main__":
    main()
