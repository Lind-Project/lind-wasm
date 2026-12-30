#!/usr/bin/env python3
"""Decide which Rust crates under src/ need their unit tests run.

Reads the list of changed files (one path per line) on stdin and prints a
JSON list of crate names, e.g. ["cage", "typemap"].

A crate is selected if a file inside src/<crate>/ changed, or if any crate
it depends on (through a `path = "../<dep>"` dependency, directly or
indirectly) changed. If this script or the workflow itself changed, every
crate is selected.
"""

import json
import re
import sys
from pathlib import Path

SRC = Path("src")
# Crates that are not tested by this workflow: wasmtime is a large vendored
# project with its own tests, and lind-boot pulls in all of wasmtime.
EXCLUDED = {"wasmtime", "lind-boot"}
ALWAYS_ALL = (
    ".github/workflows/crate-tests.yml",
    ".github/scripts/changed_crates.py",
)
PATH_DEP = re.compile(r'path\s*=\s*"\.\./([A-Za-z0-9_-]+)"')


def find_crates():
    return sorted(
        p.parent.name
        for p in SRC.glob("*/Cargo.toml")
        if p.parent.name not in EXCLUDED
    )


def path_deps(crate):
    text = (SRC / crate / "Cargo.toml").read_text()
    return set(PATH_DEP.findall(text))


def main():
    crates = find_crates()
    deps = {c: path_deps(c) for c in crates}
    changed_files = [line.strip() for line in sys.stdin if line.strip()]

    if any(f in ALWAYS_ALL for f in changed_files):
        print(json.dumps(crates))
        return

    changed = set()
    for f in changed_files:
        parts = Path(f).parts
        if len(parts) >= 2 and parts[0] == "src":
            changed.add(parts[1])

    # Select changed crates, then keep adding crates that depend on a
    # selected crate until nothing new is added.
    selected = {c for c in crates if c in changed}
    affected = set(changed)
    grew = True
    while grew:
        grew = False
        for c in crates:
            if c not in selected and deps[c] & affected:
                selected.add(c)
                affected.add(c)
                grew = True

    print(json.dumps(sorted(selected)))


if __name__ == "__main__":
    main()