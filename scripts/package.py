# SPDX-License-Identifier: MPL-2.0
"""Build and validate platform-native release archives, without a shell dependency."""
import argparse
import hashlib
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import urllib.request
import zipfile

ROOT = Path(__file__).resolve().parents[1]
PYTHON_VERSION = "3.13.17"
WINDOWS_PYTHON = {
    "x64": ("amd64", "9e35319bffedab8b36ad44d8f377cb4f1733bcec257a0b6d04d94f01486ddb38"),
    "arm64": ("arm64", "7b58787a047b400edbfcb539aa3cdb4e2ed77bf0f22cae42b7c01cedd7dd6614"),
}


def digest(path):
    with path.open("rb") as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()


def native_arch():
    name = platform.machine().lower()
    return {"amd64": "x86_64", "arm64": "aarch64"}.get(name, name)


def run(command, **kwargs):
    return subprocess.run(list(map(str, command)), check=True, **kwargs)


def bundle_python(bundle, arch):
    suffix, expected = WINDOWS_PYTHON[arch]
    url = f"https://www.python.org/ftp/python/{PYTHON_VERSION}/python-{PYTHON_VERSION}-embed-{suffix}.zip"
    with tempfile.TemporaryDirectory() as temp:
        archive = Path(temp) / "python.zip"
        urllib.request.urlretrieve(url, archive)
        if digest(archive) != expected:
            raise RuntimeError("embedded Python SHA-256 mismatch")
        with zipfile.ZipFile(archive) as source:
            source.extractall(bundle / "python")


def package(args):
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
    tag = os.environ.get("GITHUB_REF", "")
    if tag.startswith("refs/tags/") and tag != f"refs/tags/v{version}":
        raise ValueError(f"version tag {tag} != v{version}")
    os_name = platform.system().lower().replace("darwin", "macos")
    arch = native_arch()
    if os_name == "windows":
        arch = {"x86_64": "x64", "aarch64": "arm64"}[arch]
    if (args.os, args.arch) != (os_name, arch):
        raise ValueError(f"runner architecture mismatch: {os_name}-{arch}")
    name = f"evolith-{version}-{os_name}-{arch}"
    dist = ROOT / "dist"
    dist.mkdir(exist_ok=True)
    bundle = dist / name
    shutil.rmtree(bundle, ignore_errors=True)
    bundle.mkdir()
    exe = "evolith.exe" if os_name == "windows" else "evolith"
    shutil.copy2(ROOT / "target/release" / exe, bundle / exe)
    for directory in ("optimizer", "genomes", "benchmark", "schemas", "docs"):
        shutil.copytree(ROOT / directory, bundle / directory, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
    for file in ("README.md", "LICENSE"):
        shutil.copy2(ROOT / file, bundle / file)
    if os_name == "windows":
        bundle_python(bundle, arch)
        archive = dist / f"{name}.zip"
        with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as out:
            for path in sorted(bundle.rglob("*")):
                if path.is_file():
                    out.write(path, path.relative_to(dist))
    else:
        archive = dist / f"{name}.tar.gz"
        with tarfile.open(archive, "w:gz") as out:
            out.add(bundle, arcname=name)
    archive.with_name(archive.name + ".sha256").write_text(f"{digest(archive)}  {archive.name}\n", encoding="ascii")
    print(archive)


def extract(dist, dest):
    checksums = list(dist.glob("*.sha256"))
    if len(checksums) != 1:
        raise ValueError("expected exactly one package checksum")
    checksum, name = checksums[0].read_text(encoding="ascii").split()
    if Path(name).name != name or digest(dist / name) != checksum:
        raise ValueError("package checksum mismatch")
    archive = dist / name
    if name.endswith(".zip"):
        with zipfile.ZipFile(archive) as source:
            source.extractall(dest)
    else:
        with tarfile.open(archive) as source:
            source.extractall(dest, filter="data")
    bundles = list(dest.iterdir())
    if len(bundles) != 1 or not bundles[0].is_dir():
        raise ValueError("invalid package layout")
    return bundles[0]


def smoke(args):
    with tempfile.TemporaryDirectory(prefix="Evolith 验收 ") as temp:
        root = Path(temp)
        extracted = root / "extracted"
        extracted.mkdir()
        bundle = extract(args.dist.resolve(), extracted)
        exe = bundle / ("evolith.exe" if os.name == "nt" else "evolith")
        working = root / "workspace"
        working.mkdir()
        env = os.environ.copy()
        for name in ("EVOLITH_PROJECT", "EVOLITH_BIN", "EVOLITH_PYTHON", "PYTHONPATH", "PYTHONHOME"):
            env.pop(name, None)
        env["EVOLITH_STATE_DIR"] = str(root / "state")
        # Prove the Windows package uses its own Python and doesn't need PATH lookup.
        if os.name == "nt":
            env["PATH"] = str(Path(os.environ["SystemRoot"]) / "System32")
        for command in [("--version",), ("platform",), ("validate", bundle / "genomes/default.json"),
                        ("model-store", "add", "smoke", bundle / "benchmark/model.example.json"),
                        ("model-store", "list"), ("train", "--help"), ("probe", "--help"),
                        ("frontier", "--help"), ("profile", "list")]:
            run([exe, *command], cwd=working, env=env, timeout=60)
        if args.tests:
            env["EVOLITH_TEST_BIN"] = str(exe)
            # Tests need Git and the runner's Python; the package still prefers its bundled Python.
            env["PATH"] = os.environ["PATH"]
            run([sys.executable, "-m", "unittest", "discover", "-s", ROOT / "tests", "-v"], cwd=working, env=env)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="action", required=True)
    build = sub.add_parser("build")
    build.add_argument("--os", required=True)
    build.add_argument("--arch", required=True)
    check = sub.add_parser("smoke")
    check.add_argument("--dist", type=Path, required=True)
    check.add_argument("--tests", action="store_true")
    args = parser.parse_args()
    (package if args.action == "build" else smoke)(args)
