#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Build npm tarballs from verified native archives; never publishes."""
import argparse
import json
import pathlib
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
import zipfile
import hashlib

ROOT = pathlib.Path(__file__).resolve().parents[1]
TARGETS = {
    "linux-x86_64": ("linux", "x64"),
    "linux-aarch64": ("linux", "arm64"),
    "macos-x86_64": ("darwin", "x64"),
    "macos-aarch64": ("darwin", "arm64"),
    "windows-x64": ("win32", "x64"),
    "windows-arm64": ("win32", "arm64"),
}


def pack(directory, manifest, destination):
    (directory / "package.json").write_text(json.dumps(manifest, indent=2) + "\n")
    subprocess.run(["npm", "pack", str(directory), "--pack-destination", str(destination)],
                   check=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dist", type=pathlib.Path, required=True)
    parser.add_argument("--output", type=pathlib.Path, required=True)
    parser.add_argument("--partial", help="Build only this native package for local testing",
                        choices=TARGETS)
    args = parser.parse_args()
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
    destination = args.output.resolve()
    destination.mkdir(parents=True, exist_ok=True)
    common = {"version": version, "license": "MPL-2.0",
              "repository": {"type": "git", "url": "https://github.com/100pangci/Evolith.git"}}
    with tempfile.TemporaryDirectory() as temporary:
        tmp = pathlib.Path(temporary)
        for target, (os_name, arch) in TARGETS.items():
            if args.partial and args.partial != target:
                continue
            candidates = list(args.dist.glob(f"evolith-{version}-{target}.*.sha256"))
            if len(candidates) != 1:
                raise ValueError(f"Expected exactly one archive checksum for {target}")
            digest, filename = candidates[0].read_text().split()
            archive = args.dist / filename
            if pathlib.Path(filename).name != filename:
                raise ValueError("Invalid checksum filename")
            with archive.open("rb") as f:
                if hashlib.file_digest(f, "sha256").hexdigest() != digest:
                    raise ValueError(f"Checksum mismatch: {filename}")
            unpacked = tmp / target
            unpacked.mkdir()
            if filename.endswith(".zip"):
                with zipfile.ZipFile(archive) as f:
                    for name in f.namelist():
                        if pathlib.PurePosixPath(name).is_absolute() or ".." in pathlib.PurePosixPath(name).parts:
                            raise ValueError("Invalid zip path")
                    f.extractall(unpacked)
            else:
                with tarfile.open(archive) as f:
                    f.extractall(unpacked, filter="data")
            directory, = unpacked.iterdir()
            name = f"evolith-{os_name}-{arch}"
            pack(directory, {**common, "name": name, "description": f"Evolith native binary for {os_name}-{arch}",
                             "os": [os_name], "cpu": [arch]}, destination)
        launcher = tmp / "launcher"
        launcher.mkdir()
        shutil.copy2(ROOT / "npm" / "launch.cjs", launcher)
        shutil.copy2(ROOT / "LICENSE", launcher)
        pack(launcher, {**common, "name": "evolith", "description": "Native trainable coding agent",
                        "bin": {"evolith": "launch.cjs"},
                        "optionalDependencies": {f"evolith-{os_name}-{arch}": version
                                                 for os_name, arch in TARGETS.values()},
                        "engines": {"node": ">=18"}}, destination)


if __name__ == "__main__":
    main()
