#!/usr/bin/env python3
"""Publish once; only a verified registry version makes a retry a no-op."""
import hashlib
import json
import os
import subprocess
import urllib.error
import urllib.request
from pathlib import Path

version = os.environ["RELEASE_VERSION"]
request = urllib.request.Request(
    f"https://crates.io/api/v1/crates/dessa/{version}",
    headers={"User-Agent": "dessa-release (https://github.com/LIghtJUNction/dessa)"},
)
try:
    with urllib.request.urlopen(request, timeout=30) as response:
        release = json.load(response)["version"]
    if release.get("num") != version or release.get("yanked"):
        raise RuntimeError("registry version did not match a usable release")
    subprocess.run(["cargo", "package", "--locked"], check=True)
    artifact = Path("target/package") / f"dessa-{version}.crate"
    if hashlib.sha256(artifact.read_bytes()).hexdigest() != release.get("checksum"):
        raise RuntimeError("published package differs from this source; bump the version instead of replacing an immutable release")
    print(f"dessa {version} is already published; continuing release retry")
except urllib.error.HTTPError as error:
    if error.code != 404:
        raise
    subprocess.run(["cargo", "publish", "--locked", "--registry", "crates-io"], check=True)
