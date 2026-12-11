# SPDX-License-Identifier: MPL-2.0
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from test_end_to_end import BIN, server


class NativeValidation(unittest.TestCase):
    def test_native_validation_budget_resume_and_scoping(self):
        with tempfile.TemporaryDirectory() as directory, server() as endpoint:
            root = Path(directory)
            env = dict(os.environ, EVOLITH_STATE_DIR=str(root / "state"))
            model = root / "model.json"
            model.write_text(json.dumps({
                "id": "test-fixture", "provider": "loopback-test", "base_url": endpoint,
                "context_limit": 4096,
                "pricing": {"input_micro_usd_per_million": 1000000,
                            "output_micro_usd_per_million": 2000000,
                            "cached_input_micro_usd_per_million": 100000}
            }))
            def cli(*args):
                result = subprocess.run([BIN, *map(str, args)], env=env, text=True,
                                        encoding="utf-8", capture_output=True, timeout=120)
                self.assertEqual(result.returncode, 0, result.stderr)
                return json.loads(result.stdout)
            cli("model-store", "add", "fixture", model)
            # Pure answer tasks exercise the native orchestration without a project toolchain.
            suite = {"version": 1, "name": "native-test"}
            for split in ("probe", "train", "validation", "promotion", "heldout"):
                suite[split] = [{"id": split, "project": split, "family": "test",
                                 "task": "[case:instruction] Reply with INSTRUCT-42",
                                 "check": {"kind": "answer", "want": "INSTRUCT-42"}}]
            suite_path = root / "suite.json"
            suite_path.write_text(json.dumps(suite))
            args = ("validate-benefit", "--model", "fixture", "--budget-usd", "5",
                    "--suite", suite_path, "--deterministic-test")
            result = cli(*args)
            self.assertEqual(result["comparison"]["decision"], "Inconclusive")
            self.assertEqual(result["comparison"]["evidence_scope"], "development_only")
            self.assertEqual(result["heldout"]["baseline"]["runs"], 2)
            self.assertEqual(result["heldout"]["full"]["success_rate"], 1)
            self.assertLess(result["spent_micro_usd"], 5000000)
            self.assertEqual(result["heldout"]["full"]["cache_hit_rate"], 0.5)
            resumed = cli(*args, "--resume", Path(result["root"]).name)
            self.assertEqual(resumed["spent_micro_usd"], result["spent_micro_usd"])
            self.assertEqual(resumed["comparison"], result["comparison"])
            # A low budget does not dispatch an unreserved request or claim improvement.
            tiny = cli("validate-benefit", "--model", "fixture", "--budget-usd", "0.000001",
                       "--suite", suite_path, "--deterministic-test")
            self.assertEqual(tiny["spent_micro_usd"], 0)
            self.assertEqual(tiny["comparison"]["decision"], "Inconclusive")

    def test_setup_environment_key_and_streaming(self):
        import http.server
        import threading
        class SetupHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass
            def do_GET(self):
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b'{"data":[{"id":"fixture"}]}')
            def do_POST(self):
                assert self.headers["Authorization"] == "Bearer local-setup-secret"
                self.rfile.read(int(self.headers["Content-Length"]))
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(b'data: {"model":"fixture","choices":[{"index":0,"delta":{"content":"OK"},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n')
        with tempfile.TemporaryDirectory() as directory, http.server.ThreadingHTTPServer(("127.0.0.1",0),SetupHandler) as service:
            thread=threading.Thread(target=service.serve_forever)
            thread.start()
            try:
                env=dict(os.environ, EVOLITH_STATE_DIR=directory, EVOLITH_TEST_KEY="local-setup-secret")
                result=subprocess.run([BIN,"setup","--endpoint",f"http://127.0.0.1:{service.server_port}/v1","--key-env","EVOLITH_TEST_KEY"], input="1\n4096\nn\nfixture\ny\n", text=True, capture_output=True, env=env, timeout=30)
                self.assertEqual(result.returncode,0,result.stderr)
                result=subprocess.run([BIN,"model-store","list"],text=True,capture_output=True,env=env,check=True)
                self.assertIn("fixture",result.stdout)
                self.assertNotIn("local-setup-secret",result.stdout)
                for path in Path(directory).rglob("*.json"):
                    self.assertNotIn("local-setup-secret",path.read_text())
            finally:
                service.shutdown()
                thread.join()

    def test_native_mutation_differential(self):
        import sys
        from copy import deepcopy
        from test_end_to_end import ROOT
        sys.path.insert(0,str(ROOT/"optimizer"))
        from search import edit
        original=json.loads((ROOT/"genomes/default.json").read_text())
        mutations=[
            ("context",["window@1",3]),("dispatch","read_parallel@1"),
            ("temperature",0.3),("guidance",True),("instruction_position","task"),
            ("verify",True),("low_budget",2),("repeat_recovery",True),
            ("loop_guard",4),("tool_order","reverse"),("tool_limit",30),
            ("output_budget",512),("evidence",2),("first_tools",True),
            ("verify",False),("loop_guard",0),("recovery","stop"),
            ("recovery","retry"),("guidance",False),
        ]
        with tempfile.TemporaryDirectory() as directory:
            path=Path(directory)/"g.json"
            actual=deepcopy(original)
            expected=deepcopy(original)
            for axis,choice in mutations:
                path.write_text(json.dumps(actual))
                result=subprocess.run([BIN,"mutate-genome",path,axis,json.dumps(choice)],text=True,capture_output=True)
                self.assertEqual(result.returncode,0,f"{axis}: {result.stderr}")
                actual=json.loads(result.stdout)
                expected=edit(expected,axis,choice)
                self.assertEqual(actual,expected,axis)

    def test_native_strategy_differential(self):
        import sys
        from test_end_to_end import ROOT
        sys.path.insert(0,str(ROOT/"optimizer"))
        from strategy import compile_source
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory)
            file=root/"score.py"
            for i,expression in enumerate(("edited * 8 + successful_tools - age","age if edited > 0 else -4", "(age + 2) * (successful_tools - 3)","edited if age > 2 else successful_tools if edited > 0 else 0")):
                source=f"def score(age, successful_tools, edited):\n    return {expression}\n"
                file.write_text(source)
                result=subprocess.run([BIN,"strategy","--source",file,"--state",root/str(i)],text=True,capture_output=True)
                self.assertEqual(result.returncode,0,result.stderr)
                report=json.loads(result.stdout)
                candidate=json.loads(Path(report["genome"]).read_text())
                self.assertEqual(candidate["stages"]["work"]["context"]["score"],compile_source(source))
            for expression in ("open('/etc/passwd').read()","age ** 2","(lambda: 1)()","age; import os","age > 0"):
                file.write_text(f"def score(age, successful_tools, edited):\n    return {expression}\n")
                result=subprocess.run([BIN,"strategy","--source",file,"--state",root/"invalid"],text=True,capture_output=True)
                self.assertNotEqual(result.returncode,0,expression)
