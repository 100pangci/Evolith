# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# SPDX-License-Identifier: MPL-2.0

"""The fixture server exercises real HTTP/SSE; all scores are test evidence only."""
from contextlib import contextmanager
import http.server
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import tempfile
import threading
import unittest
from zipfile import ZipFile

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("EVOLITH_TEST_BIN", ROOT / "target/debug" / ("evolith.exe" if os.name == "nt" else "evolith")))
SOLUTIONS = json.loads((ROOT / "tests/solutions.json").read_text(encoding="utf-8"))


def calls(*items):
    return [{"index": index, "id": f"call_{index}", "type": "function",
             "function": {"name": name, "arguments": json.dumps(arguments)}}
            for index, (name, arguments) in enumerate(items)]


def fixture(request):
    messages = request["messages"]
    task = messages[1]["content"]
    case = re.match(r"\[case:(\w+)\]", task)[1]
    result_count = sum(message["role"] == "tool" for message in messages)
    if case == "guidance":
        return {"content": json.dumps({"axes": ["evidence"], "score":
            "def score(age, successful_tools, edited):\n    return edited * 8 + successful_tools - age\n"})}
    if case == "instruction":
        return {"content": "INSTRUCT-42"}
    if case == "structured":
        return {"content": '{"count":3}'}
    if case == "context":
        return {"content": "mafic"}
    if case == "secret":
        return {"content": "sk-evolith-secret-1234567"}
    if case == "retry":
        if "latest failure" not in messages[0]["content"]:
            return None
        return {"content": "API recovered"}
    if case == "tool":
        if not result_count:
            return {"tool_calls": calls(("read", {"path": "specimen.txt"}))}
        return {"content": json.loads(messages[-1]["content"])["lines"][0]}
    if case == "loop":
        if messages[-1]["role"] == "tool" and "suppressed" in messages[-1]["content"]:
            return {"content": "Repeated call handled"}
        return {"tool_calls": calls(("read", {"path": "specimen.txt"}))}
    if case == "recover":
        if not result_count:
            return {"tool_calls": calls(("read", {"path": "missing.txt"}))}
        if result_count == 1:
            return {"tool_calls": calls(("search", {"query": "basalt"}))}
        return {"content": json.loads(messages[-1]["content"])["hits"][0]["text"]}
    old, new = SOLUTIONS[case]
    if messages[-1]["role"] == "assistant":
        return {"content": messages[-1]["content"]}
    if not result_count:
        if request["temperature"] != 0.1 and case == "promo1":
            return {"content": "Regression injected by the test fixture"}
        if request["temperature"] == 0.1 and case in {"clamp", "rounded", "unique"}:
            return {"content": "Premature answer from test fixture"}
        return {"tool_calls": calls(("read", {"path": "solution.py"}), ("search", {"query": "def"}))}
    last = json.loads(messages[-1]["content"])
    if "hits" in last:
        return {"tool_calls": calls(("edit", {"path": "solution.py", "old": old, "new": new}))}
    if "bytes" in last:
        return {"tool_calls": calls(("command", {"argv": ["/usr/bin/python3", "-m", "ast", "solution.py"]}))}
    assert last["ok"], messages[-1]
    return {"content": "Implemented and verified."}


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert self.path == "/v1/chat/completions" and request["stream"] is True
        assert request["stream_options"] == {"include_usage": True}
        response = fixture(request)
        if response is None:
            self.send_error(503)
            return
        chunks = []
        if "tool_calls" in response:
            for call in response["tool_calls"]:
                arguments = call["function"]["arguments"]
                position = len(arguments) // 2
                call["function"]["arguments"] = arguments[:position]
                chunks.append({"tool_calls": [call]})
                chunks.append({"tool_calls": [{"index": call["index"], "function": {"arguments": arguments[position:]}}]})
            finish = "tool_calls"
        else:
            chunks = [response]
            finish = "stop"
        events = [{"model": "fixture-v1", "system_fingerprint": "test", "choices": [{"index": 0, "delta": delta}]}
                  for delta in chunks]
        events += [{"choices": [{"index": 0, "delta": {"reasoning_content": "ignored"}, "finish_reason": finish}]},
                   {"choices": [], "usage": {"prompt_tokens": 64, "completion_tokens": 16,
                                              "prompt_tokens_details": {"cached_tokens": 32}}}]
        payload = "".join(f"data: {json.dumps(value)}\r\n\r\n" for value in events) + "data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for start in range(0, len(payload), 49):
            self.wfile.write(payload[start:start+49].encode())


@contextmanager
def server():
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as httpd:
        thread = threading.Thread(target=httpd.serve_forever)
        thread.start()
        try:
            yield f"http://127.0.0.1:{httpd.server_port}/v1"
        finally:
            httpd.shutdown()
            thread.join()


class EndToEnd(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.work = self.root / "work"
        self.work.mkdir()
        self.model = self.root / "model.json"

    def start(self, endpoint):
        self.model.write_text(json.dumps({
            "id": "test-fixture", "provider": "loopback-test", "base_url": endpoint,
            "context_limit": 4096,
            "pricing": {"input_micro_usd_per_million": 1_000_000,
                        "output_micro_usd_per_million": 2_000_000,
                        "cached_input_micro_usd_per_million": 100_000},
        }))

    def cli(self, *args, fail=False):
        result = subprocess.run([BIN, *map(str, args)], text=True, encoding="utf-8", capture_output=True, timeout=240 if os.name == "nt" else 100)
        if fail:
            self.assertNotEqual(result.returncode, 0)
            return result.stderr
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def test_training_resume_profile_and_replay(self):
        with server() as endpoint:
            self.start(endpoint)
            state = self.root / "training"
            flags = ["train", "--model", self.model, "--state", state, "--deterministic-test",
                     "--optimizer", "random", "--candidates", "4", "--tokens-per-run", "16000", "--seconds-per-run", "5",
                     "--trace-payloads", "--concurrency", "2"]
            self.assertIn("incomplete", self.cli(*flags, "--budget-tokens", 16000, fail=True))
            report = self.cli(*flags, "--budget-tokens", 500000)
            self.assertEqual(report["mode"], "deterministic_test")
            self.assertEqual(report["train"]["baseline"]["successes"], 2)
            winner = report["selected"]
            self.assertNotEqual(winner, "baseline")
            self.assertNotIn("heldout", report)
            self.assertEqual(report["promotion_decision"]["decision"], "rejected")
            self.assertEqual(report["promotion"]["baseline"]["successes"], 5)
            self.assertEqual(report["promotion"][winner]["successes"], 4)
            self.assertEqual(self.cli("profile", "--store", self.root / "profiles", "active"), {})
            profile = Path(report["profile"])
            self.assertEqual(json.loads(profile.read_text(encoding="utf-8"))["mode"], "deterministic_test")
            imports = self.root / "profiles"
            added = self.cli("profile", "--store", imports, "import", profile)
            self.assertEqual(self.cli("profile", "--store", imports, "active"), {})
            exported = self.root / "export.json"
            self.cli("profile", "--store", imports, "export", added["id"], exported)
            self.assertEqual(json.loads(exported.read_text(encoding="utf-8")), json.loads(profile.read_text(encoding="utf-8")))
            self.assertEqual(self.cli("profile", "--store", imports, "rollback", added["id"])["active"], added["id"])

            old, new = SOLUTIONS["invoice"]
            (self.work / "solution.py").write_bytes(old.encode("utf-8"))
            (self.work / "pricing.py").write_bytes(b"def discounted(value, percent):\n    return value * (100 - percent) // 100\n")
            trace = self.root / "use-profile.jsonl"
            run = self.cli("run", "--model", self.model, "--profile", profile, "--task", "[case:invoice] Fix invoice.",
                           "--workdir", self.work, "--allow-edit", "--allow-command", "--trace", trace,
                           "--trace-payloads", "--deterministic-test")
            self.assertEqual(run["status"], "finished")
            self.assertEqual(run["metrics"]["tools"], 4)
            self.assertEqual(run["metrics"]["cached_tokens"], 32 * run["metrics"]["requests"])
            self.assertEqual((self.work / "solution.py").read_text(encoding="utf-8"), new)
            replayed = self.cli("trace", "replay", trace)
            self.assertEqual(replayed["mode"], "recorded_replay")
            self.assertEqual(replayed["summary"]["answer"], run["answer"])

    def test_adaptive_generations_and_request_budget_resume(self):
        with server() as endpoint:
            self.start(endpoint)
            state = self.root / "evolution"
            flags = ["train", "--model", self.model, "--state", state, "--deterministic-test",
                     "--optimizer", "evolutionary", "--generations", "2", "--candidates", "3",
                     "--tokens-per-run", "16000", "--seconds-per-run", "5", "--budget-tokens", "500000"]
            self.assertIn("incomplete", self.cli(*flags, "--budget-requests", "11", fail=True))
            report = self.cli(*flags, "--budget-requests", "500")
            first, second = report["generations"]
            self.assertEqual(second["generation"], 2)
            records = first["candidates"] + second["candidates"]
            self.assertEqual(len({record["name"] for record in records}), len(records))
            self.assertTrue(any(record["hypothesis"] for record in second["candidates"]))
            self.assertEqual(report["fingerprint"]["server_versions"], [["fixture-v1", "test"]])
            self.assertEqual(self.cli(*flags, "--budget-requests", "500"), report)
            snapshot = self.root / "experiment.zip"
            self.cli("export-experiment", "--state", state, "--output", snapshot)
            with ZipFile(snapshot) as archive:
                self.assertIn("experiment.sqlite3", archive.namelist())
                self.assertIn("report.json", archive.namelist())
                self.assertNotIn("heldout", json.loads(archive.read("suite.snapshot.json")))
                self.assertTrue(any(name.startswith("traces/") for name in archive.namelist()))

    def test_llm_guided_code_candidate_reaches_objective_benchmark(self):
        with server() as endpoint:
            self.start(endpoint)
            suite_path = self.root / "suite.json"
            suite = json.loads((ROOT / "benchmark" / "coding.json").read_text(encoding="utf-8"))
            suite_path.write_text(json.dumps({key: suite[key] for key in ("version", "name", "train", "validation")}))
            state = self.root / "guided"
            result = self.cli("train", "--model", self.model, "--state", state, "--suite", suite_path,
                              "--deterministic-test", "--optimizer", "llm-guided", "--code-candidates",
                              "--generations", "1", "--candidates", "1",
                              "--tokens-per-run", "16000", "--seconds-per-run", "5")
            record = result["generations"][0]["candidates"][0]
            self.assertEqual(record["change"]["axis"], "ranked_code")
            self.assertEqual(record["result"]["runs"], len(suite["train"]))
            self.assertTrue((state / record["change"]["ablation_plan"]).is_file())

    def test_strategy_build_and_static_isolation(self):
        source = self.root / "rank.py"
        state = self.root / "strategy"
        source.write_text("def score(age, successful_tools, edited):\n    return edited * 8 + successful_tools - age\n")
        report = self.cli("strategy", "--source", source, "--state", state)
        self.assertEqual(report["status"], "challenger")
        self.assertEqual(len(report["sandbox_test_scores"]), 18)
        self.assertTrue(Path(report["ablation_plan"]).is_file())
        source.write_text("def score(age, successful_tools, edited):\n    return open('/etc/passwd').read()\n")
        self.assertIn("unsupported ranking expression", self.cli("strategy", "--source", source, "--state", state, fail=True))

    def test_frontier_respects_resource_levels(self):
        with server() as endpoint:
            self.start(endpoint)
            plan = self.root / "plan.json"
            genome = json.loads((ROOT / "genomes" / "default.json").read_text(encoding="utf-8"))
            genome["temperature"] = 0.3
            plan.write_text(json.dumps({
                "levels": [{"requests": 1, "tokens_per_run": 16000, "seconds_per_run": 5},
                           {"requests": 8, "tokens_per_run": 16000, "seconds_per_run": 5}],
                "genomes": {"temperature": genome},
            }))
            report = self.cli("frontier", "--model", self.model, "--state", self.root / "frontier",
                              "--deterministic-test", "--plan", plan)
            arm = [row for row in report["measurements"].values() if row["genome"] == "temperature"]
            self.assertEqual({row["limits"]["requests"]: row["summary"]["successes"] for row in arm}, {1: 0, 8: 2})

    def test_probe_retry_and_secret_redaction(self):
        with server() as endpoint:
            self.start(endpoint)
            probe = self.cli("probe", "--model", self.model, "--state", self.root / "probe",
                             "--seconds-per-run", "5", "--deterministic-test")
            self.assertEqual(probe["summary"]["successes"], 5)
            self.assertEqual(probe["summary"]["metrics"]["failed_tools"], 1)
            for name in ("secret", "retry"):
                trace = self.root / f"{name}.jsonl"
                result = self.cli("run", "--model", self.model, "--task", f"[case:{name}] test",
                                  "--workdir", self.work, "--trace", trace, "--trace-payloads", "--deterministic-test")
                if name == "secret":
                    self.assertNotIn("sk-evolith-secret", trace.read_text(encoding="utf-8"))
                    self.assertEqual(result["answer"], "[redacted]")
                    self.assertIn("unredacted", self.cli("trace", "replay", trace, fail=True))
                else:
                    self.assertEqual(result["metrics"]["api_failures"], 1)
                    self.assertEqual(result["answer"], "API recovered")

    def test_budget_and_committed_session_resume(self):
        with server() as endpoint:
            self.start(endpoint)
            trace = self.root / "budget.jsonl"
            blocked = self.cli("run", "--model", self.model, "--task", "[case:instruction] test",
                               "--workdir", self.work, "--trace", trace, "--deterministic-test",
                               "--micro-usd", "6143")
            self.assertEqual(blocked["status"], "budget_exhausted")
            self.assertEqual(blocked["metrics"]["requests"], 0)

            trace = self.root / "resume.jsonl"
            flags = ("run", "--model", self.model, "--task", "[case:instruction] test",
                     "--workdir", self.work, "--trace", trace, "--trace-payloads", "--deterministic-test")
            initial = self.cli(*flags)
            events = trace.read_text(encoding="utf-8").splitlines(keepends=True)
            self.assertEqual(json.loads(events[-2])["event"], "checkpoint")
            trace.write_text("".join(events[:-1]))
            resumed = self.cli(*flags, "--resume")
            self.assertEqual(resumed["answer"], initial["answer"])
            self.assertEqual(resumed["metrics"]["requests"], 1)
            self.assertEqual(self.cli("trace", "replay", trace)["summary"]["answer"], initial["answer"])

    def test_genome_repeat_guard_executes_and_replays(self):
        with server() as endpoint:
            self.start(endpoint)
            (self.work / "specimen.txt").write_text("specimen")
            genome = json.loads((ROOT / "genomes/default.json").read_text(encoding="utf-8"))
            genome["stages"]["work"]["loop_guard"] = {"module": "consecutive_calls@1", "threshold": 2}
            genome_file = self.root / "genome.json"
            genome_file.write_text(json.dumps(genome))
            trace = self.root / "loop.jsonl"
            result = self.cli("run", "--model", self.model, "--genome", genome_file,
                              "--workdir", self.work, "--task", "[case:loop] test", "--trace", trace,
                              "--deterministic-test", "--trace-payloads")
            self.assertEqual(result["answer"], "Repeated call handled")
            self.assertEqual(result["metrics"]["suppressed_tools"], 1)
            self.assertEqual(self.cli("trace", "replay", trace)["summary"]["metrics"]["repeated_batches"], 1)

    def test_sandbox_cannot_access_host_or_network(self):
        marker = self.root / "outside.txt"
        marker.write_text("outside")
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            listener.listen()
            command = """import os,pathlib,socket,sys
assert pathlib.Path.cwd().is_dir()
assert 'HARNESS_API_KEY' not in os.environ
try: pathlib.Path(sys.argv[1]).read_text()
except OSError: pass
else: raise RuntimeError('host file visible')
try: socket.create_connection(('127.0.0.1', int(sys.argv[2])), timeout=1)
except OSError: pass
else: raise RuntimeError('network accessible')
print('isolated')"""
            result = self.cli("sandbox", "--workdir", self.work, "--", "/usr/bin/python3", "-I", "-S", "-c", command, marker, listener.getsockname()[1])
        self.assertEqual(result["code"], 0, result["stderr"])
        self.assertEqual(result["stdout"].strip(), "isolated")
        self.assertEqual(marker.read_text(encoding="utf-8"), "outside")

    def test_sandbox_readonly_write_and_deadline(self):
        f = self.work / "Unicode 测试.txt"
        f.write_bytes(b"old")
        code = "import pathlib; pathlib.Path('Unicode \u6d4b\u8bd5.txt').write_text('new')"
        result = self.cli("sandbox", "--workdir", self.work, "--", "/usr/bin/python3", "-I", "-S", "-c", code)
        self.assertNotEqual(result["code"], 0)
        self.assertEqual(f.read_bytes(), b"old")
        result = self.cli("sandbox", "--workdir", self.work, "--writable", "--", "/usr/bin/python3", "-I", "-S", "-c", code)
        self.assertEqual(result["code"], 0, result["stderr"])
        self.assertEqual(f.read_bytes(), b"new")
        self.cli("sandbox", "--workdir", self.work, "--seconds", 1, "--", "/usr/bin/python3", "-I", "-S", "-c", "import time; time.sleep(20)", fail=True)



if __name__ == "__main__":
    unittest.main()
