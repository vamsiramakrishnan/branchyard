"""Verify pinned Linux x86-64 releases and install only the clients, servers and Python SDKs.

The package hashes in releases.json match both GitHub release metadata and the
publishers' checksums.txt (AIPlex), sha256.sum and SHA256SUMS (Branchyard).
The binary hashes also pin the extracted members, so reruns can verify them
without repeating decompression. Use a private, dedicated cache directory.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import stat
import subprocess
import tarfile
import tempfile
import zipfile
from pathlib import Path
from urllib.request import urlopen

LOCK = Path(__file__).with_name("releases.json")
BASE_URL = "https://github.com/vamsiramakrishnan"


def digest(path: Path) -> str:
    sha = hashlib.sha256()
    with path.open("rb") as data:
        for chunk in iter(lambda: data.read(1024 * 1024), b""):
            sha.update(chunk)
    return sha.hexdigest()


def check_file(path: Path, expected: str) -> None:
    if path.is_symlink() or not path.is_file() or digest(path) != expected:
        raise ValueError(f"{path} failed integrity verification. Use a fresh cache.")


def package(path: Path, url: str, asset: dict, offline: bool) -> None:
    if path.exists() or path.is_symlink():
        check_file(path, asset["sha256"])
        return
    if offline:
        raise FileNotFoundError(f"{path} missing. Populate this cache without --offline first.")
    with tempfile.TemporaryDirectory(dir=path.parent) as temp:
        partial = Path(temp) / path.name
        with urlopen(url, timeout=120) as source, partial.open("wb") as out:
            remaining = asset["bytes"]
            while remaining:
                chunk = source.read(min(remaining, 1024 * 1024))
                if not chunk:
                    raise ValueError(f"Truncated release asset {path.name}. Retry the download.")
                out.write(chunk)
                remaining -= len(chunk)
            if source.read(1):
                raise ValueError(f"Unexpected size for {path.name}. Check releases.json.")
        check_file(partial, asset["sha256"])
        partial.replace(path)


def executable(path: Path, asset: dict, version: str, commit: str) -> None:
    binary = asset["binary"]
    dest = path.parent / binary
    if not dest.exists() and not dest.is_symlink():
        member = binary if binary == "aiplex" else f"{path.name.removesuffix('.tar.gz')}/{binary}"
        with tempfile.TemporaryDirectory(dir=path.parent) as temp, tarfile.open(path) as archive:
            info = archive.getmember(member)
            if not info.isfile():
                raise ValueError(f"{path} lacks a regular file at {member}")
            staged = Path(temp) / binary
            data = archive.extractfile(info)
            if data is None:
                raise ValueError(f"Missing executable data for {member}")
            with data, staged.open("wb") as out:
                shutil.copyfileobj(data, out)
            check_file(staged, asset["binary_sha256"])
            staged.chmod(0o755)
            staged.replace(dest)
    else:
        check_file(dest, asset["binary_sha256"])
    flag = "version" if binary == "aiplex" else "--version"
    text = subprocess.check_output(
        [dest, flag],
        text=True,
        timeout=15,
        cwd=path.parent,
        env={"HOME": str(path.parent), "PATH": os.defpath, "NO_COLOR": "1"},
    )
    expected = f"aiplex version {version}" if binary == "aiplex" else f"{binary} {version}"
    if text.splitlines()[:1] != [expected] or (binary == "aiplex" and commit[:8] not in text):
        raise ValueError(f"Unexpected build in {dest}. Expected {expected}.")


def sdk(path: Path, version: str) -> None:
    dest = path.parent / "sdk"
    if dest.is_symlink():
        raise ValueError(f"Refusing symlink {dest}")
    with zipfile.ZipFile(path) as wheel:
        files = {}
        for entry in wheel.infolist():
            name = Path(entry.filename)
            if name.is_absolute() or ".." in name.parts or stat.S_ISLNK(entry.external_attr >> 16):
                raise ValueError(f"Unsafe wheel member {name}")
            if not entry.is_dir():
                files[name] = wheel.read(entry)
    meta = files[Path(f"branchyard-{version}.dist-info/METADATA")].decode().splitlines()
    if "Name: branchyard" not in meta or f"Version: {version}" not in meta:
        raise ValueError(f"Unexpected SDK metadata in {path}")
    if not dest.exists():
        with tempfile.TemporaryDirectory(dir=path.parent) as temp:
            staged = Path(temp) / "sdk"
            for name, data in files.items():
                (staged / name).parent.mkdir(parents=True, exist_ok=True)
                (staged / name).write_bytes(data)
            staged.rename(dest)
    for child in dest.rglob("*"):
        if child.is_symlink() or (not child.is_dir() and child.relative_to(dest) not in files):
            raise ValueError(f"Unexpected file {child}. Use a fresh cache and python3 -B.")
    for name, data in files.items():
        check_file(dest / name, hashlib.sha256(data).hexdigest())


def prepare(cache: Path, offline: bool = False) -> dict:
    """Return the lock only after all eight published packages pass verification."""
    if platform.system() != "Linux" or platform.machine() not in {"x86_64", "amd64"}:
        raise RuntimeError("These release pins require Linux x86-64.")
    lock = json.loads(LOCK.read_text())
    for version, release in lock.items():
        folder = Path(cache).resolve() / version
        if folder.is_symlink():
            raise ValueError(f"Refusing symlink {folder}")
        folder.mkdir(mode=0o700, parents=True, exist_ok=True)
        for name, asset in release["assets"].items():
            path = folder / name
            url = f"{BASE_URL}/{release['repo']}/releases/download/v{version}/{name}"
            package(path, url, asset, offline)
            if name.endswith(".whl"):
                sdk(path, version)
            else:
                executable(path, asset, version, release["commit"])
    return lock


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache", required=True, type=Path)
    parser.add_argument("--offline", action="store_true", help="Use only local release archives.")
    args = parser.parse_args()
    try:
        releases = prepare(args.cache, args.offline)
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as exc:
        parser.exit(1, f"Package verification failed. {exc}\n")
    for tag, release in releases.items():
        print(f"Verified {release['repo']} {tag} ({len(release['assets'])} packages)")
