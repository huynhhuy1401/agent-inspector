#!/usr/bin/env python3
"""Writes the license texts of every crate linked into remora, for the release.

Usage: third-party-licenses.py <daemon dir> <output file> <target triple>...

For each target it walks the normal (not dev, not build) dependencies in `cargo metadata` and
copies each crate's LICENSE, COPYING and NOTICE files, then adds SQLite's public-domain notice.
Run `cargo fetch` first so the crate sources are on disk.
"""
import json
import subprocess
import sys
from pathlib import Path

LICENSE_FILES = ("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE")


def runtime_deps(daemon: str, target: str) -> tuple[set[str], dict]:
    cmd = ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", target]
    meta = json.loads(subprocess.check_output(cmd, cwd=daemon))
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    seen: set[str] = set()
    stack = [meta["resolve"]["root"]]
    while stack:
        for dep in nodes[stack.pop()]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]) and dep["pkg"] not in seen:
                seen.add(dep["pkg"])
                stack.append(dep["pkg"])
    return seen, {p["id"]: p for p in meta["packages"]}


def main() -> None:
    daemon, out, targets = sys.argv[1], sys.argv[2], sys.argv[3:]
    crates: set[str] = set()
    packages: dict = {}
    for target in targets:
        deps, pkgs = runtime_deps(daemon, target)
        crates |= deps
        packages.update(pkgs)
    rule = "=" * 78
    parts = [f"Third-party licenses for remora, the Agent Inspector daemon ({', '.join(targets)})", ""]
    for pid in sorted(crates, key=lambda i: (packages[i]["name"], packages[i]["version"])):
        p = packages[pid]
        folder = Path(p["manifest_path"]).parent
        files = sorted(f for f in folder.iterdir() if f.is_file() and f.name.upper().startswith(LICENSE_FILES))
        parts += [rule, f"{p['name']} {p['version']} ({p.get('license') or 'license below'})", p.get("repository") or "", rule]
        if not files:
            parts.append(f"The package has no license file; its manifest says: {p.get('license')}")
        for f in files:
            parts += ["", f"--- {f.name}", f.read_text(encoding="utf-8", errors="replace").strip()]
        parts.append("")
    parts += [rule, "SQLite (bundled through libsqlite3-sys)", rule, "SQLite is in the public domain: https://sqlite.org/copyright.html", ""]
    Path(out).write_text("\n".join(parts), encoding="utf-8")
    print(f"{len(crates)} crates -> {out}")


if __name__ == "__main__":
    main()
