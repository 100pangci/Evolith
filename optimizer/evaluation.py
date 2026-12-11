# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# SPDX-License-Identifier: MPL-2.0

"""Run fresh benchmark workspaces and evaluate code with a host-side oracle."""
from collections import Counter
import platform_support as host
import json
import math
import os
import re
from pathlib import Path, PurePosixPath
import stat
import socket
import subprocess
import tempfile
import time

from feedback import observe

from common import call, encode

# This trusted driver receives only one input. Expected output and other
# cases stay with the host-side evaluator for every sandbox invocation.
PYTHON_DRIVER = """
import importlib.util
import json
import sys
from pathlib import Path
entry, function, args = json.load(sys.stdin)
sys.path.insert(0, str(Path.cwd()))
spec = importlib.util.spec_from_file_location('submission', Path.cwd() / entry)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
print(json.dumps(getattr(module, function)(*args), allow_nan=False))
"""


def relative(path):
    parts = PurePosixPath(path).parts
    if not parts or PurePosixPath(path).is_absolute() or any(
        part.startswith(".") or "\\" in part or ":" in part or part.endswith((".", " ")) or part in {"target", "node_modules", "__pycache__"}
        for part in parts
    ):
        raise ValueError(f"invalid benchmark path: {path!r}")
    return Path(*parts)


def git_files(source, directory):
    commit = source["commit"]
    if re.fullmatch(r"[a-f0-9]{40}|[a-f0-9]{64}", commit) is None:
        raise ValueError("Git fixtures require a full commit object ID")
    repo = (directory / source["repo"]).resolve(strict=True)
    env = {**host.clean_environment(), "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
           "GIT_NO_REPLACE_OBJECTS": "1", "GIT_NO_LAZY_FETCH": "1"}

    def git(*args):
        return subprocess.check_output(["git", "-C", repo, *args], env=env, timeout=10,
                                       stderr=subprocess.DEVNULL)

    if git("cat-file", "-t", commit) != b"commit\n":
        raise ValueError("Git fixture object must be a commit")
    paths = source["paths"]
    if not isinstance(paths, list) or not 1 <= len(paths) <= 256:
        raise ValueError("declare 1–256 paths for each Git fixture")
    files = {}
    total = 0
    for name in paths:
        if relative(name).as_posix() != name or name in files:
            raise ValueError("Git fixture paths must be unique and normalized")
        row = git("--literal-pathspecs", "ls-tree", "-z", "-l", "--full-tree", commit, "--", name)
        header, _, path = row.removesuffix(b"\0").partition(b"\t")
        if path != name.encode() or b"\0" in path:
            raise ValueError(f"Git fixture is missing {name}")
        mode, kind, oid, size = header.split()
        if mode not in {b"100644", b"100755"} or kind != b"blob" or int(size) > 262_144:
            raise ValueError("Git fixture contains an unsupported file")
        total += int(size)
        if total > 16 * 1024 * 1024:
            raise ValueError("Git fixture exceeds 16 MiB")
        files[name] = git("cat-file", "blob", oid.decode()).decode("utf-8")
    return files


def load_suite(path, *, training=False):
    from common import read
    suite = read(path)
    if suite["version"] != 1 or not suite["name"]:
        raise ValueError("unsupported benchmark suite")
    ids = set()
    projects = {}
    for split in ("train", "validation", "promotion", "heldout", "probe"):
        for case in suite.get(split, []):
            if case["id"] in ids:
                raise ValueError("duplicate benchmark ID across splits")
            ids.add(case["id"])
            project = case.get("project")
            if split == "promotion" and not all(
                isinstance(case.get(key), str) and case[key] for key in ("project", "family")
            ):
                raise ValueError("promotion cases require project and family labels")
            if project and split != "probe":
                if project in projects and projects[project] != split:
                    raise ValueError("benchmark project appears in multiple splits")
                projects[project] = split
            if training and split == "heldout":
                continue
            if "git" in case:
                if case.get("files") or not project:
                    raise ValueError("Git fixtures require a project and use pinned Git files")
                try:
                    case["files"] = git_files(case["git"], path.resolve().parent)
                except subprocess.SubprocessError as error:
                    raise ValueError(f"cannot load Git fixture {case['id']}") from error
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
            elif check["kind"] == "sandbox_script":
                if not check["tests"] or any(
                    ("want" not in test or not 1 <= len(test["script"].encode()) <= 16_384) for test in check["tests"]
                ):
                    raise ValueError("invalid sandbox acceptance script")
            elif check["kind"] not in {"answer", "tool_answer", "recovery_answer"}:
                raise ValueError("unknown objective validator")
    if training:
        suite.pop("heldout", None)
    return suite


def preflight(root):
    with tempfile.TemporaryDirectory(dir=root, prefix="preflight-") as directory, socket.socket() as listener:
        outside = Path(directory) / "outside.txt"
        outside.write_bytes(b"host secret")
        work = Path(directory) / "work"
        work.mkdir()
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        code = """import errno,os,sys,socket,pathlib
assert 'HARNESS_API_KEY' not in os.environ
try: pathlib.Path(sys.argv[1]).read_bytes()
except OSError: pass
else: raise RuntimeError('host file visible')
if sys.platform == 'linux':
    try: socket.socket()
    except PermissionError as error: assert error.errno == errno.EPERM
    else: raise RuntimeError('socket is available')
try: socket.create_connection(('127.0.0.1', int(sys.argv[2])), timeout=1)
except OSError: pass
else: raise RuntimeError('network accessible')
"""
        result = call(["sandbox", "--workdir", work, "--", "/usr/bin/python3", "-I", "-S", "-c", code,
                       outside, listener.getsockname()[1]], timeout=30)
        if result["code"] != 0:
            raise RuntimeError(f"required sandbox preflight failed: {result['stderr'][:350]}")


def materialize(root, case):
    for name, contents in case.get("files", {}).items():
        target = root / relative(name)
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(contents.encode("utf-8"))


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
    if check["kind"] in {"python_function", "sandbox_script"}:
        for test in check["tests"]:
            valid = False
            if rule_ok:
                command = ["sandbox", "--workdir", root, "--seconds", 3, "--",
                           "/usr/bin/python3", "-I", "-S", "-B", "-c"]
                stdin = None
                if check["kind"] == "python_function":
                    command.append(PYTHON_DRIVER)
                    stdin = encode([check["entry"], check["function"], test["args"]])
                else:
                    command.append(test["script"])
                try:
                    output = call(command, timeout=20 if os.name == "nt" else 5, stdin=stdin)
                    valid = output["code"] == 0 and not output["truncated"] and (
                        encode(json.loads(output["stdout"])) == encode(test["want"])
                    )
                except (ValueError, RuntimeError, subprocess.TimeoutExpired):
                    pass
            passed += valid
            if test.get("regression"):
                regression.append(valid)
        total = len(check["tests"])
    elif check["kind"] == "guidance":
        try:
            proposal = json.loads(run["answer"])
        except ValueError:
            proposal = {}
        if isinstance(proposal, list):
            proposal = {"axes": proposal}
        suggestions = proposal.get("axes") if isinstance(proposal, dict) else None
        source = proposal.get("score") if check["code"] and isinstance(proposal, dict) else None
        valid = isinstance(suggestions, list) and all(
            isinstance(axis, str) and axis in check["axes"] for axis in suggestions
        ) and len(suggestions) <= len(check["axes"])
        if not isinstance(source, str) or len(source.encode()) > 8192:
            source = None
        passed, total = int(valid), 1
    else:
        valid = run["answer"].strip() == check["want"]
        if check["kind"] != "answer":
            tool_events = (
                entry["data"]["ok"] for line in trace.read_text(encoding="utf-8").splitlines()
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
        **({"suggestions": list(dict.fromkeys(suggestions)) if valid else [], "score_source": source}
           if check["kind"] == "guidance" else {}),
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
                       "--seconds", args.seconds_per_run]
            if case["check"]["kind"] != "guidance":
                command += ["--allow-edit", "--allow-command"]
            if per_case_cost is not None:
                command += ["--micro-usd", per_case_cost]
            if args.deterministic_test:
                command += ["--deterministic-test"]
            if args.trace_payloads:
                command += ["--trace-payloads"]
            run = call(command, timeout=args.seconds_per_run + 3, authenticated=not args.deterministic_test)
            verdict = evaluate(case, root, run, trace)
            with host.trace_lock(trace).open("a+b") as lock, trace.open("r+", encoding="utf-8") as handle:
                host.lock_file(lock)
                if os.name != "nt":
                    host.lock_file(handle)
                sequence = sum(1 for _ in handle)
                handle.write(encode({"v": 1, "seq": sequence, "time_ms": time.time_ns() // 1_000_000,
                                     "event": "acceptance", "data": verdict}) + "\n")
                handle.flush()
                os.fsync(handle.fileno())
            verdict.update(status=run["status"], metrics=run["metrics"], check_kind=case["check"]["kind"])
            verdict["observation"] = observe(trace, verdict)
    except (RuntimeError, ValueError, OSError, subprocess.TimeoutExpired) as error:
        # A missing result cannot release reserved budget. Hidden test text stays out of reports.
        verdict = {"success": False, "status": "infrastructure_error",
                   "error_type": type(error).__name__, "metrics": {},
                   "checks_total": 0, "checks_passed": 0,
                   "regressions_total": 0, "regressions_passed": 0, "architecture_ok": False}
    verdict.update(case=case["id"], project=case.get("project", case["id"]),
                   family=case.get("family", case["check"]["kind"]), difficulty=case.get("difficulty", "unspecified"), trace=str(trace), wall_ms=round((time.monotonic() - started) * 1000))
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
