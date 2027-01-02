# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

"""Writes the licence notices of the crates linked into a release's programs,
`anyway-clock` and `anyway-clock-aes70`.

Usage: python3 scripts/third-party-notices.py --target TRIPLE [-o FILE]

Run from the repository (it runs `cargo metadata --locked --filter-platform
TRIPLE`, which downloads the crates' sources if they are not there yet).
It walks the normal dependencies of both programs' packages for that target (not dev
or build dependencies, and not proc-macro crates or their dependencies,
which run in the compiler and are not linked), and for each crate from a
registry writes its name, version, licence expression and repository, then
the text of every licence file in its package, from its top folder and from below (LICENSE*, LICENCE*, COPYING*,
NOTICE*, COPYRIGHT*, UNLICENSE*, and the manifest's `license-file`).
Identical texts are written once, with every crate that carries them.
The project's own crates are under LICENSE and are not listed.

Python 3.11 or later, standard library only. Exit status 0 on success, 1
if `cargo metadata` fails or one of the packages is not in its output.
"""

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys

ROOT_PACKAGES = ("anyway-clock-cli", "anyway-clock-aes70")
LICENCE_FILE = re.compile(r"^(licen[cs]e|copying|notice|copyright|unlicense)", re.I)


def metadata(target):
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", target],
        check=True,
        stdout=subprocess.PIPE,
        stdin=subprocess.DEVNULL,
    ).stdout
    return json.loads(out)


def linked_packages(meta):
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    roots = [p["id"] for p in meta["packages"] if p["name"] in ROOT_PACKAGES and p["source"] is None]
    if len(roots) != len(ROOT_PACKAGES):
        raise SystemExit(f"third-party-notices: {ROOT_PACKAGES} not found once each in cargo metadata")
    seen = set()
    stack = list(roots)
    while stack:
        pid = stack.pop()
        if pid in seen:
            continue
        pkg = packages[pid]
        if any("proc-macro" in t["kind"] for t in pkg["targets"]):
            continue
        seen.add(pid)
        for dep in nodes[pid]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]):
                stack.append(dep["pkg"])
    return [packages[p] for p in seen if packages[p]["source"] is not None]


SKIP_DIRS = {"target", ".git", "node_modules"}


def licence_texts(pkg):
    """Every licence file of a crate's package, from its top folder and from below (a crate may
    carry a vendored part under its own licence, as ring's third_party/fiat, or another
    project's files, as schemas/<set>/LICENSE). Names are relative to the crate; a file whose
    text is already given for this crate is not given twice."""
    folder = os.path.dirname(pkg["manifest_path"])
    names = set()
    for root, dirs, files in os.walk(folder):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
        for name in files:
            if LICENCE_FILE.match(name) and os.path.isfile(os.path.join(root, name)):
                names.add(os.path.relpath(os.path.join(root, name), folder))
    if pkg.get("license_file"):
        names.add(os.path.normpath(pkg["license_file"]))
    texts = []
    seen = set()
    for name in sorted(names, key=lambda n: (n.count(os.sep), n)):
        path = os.path.join(folder, name)
        try:
            with open(path, "rb") as f:
                text = f.read().decode("utf-8", "replace")
        except OSError:
            continue
        key = hashlib.sha256(text.encode("utf-8")).hexdigest()
        if key in seen:
            continue
        seen.add(key)
        texts.append((name.replace(os.sep, "/"), text))
    return texts


def system_entries():
    """What is linked in and is not a crate: Rust's standard library, which every Rust program
    has (its texts are those of the crates below)."""
    return ["- Rust standard library (std, core, alloc, built with the Rust toolchain): MIT OR Apache-2.0 (https://github.com/rust-lang/rust)"]


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--target", required=True)
    ap.add_argument("-o", "--output", default="-")
    args = ap.parse_args()

    try:
        meta = metadata(args.target)
    except subprocess.CalledProcessError as e:
        print(f"third-party-notices: cargo metadata failed ({e.returncode})", file=sys.stderr)
        return 1
    crates = sorted(linked_packages(meta), key=lambda p: (p["name"], p["version"]))

    lines = [
        "Third-party software in the programs `anyway-clock` and `anyway-clock-aes70`",
        "",
        f"Target: {args.target}. Both programs are under the GNU Affero",
        "General Public License, version 3 or later (LICENSE). They are linked with",
        "crates among those below, each under its own licence. Each crate's licence",
        "expression is as its manifest gives it; the texts follow the list,",
        "each identical text once.",
        "",
    ]
    by_text = {}
    order = []
    for pkg in crates:
        label = f"{pkg['name']} {pkg['version']}"
        lines.append(f"- {label}: {pkg.get('license') or 'see its licence file'}"
                     + (f" ({pkg['repository']})" if pkg.get("repository") else ""))
        texts = licence_texts(pkg)
        if not texts:
            lines.append("  (no licence file in the published package)")
        for name, text in texts:
            key = hashlib.sha256(text.encode("utf-8")).hexdigest()
            if key not in by_text:
                by_text[key] = (text, [])
                order.append(key)
            by_text[key][1].append(f"{label} ({name})")
    lines += system_entries()
    lines.append("")
    for key in order:
        text, users = by_text[key]
        lines.append("=" * 72)
        lines.append("Used by: " + ", ".join(users))
        lines.append("=" * 72)
        lines.append("")
        lines.append(text.rstrip())
        lines.append("")

    body = "\n".join(lines) + "\n"
    if args.output == "-":
        sys.stdout.write(body)
    else:
        with open(args.output, "w", encoding="utf-8", newline="\n") as f:
            f.write(body)
        print(f"third-party-notices: {len(crates)} crates, {len(order)} distinct texts, wrote {args.output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
