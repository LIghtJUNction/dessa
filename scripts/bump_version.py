#!/usr/bin/env python3
"""Bump the package and its matching Cargo.lock entry without resolving dependencies."""
import argparse
import re
from pathlib import Path


def bump(root: Path, mode: str) -> str:
    manifest = root / "Cargo.toml"
    lock = root / "Cargo.lock"
    text = manifest.read_text()
    match = re.search(r'(?ms)^\[package\]\n(?:(?!^\[).)*?^version = "(\d+)\.(\d+)\.(\d+)"$', text)
    if match is None:
        raise ValueError("expected one stable package version in Cargo.toml")
    old = ".".join(match.groups())
    major, minor, patch = map(int, match.groups())
    if mode == "major":
        major, minor, patch = major + 1, 0, 0
    elif mode == "minor":
        minor, patch = minor + 1, 0
    elif mode == "patch":
        patch += 1
    elif mode != "none":
        raise ValueError("bump must be none, patch, minor, or major")
    new = f"{major}.{minor}.{patch}"
    lock_text = lock.read_text()
    pattern = rf'(?m)(^\[\[package\]\]\nname = "dessa"\nversion = "){re.escape(old)}("$)'
    lock_text, count = re.subn(pattern, lambda m: m[1] + new + m[2], lock_text)
    if count != 1:
        raise ValueError("Cargo.lock must contain exactly one matching dessa package version")
    if new != old:
        version_start, version_end = match.start(1), match.end(3)
        manifest.write_text(text[:version_start] + new + text[version_end:])
        lock.write_text(lock_text)
    return new


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=["none", "patch", "minor", "major"])
    args = parser.parse_args()
    print(bump(Path(__file__).resolve().parents[1], args.mode))

