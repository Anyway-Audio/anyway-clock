# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

"""The privacy scan; run it through scripts/privacy-scan.sh.

Fails if the tracked files, or the files of any crate `cargo publish`
would upload, hold private network detail. It fails closed: a file that
is listed but cannot be found or read, a `cargo package --list` that
fails, or a malformed allow-list stops the scan with status 2.

(a) Generic patterns, which need no list of secrets:
    - private IPv4 addresses (dotted, or Rust's `Ipv4Addr::new(a, b, c,
      d)` and `Ipv4Addr::from([a, b, c, d])`): 10/8, 172.16/12,
      192.168/16, 100.64/10 (carrier-grade NAT and overlay networks),
      169.254/16 (link-local). Documentation ranges, loopback, 0.0.0.0,
      multicast and public addresses are not reported; nor are the bases
      of the private ranges (10.0.0.0 and so on), which name a range.
    - IPv6 unique-local (fc00::/7, overlay networks included) and
      link-local (fe80::/10) addresses, written out or as Rust's
      `Ipv6Addr::new` with such a first segment; a range's base with its
      prefix (`fe80::/10`) names a range and is not reported.
    - MAC addresses and EUI-64 clock identities (with `:` or `-`, as 16
      hex digits with `fffe` in the middle, as `xxxxxx.fffe.xxxxxx`, or
      as eight `0x` bytes with `0xff, 0xfe` in the middle) unless
      obviously synthetic: a group address, all octets the same, a
      device part below 0x000100, or a device part counting up (123456).
    - host names ending .local, .lan, .home or .internal, except the
      protocol's own names (a label that starts with `_`, as in
      `_ravenna._tcp.local`), and Rust's `self.local` and method calls
      such as `sim.local(1)`.
    - home folders: /home/<name>, /Users/<name>, C:\\Users\\<name>, except
      placeholder names (user, you, runner, Public, ...).
    - mail addresses, except no-reply forms and documentation domains
      (example.com/.net/.org, .example, .test, .invalid, .localhost).
    Binary files (any NUL byte) are scanned as text, byte for byte, and
    listed by name.
(b) An optional private deny-list: a file of fixed strings, one per line
    (`#` starts a comment), matched without regard to case. Its path is
    given in ANYWAY_CLOCK_PRIVACY_DENYLIST; it is never committed. A match is
    reported by file and line only, never by the text matched. Host
    names of real machines, SSIDs and serial numbers are found by the
    deny-list only.

The allow-list (scripts/privacy-allowlist.txt), one entry per line:
    path PATH -- reason                skip the file at PATH (exact path)
    match TOKEN GLOB COUNT -- reason   TOKEN occurs exactly COUNT times
                                       in the files GLOB matches
GLOB is a shell pattern on the path from the repository's top (`*`
crosses `/`); TOKEN is written as the scan reports it. A `match` entry
whose count is not met exactly, more or fewer, is a finding: a new
occurrence of an allowed token fails until its entry is updated.

Exit status: 0 clean, 1 findings, 2 a file or command the scan could not
use, or a usage error.
"""

import fnmatch
import os
import re
import subprocess
import sys
import tomllib


class ScanError(Exception):
    pass


def fail(message):
    raise ScanError(message)


# ---- Patterns. Each yields (kind, token) or nothing for a match.

IPV4 = re.compile(r"(?<![0-9.])(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})(?![0-9]|\.[0-9])")
IPV4_RUST = re.compile(r"Ipv4Addr::(?:new|from)\(\[? *(\d{1,3}), *(\d{1,3}), *(\d{1,3}), *(\d{1,3})")
IPV6 = re.compile(
    r"(?<![0-9a-z:.])((?:f[cd][0-9a-f]{2}|fe[89ab][0-9a-f]):[0-9a-f:]*)(%[0-9a-z_.-]+)?(/\d{1,3})?(?![0-9a-z])",
    re.I,
)
IPV6_RUST = re.compile(r"Ipv6Addr::new\(\s*0x(f[cd][0-9a-f]{2}|fe[89ab][0-9a-f])\b", re.I)
HEX = "[0-9A-Fa-f]"
MAC = re.compile(rf"(?<![0-9A-Za-z:-]){HEX}{{2}}([:-]){HEX}{{2}}(?:\1{HEX}{{2}}){{4}}(?:\1{HEX}{{2}}\1{HEX}{{2}})?(?![0-9A-Za-z]|[:-]{HEX})")
EUI_HEX = re.compile(rf"(?<![0-9A-Za-z])(?:0x)?{HEX}{{6}}[Ff]{{2}}[Ff][Ee]{HEX}{{6}}(?![0-9A-Za-z])")
EUI_PTP4L = re.compile(rf"(?<![0-9A-Za-z.]){HEX}{{6}}\.[Ff]{{2}}[Ff][Ee]\.{HEX}{{6}}(?![0-9A-Za-z])")
EUI_BYTES = re.compile(
    rf"0x{HEX}{{2}}, *0x{HEX}{{2}}, *0x{HEX}{{2}}, *0x[Ff]{{2}}, *0x[Ff][Ee], *0x{HEX}{{2}}, *0x{HEX}{{2}}, *0x{HEX}{{2}}"
)
HOST = re.compile(r"(?<![A-Za-z0-9_.-])((?:[A-Za-z0-9_-]+\.)+(?:local|lan|home|internal))\.?(?![A-Za-z0-9_-])", re.I)
HOME = re.compile(r"/(?:home|Users)/([A-Za-z0-9._-]+)")
WIN_HOME = re.compile(r"\b[A-Za-z]:(?:\\{1,2}|/)Users(?:\\{1,2}|/)([A-Za-z0-9._ -]+?)(?=\\|/|\"|'|\s|$)", re.I)
MAIL = re.compile(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}\b")

PLACEHOLDER_HOMES = {
    "user", "users", "username", "you", "yourname", "me", "name", "someone",
    "example", "runner", "shared", "guest", "public", "default", "all users",
}


def private_v4(octets):
    if any(o > 255 for o in octets):
        return False
    a, b = octets[0], octets[1]
    if octets in ([10, 0, 0, 0], [172, 16, 0, 0], [192, 168, 0, 0], [100, 64, 0, 0], [169, 254, 0, 0], [169, 254, 255, 255]):
        return False
    return (a == 10 or (a == 172 and 16 <= b <= 31) or (a == 192 and b == 168)
            or (a == 100 and 64 <= b <= 127) or (a == 169 and b == 254))


def canon_hw(text):
    digits = re.sub(r"[^0-9a-f]", "", text.lower().replace("0x", ""))
    return "-".join(digits[i:i + 2] for i in range(0, len(digits), 2))


def synthetic_hw(c):
    o = c.split("-")
    if len(o) not in (6, 8):
        return True
    if int(o[0], 16) & 1:
        return True  # a group address: multicast, PTP, broadcast
    if all(x == o[0] for x in o):
        return True
    nic = "".join(o[-3:])
    if int(nic, 16) < 256:
        return True
    d = [int(ch, 16) for ch in nic]
    return all(0 <= d[i + 1] - d[i] <= 1 for i in range(5))


def findings_in_line(line):
    for m in IPV4.finditer(line):
        octets = [int(x) for x in m.groups()]
        if private_v4(octets):
            yield "private IPv4 address", m.group(0)
    for m in IPV4_RUST.finditer(line):
        octets = [int(x) for x in m.groups()]
        if private_v4(octets):
            yield "private IPv4 address", ".".join(m.groups())
    for m in IPV6.finditer(line):
        addr, zone, prefix = m.group(1), m.group(2), m.group(3)
        if addr.count(":") < 2:
            continue  # not an address: `fd00:` alone, a label, a time
        if prefix and not zone and addr.endswith("::"):
            continue  # a range by its base: fc00::/7, fe80::/10
        yield "private IPv6 address", m.group(0).lower()
    for m in IPV6_RUST.finditer(line):
        yield "private IPv6 address", "Ipv6Addr::new(0x" + m.group(1).lower()
    for pattern in (MAC, EUI_HEX, EUI_PTP4L, EUI_BYTES):
        for m in pattern.finditer(line):
            c = canon_hw(m.group(0))
            if not synthetic_hw(c):
                yield ("EUI-64 clock identity" if len(c.split("-")) == 8 else "MAC address"), c
    for m in HOST.finditer(line):
        name = m.group(1)
        labels = name.lower().split(".")
        if any(label.startswith("_") for label in labels) or labels[0] == "self":
            continue
        if line[m.end():m.end() + 1] == "(":
            continue  # a method call in code (`sim.local(1)`), not a host
        yield "host name", name.lower()
    for m in HOME.finditer(line):
        if m.group(1).lower() not in PLACEHOLDER_HOMES:
            yield "home folder", m.group(0)
    for m in WIN_HOME.finditer(line):
        if m.group(1).strip().lower() not in PLACEHOLDER_HOMES:
            yield "home folder", m.group(0)
    for m in MAIL.finditer(line):
        t = m.group(0).lower()
        local, dom = t.split("@", 1)
        if local in ("noreply", "no-reply", "donotreply", "do-not-reply"):
            continue
        if re.search(r"(^|\.)noreply\.github\.com$", dom) or t == "git@github.com":
            continue
        if re.fullmatch(r"example\.(com|net|org)|localhost", dom) or re.search(r"\.(example|test|invalid|localhost)$", dom):
            continue
        yield "mail address", m.group(0)


# ---- The allow-list.

def read_allowlist(path, shown):
    paths, matches = [], []
    if path is None:
        return paths, matches
    try:
        with open(path, encoding="utf-8") as f:
            lines = f.read().split("\n")
    except OSError as e:
        fail(f"cannot read the allow-list {shown}: {e.strerror}")
    for n, line in enumerate(lines, 1):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        rule, sep, reason = line.partition(" -- ")
        if not sep or not reason.strip():
            fail(f"{shown}:{n}: entry has no ' -- reason'")
        fields = rule.split()
        if fields[0] == "path" and len(fields) == 2:
            paths.append({"line": n, "path": fields[1], "used": False})
        elif fields[0] == "match" and len(fields) == 4 and fields[3].isdigit() and int(fields[3]) > 0:
            matches.append({"line": n, "token": fields[1], "glob": fields[2], "count": int(fields[3]), "hits": []})
        elif fields[0] in ("path", "match"):
            fail(f"{shown}:{n}: want 'path PATH -- reason' or 'match TOKEN GLOB COUNT -- reason'")
        else:
            fail(f"{shown}:{n}: unknown kind '{fields[0]}'")
    return paths, matches


# ---- The files.

def run(cmd, cwd):
    try:
        p = subprocess.run(cmd, cwd=cwd, capture_output=True)
    except OSError as e:
        fail(f"cannot run {cmd[0]}: {e.strerror}")
    if p.returncode != 0:
        fail(f"{' '.join(cmd)} failed:\n{p.stderr.decode(errors='replace')}")
    return p.stdout


def tracked_files(root):
    out = run(["git", "ls-files", "-z"], root)
    return [os.fsdecode(p) for p in out.split(b"\0") if p]


def all_files(root):
    found = []
    for top, dirs, files in os.walk(root):
        dirs.sort()
        for name in sorted(files):
            found.append(os.path.relpath(os.path.join(top, name), root))
    return found


def packaged_files(root, tracked):
    """(source path, crate) for every file of every publishable crate."""
    out, crates = [], 0
    for manifest in tracked:
        if os.path.basename(manifest) != "Cargo.toml":
            continue
        try:
            with open(os.path.join(root, manifest), "rb") as f:
                data = tomllib.load(f)
        except (OSError, tomllib.TOMLDecodeError) as e:
            fail(f"cannot read {manifest}: {e}")
        package = data.get("package")
        if package is None or package.get("publish") is False:
            continue
        name = package["name"]
        readme = package.get("readme")
        readme = readme if isinstance(readme, str) else None
        listing = run(["cargo", "package", "--list", "--allow-dirty", "--quiet", "--manifest-path", manifest], root)
        crates += 1
        cdir = os.path.dirname(manifest)
        for entry in os.fsdecode(listing).splitlines():
            if entry in ("Cargo.toml", "Cargo.lock", ".cargo_vcs_info.json"):
                continue  # generated from files scanned anyway
            if entry == "Cargo.toml.orig":
                src = manifest
            elif readme and entry == os.path.basename(readme) and not os.path.exists(os.path.join(root, cdir, entry)):
                src = os.path.join(cdir, readme)
            else:
                src = os.path.join(cdir, entry)
            src = os.path.relpath(os.path.normpath(os.path.join(root, src)), root)
            if not os.path.isfile(os.path.join(root, src)):
                fail(f"{name} packages '{entry}', which is not a file here ({src})")
            out.append((src, name))
    return out, crates


def read_file(root, rel):
    full = os.path.join(root, rel)
    try:
        if os.path.islink(full):
            return os.fsencode(os.readlink(full))  # git stores the link's text
        with open(full, "rb") as f:
            return f.read()
    except FileNotFoundError:
        fail(f"listed but not found: {rel}")
    except OSError as e:
        fail(f"cannot read {rel}: {e.strerror}")


def main(argv):
    packages, allowlist, scan_dir = True, None, None
    args = list(argv)
    while args:
        a = args.pop(0)
        if a == "--no-packages":
            packages = False
        elif a == "--allowlist" and args:
            allowlist = os.path.abspath(args.pop(0))
        elif a == "--dir" and args:
            scan_dir = args.pop(0)
        elif a in ("-h", "--help"):
            print(__doc__)
            return 0
        else:
            print(f"privacy-scan: unknown or incomplete argument: {a}", file=sys.stderr)
            return 2

    if scan_dir is not None:
        root = os.path.abspath(scan_dir)
        packages = False
        listed = all_files(root)
    else:
        root = os.fsdecode(run(["git", "rev-parse", "--show-toplevel"], os.getcwd()).strip())
        listed = tracked_files(root)
        if allowlist is None:
            allowlist = os.path.join(root, "scripts", "privacy-allowlist.txt")
            if not os.path.isfile(allowlist):
                fail("no allow-list at scripts/privacy-allowlist.txt")
    shown = os.path.relpath(allowlist, root) if allowlist else None
    if allowlist is not None and not os.path.exists(allowlist) and scan_dir is not None:
        allowlist = None  # a test may scan with no allow-list
    path_rules, match_rules = read_allowlist(allowlist, shown)

    crates, untracked = 0, []
    if packages:
        pkg, crates = packaged_files(root, listed)
        known = set(listed)
        untracked = sorted({src for src, _ in pkg if src not in known})
        listed = listed + untracked

    scan, skipped = [], 0
    for rel in sorted(set(listed)):
        rule = next((r for r in path_rules if r["path"] == rel), None)
        if rule:
            rule["used"] = True
            skipped += 1
        else:
            scan.append(rel)

    raw, binaries = [], []
    deny_entries = None
    deny_hits = []
    deny_var = "ANYWAY_CLOCK_PRIVACY_DENYLIST"
    deny_path = os.environ.get(deny_var, "")
    if deny_path:
        try:
            with open(deny_path, encoding="utf-8") as f:
                deny_entries = [l.strip().lower() for l in f if l.strip() and not l.lstrip().startswith("#")]
        except OSError:
            fail(deny_var + " names no readable file")

    def scan_text(rel, text):
        for n, line in enumerate(text.split("\n"), 1):
            for kind, token in findings_in_line(line):
                raw.append((rel, n, kind, token))
            if deny_entries:
                low = line.lower()
                if any(e in low for e in deny_entries):
                    deny_hits.append(f"{rel}:{n}: deny-list entry (text not shown)")

    for rel in scan:
        data = read_file(root, rel)
        if b"\0" in data:
            binaries.append(rel)
        scan_text(rel, data.decode("latin-1"))  # byte for byte, as `grep -a`
    for rel in scan:
        scan_text("(file names)", rel)

    findings = []
    for rel, n, kind, token in raw:
        rule = next((r for r in match_rules if r["token"] == token and fnmatch.fnmatchcase(rel, r["glob"]) and rel != "(file names)"), None)
        if rule:
            rule["hits"].append((rel, n, kind, token))
        else:
            findings.append(f"{rel}:{n}: {kind}: {token}")
    for r in match_rules:
        if r["hits"] and len(r["hits"]) != r["count"]:
            for rel, n, kind, token in r["hits"]:
                findings.append(f"{rel}:{n}: {kind}: {token} (allow-list {shown}:{r['line']} allows {r['count']}, found {len(r['hits'])})")
        elif not r["hits"]:
            findings.append(f"{shown}:{r['line']}: allow-list entry for {r['token']} in {r['glob']} matched nothing: remove it")
    findings += deny_hits

    if deny_entries is None:
        print("privacy-scan: deny-list not given, generic patterns only")
    else:
        print(f"privacy-scan: deny-list given, {len(deny_entries)} entries")
    print(f"privacy-scan: {len(scan)} files scanned ({skipped} skipped by path rules), {crates} packaged crates")
    if packages:
        print(f"privacy-scan: packaged files not tracked by git: {len(untracked)}")
        for rel in untracked:
            print(f"  untracked, packaged: {rel}")
    for rel in binaries:
        print(f"privacy-scan: binary, scanned as text: {rel}")
    for r in path_rules:
        if not r["used"]:
            print(f"privacy-scan: warning: allow-list path entry matched nothing: {shown}:{r['line']}")
    if findings:
        print(f"privacy-scan: FOUND {len(findings)} (fix the text, or add or update an allow-list entry with a reason):")
        for f in sorted(set(findings)):
            print(f"  {f}")
        return 1
    print("privacy-scan: clean")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except ScanError as e:
        print(f"privacy-scan: {e}", file=sys.stderr)
        sys.exit(2)
