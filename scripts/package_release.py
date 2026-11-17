#!/usr/bin/env python3
"""Package native release outputs using only Python's standard library."""
import hashlib
import os
import tarfile
import zipfile
from pathlib import Path

version = os.environ["RELEASE_VERSION"]
target = os.environ["RELEASE_TARGET"]
binary = os.environ["RELEASE_BINARY"]
root = Path(__file__).resolve().parents[1]
output = root / "dist"
output.mkdir(exist_ok=True)
files = [(root / "target" / target / "release" / binary, binary), (root / "LICENSE", "LICENSE"), (root / "README.md", "README.md")]
name = f"dessa-v{version}-{target}"
if "windows" in target:
    archive = output / f"{name}.zip"
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as package:
        for path, arcname in files:
            package.write(path, arcname)
else:
    archive = output / f"{name}.tar.gz"
    with tarfile.open(archive, "w:gz") as package:
        for path, arcname in files:
            package.add(path, arcname=arcname)
digest = hashlib.sha256(archive.read_bytes()).hexdigest()
(output / f"{archive.name}.sha256").write_text(f"{digest}  {archive.name}\n")
print(archive)

