# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# SPDX-License-Identifier: MPL-2.0

"""Shared serialization and subprocess protocol for Evolith experiments."""
import hashlib
from functools import lru_cache
import json
import os
from pathlib import Path
import subprocess
import tempfile
import sys
import platform_support as host

ROOT = Path(__file__).resolve().parents[1]
BIN = os.environ.get("EVOLITH_BIN", str(ROOT / "target/debug" / ("evolith.exe" if os.name == "nt" else "evolith")))


def encode(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False)


def digest(value):
    return hashlib.sha256(encode(value).encode()).hexdigest()


def read(path):
    return json.loads(Path(path).read_text(encoding="utf-8"))


def write(path, value):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False) as handle:
        temp = Path(handle.name)
        try:
            handle.write(encode(value) + "\n")
            handle.flush()
            os.fsync(handle.fileno())
        # Windows cannot replace an open NamedTemporaryFile. Close it first.
        except BaseException:
            handle.close()
            temp.unlink(missing_ok=True)
            raise
    try:
        os.replace(temp, path)
    finally:
        temp.unlink(missing_ok=True)


def call(args, *, timeout=10, stdin=None, authenticated=False):
    env = os.environ.copy() if authenticated else host.clean_environment()
    if sys.platform in ("win32", "darwin"):
        env.setdefault("EVOLITH_SANDBOX_PYTHON", sys.executable)
    with subprocess.Popen([BIN, *map(str, args)], text=True, encoding="utf-8",
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          env=env, start_new_session=os.name != "nt") as process:
        try:
            with host.child_job(process):
                out, err = process.communicate(stdin, timeout=timeout)
        except BaseException:
            host.kill_tree(process)
            process.communicate()
            raise
        if process.returncode:
            # Only the trusted Rust CLI emits stderr. Tool/provider bodies are carried in JSON.
            raise RuntimeError(f"Evolith {args[0]} returned {process.returncode}: {err.strip()[:500]}")
    return json.loads(out)


def validate(path, *, profile=False):
    return call(["validate", path, *(["--profile"] if profile else [])])


def mode(args):
    return "deterministic_test" if args.deterministic_test else "live"


def runtime_version():
    return subprocess.check_output([BIN, "--version"], text=True).strip().split()[-1]


@lru_cache(maxsize=1)
def runtime_hash():
    result = hashlib.sha256()
    with Path(BIN).open("rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            result.update(block)
    return result.hexdigest()
