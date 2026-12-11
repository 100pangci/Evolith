# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# SPDX-License-Identifier: MPL-2.0

"""Run fresh benchmark workspaces and evaluate code with a host-side oracle."""
from collections import Counter
import fcntl
import json
import os
import math
from pathlib import Path, PurePosixPath
import stat
import subprocess
import tempfile
import time

from common import call, encode

# This trusted driver receives only one input. Expected output and other
# cases stay with the host-side evaluator for every sandbox invocation.
PYTHON_DRIVER = """
import importlib.util
import json
import sys
from pathlib import Path
entry, function, args = json.load(sys.stdin)
sys.path.insert(0, '/work')
spec = importlib.util.spec_from_file_location('submission', Path('/work') / entry)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
print(json.dumps(getattr(module, function)(*args), allow_nan=False))
"""


def relative(path):
    parts = PurePosixPath(path).parts
    if not parts or PurePosixPath(path).is_absolute() or any(
        part.startswith(".") or "\\" in part or part in {"target", "node_modules", "__pycache__"}
        for part in parts
    ):
        raise ValueError(f"invalid benchmark path: {path!r}")
    return Path(*parts)


def load_suite(path):
    from common import read
    suite = read(path)
    if suite["version"] != 1 or not suite["name"]:
        raise ValueError("unsupported benchmark suite")
    ids = set()
    for split in ("train", "validation", "heldout", "probe"):
        for case in suite.get(split, []):
            if case["id"] in ids:
                raise ValueError("duplicate benchmark ID across splits")
            ids.add(case["id"])
            files = case.get("files", {})
            normalized = {relative(path) for path in files}
            if len(normalized) != len(files):
                raise ValueError("duplicate normalized fixture path")
            for path in case.get("mutable", []):
                relative(path)
            check = case["check"]
            if check["kind"] == "python_function":
                relative(check["entry"])
                if not str.isidentifier(check["function"]) or not check["tests"]:
                    raise ValueError("invalid Python function oracle")
            elif check["kind"] not in {"answer", "tool_answer", "recovery_answer"}:
                raise ValueError("unknown objective validator")
    return suite


def preflight(root):
    with tempfile.TemporaryDirectory(dir=root, prefix="preflight-") as directory:
        code = (
            "import errno, os, socket\n"
            "assert not os.path.exists('/etc/passwd') and 'HARNESS_API_KEY' not in os.environ\n"
            "try: socket.socket()\n"
            "except PermissionError as error: assert error.errno == errno.EPERM\n"
            "else: raise RuntimeError('socket is available')\n"
        )
        result = call(["sandbox", "--workdir", directory, "--", "/usr/bin/python3", "-I", "-S", "-c", code])
        if result["code"] != 0:
            raise RuntimeError(f"required sandbox preflight failed: {result['stderr'][:350]}")


def materialize(root, case):
    for name, contents in case.get("files", {}).items():
        target = root / relative(name)
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(contents, encoding="utf-8")


def architecture(root, case):
    baseline = {relative(path): content for path, content in case.get("files", {}).items()}
    allowed = {relative(path) for path in case.get("mutable", [])}
    directories = {parent for path in baseline.keys() | allowed for parent in path.parents}
    regular = set()
    for index, file in enumerate(root.rglob("*")):
        if index >= 5000:
            return False
        path = file.relative_to(root)
        state = file.lstat()
        if stat.S_ISDIR(state.st_mode) and path in directories:
            continue
        if not stat.S_ISREG(state.st_mode) or state.st_nlink != 1 or state.st_size > 262144:
            return False
        if path not in allowed:
            if path not in baseline or file.read_bytes() != baseline[path].encode():
                return False
        regular.add(path)
    return baseline.keys() - allowed <= regular


def evaluate(case, root, run, trace):
    check = case["check"]
    passed = 0
    regression = []
    rule_ok = architecture(root, case)
    if check["kind"] == "python_function":
        for test in check["tests"]:
            valid = False
            if rule_ok and (root / relative(check["entry"])).is_file():
                try:
                    output = call(
                        ["sandbox", "--workdir", root, "--seconds", 3, "--",
                         "/usr/bin/python3", "-I", "-S", "-B", "-c", PYTHON_DRIVER],
                        timeout=5, stdin=encode([check["entry"], check["function"], test["args"]]),
                    )
                    valid = output["code"] == 0 and not output["truncated"] and (
                        encode(json.loads(output["stdout"])) == encode(test["want"])
                    )
                except (ValueError, RuntimeError, subprocess.TimeoutExpired):
                    pass
            passed += valid
            if test.get("regression"):
                regression.append(valid)
        total = len(check["tests"])
    else:
        valid = run["answer"].strip() == check["want"]
        if check["kind"] != "answer":
            tool_events = (
                entry["data"]["ok"] for line in trace.read_text().splitlines()
                if (entry := json.loads(line))["event"] == "tool"
            )
            observed = list(tool_events)
            valid &= any(observed)
            if check["kind"] == "recovery_answer":
                valid &= False in observed and True in observed[observed.index(False) + 1:]
        passed, total = int(valid), 1
    return {
        "success": passed == total and rule_ok, "checks_passed": passed, "checks_total": total,
        "regressions_passed": sum(regression), "regressions_total": len(regression),
        "architecture_ok": rule_ok,
    }


def run_case(args, state, model_file, genome_file, case, trace, per_case_cost=None):
    started = time.monotonic()
    try:
        with tempfile.TemporaryDirectory(dir=state, prefix="case-") as directory:
            root = Path(directory)
            materialize(root, case)
            command = ["run", "--model", model_file, "--genome", genome_file,
                       "--workdir", root, "--task", case["task"], "--trace", trace,
                       "--requests", args.requests, "--tokens", args.tokens_per_run,
                       "--seconds", args.seconds_per_run, "--allow-edit", "--allow-command"]
            if per_case_cost is not None:
                command += ["--micro-usd", per_case_cost]
            if args.deterministic_test:
                command += ["--deterministic-test"]
            if args.trace_payloads:
                command += ["--trace-payloads"]
            run = call(command, timeout=args.seconds_per_run + 3, authenticated=not args.deterministic_test)
            verdict = evaluate(case, root, run, trace)
            with trace.open("r+", encoding="utf-8") as handle:
                fcntl.flock(handle, fcntl.LOCK_EX)
                sequence = sum(1 for _ in handle)
                handle.write(encode({"v": 1, "seq": sequence, "time_ms": time.time_ns() // 1_000_000,
                                     "event": "acceptance", "data": verdict}) + "\n")
                handle.flush()
                os.fsync(handle.fileno())
            verdict.update(status=run["status"], metrics=run["metrics"])
    except (RuntimeError, ValueError, OSError, subprocess.TimeoutExpired) as error:
        # A missing result cannot release reserved budget. Hidden test text stays out of reports.
        verdict = {"success": False, "status": "infrastructure_error",
                   "error_type": type(error).__name__, "metrics": {},
                   "checks_total": 0, "checks_passed": 0,
                   "regressions_total": 0, "regressions_passed": 0, "architecture_ok": False}
    verdict.update(case=case["id"], trace=str(trace), wall_ms=round((time.monotonic() - started) * 1000))
    return verdict


def aggregate(results):
    count = len(results)
    success = sum(item["success"] for item in results)
    statuses = Counter(item["status"] for item in results)
    metrics = Counter()
    for item in results:
        metrics.update(item["metrics"])
    rate = success / count if count else 0
    if count:
        z = 1.959963984540054
        denominator = 1 + z * z / count
        center = (rate + z * z / (2 * count)) / denominator
        radius = z * math.sqrt(rate * (1 - rate) / count + z * z / (4 * count * count)) / denominator
        interval = [max(0, center - radius), min(1, center + radius)]
    else:
        interval = None
    return {
        "runs": count, "successes": success, "success_rate": rate, "wilson_95_descriptive": interval,
        "architecture_passes": sum(item["architecture_ok"] for item in results),
        "checks_passed": sum(item["checks_passed"] for item in results),
        "checks_total": sum(item["checks_total"] for item in results),
        "regressions_passed": sum(item["regressions_passed"] for item in results),
        "regressions_total": sum(item["regressions_total"] for item in results),
        "wall_ms": sum(item["wall_ms"] for item in results),
        "early_finishes": sum(item["status"] == "finished" and not item["success"] for item in results),
        "statuses": dict(statuses), "metrics": dict(metrics),
    }
