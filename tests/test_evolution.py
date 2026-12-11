# SPDX-License-Identifier: MPL-2.0
"""Focused checks for independent promotion and feedback-driven mutation."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "optimizer"))

from evaluation import load_suite
from promotion import assess
from search import adaptive_batch, edit, search_axes


def trial(project, repeat, success, version="fixture"):
    return {"case": project, "repeat": repeat, "project": project,
            "family": "repair", "architecture_ok": True, "regressions_passed": 1,
            "success": success, "wall_ms": 100, "metrics": {"accounted_micro_usd": 20},
            "observation": {"versions": [["service-model", version]]}}


class Promotion(unittest.TestCase):
    def test_requires_project_evidence_and_rejects_regressions_and_drift(self):
        baseline = [trial(str(i), repeat, False) for i in range(5) for repeat in range(2)]
        candidate = [trial(str(i), repeat, True) for i in range(5) for repeat in range(2)]
        self.assertEqual(assess(baseline, candidate)["decision"], "approved")
        self.assertEqual(assess(baseline[:4], candidate[:4])["decision"], "inconclusive")
        self.assertEqual(assess(baseline, candidate, max_cost=50)["reason"], "cost_limit")
        self.assertEqual(assess(baseline, candidate, max_latency=50)["reason"], "latency_limit")
        self.assertEqual(assess(baseline, candidate, expected_versions=[("service-model", "rotated")])["reason"],
                         "model_version_changed")
        candidate[0]["regressions_passed"] = 0
        self.assertEqual(assess(baseline, candidate)["decision"], "rejected")

    def test_repeated_tasks_in_same_project_do_not_inflate_evidence(self):
        baseline = [trial(str(i), repeat, False) for i in range(10) for repeat in range(2)]
        candidate = [trial(str(i), repeat, True) for i in range(10) for repeat in range(2)]
        for row in [*baseline, *candidate]:
            row["project"] = "shared"
        self.assertEqual(assess(baseline, candidate)["decision"], "inconclusive")


class Search(unittest.TestCase):
    def test_removes_verification_and_uses_failures_to_choose_mutation(self):
        original = json.loads((ROOT / "genomes/default.json").read_text(encoding="utf-8"))
        profile = json.loads(json.dumps(original))
        self.assertIn("verify", edit(profile, "verify", True)["stages"])
        self.assertEqual(edit(profile, "verify", False), original)
        base = {"baseline": original}
        summary = {"baseline": {"success_rate": 0.0, "wall_ms": 5, "metrics": {}}}
        axes = search_axes({})
        loop = adaptive_batch("coordinate", base, summary, {"baseline": {"repeated_batch": 2}}, [], 1, 4, axes)
        early = adaptive_batch("coordinate", base, summary,
                               {"baseline": {"finished_without_acceptance": 2}}, [], 1, 4, axes)
        self.assertIn(loop[0]["change"]["axis"], {"loop_guard", "repeat_recovery"})
        self.assertEqual(early[0]["change"]["axis"], "verify")


class Suite(unittest.TestCase):
    def test_loads_a_pinned_git_blob_and_seals_heldout_payload(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            repo = root / "repo"
            repo.mkdir()
            flags = ["git", "-C", str(repo), "-c", "core.autocrlf=false", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid"]
            subprocess.run([*flags, "init", "-q"], check=True)
            file = repo / "solution.py"
            file.write_bytes(b"first\n")
            subprocess.run([*flags, "add", "solution.py"], check=True)
            subprocess.run([*flags, "commit", "-qm", "pin"], check=True)
            commit = subprocess.check_output([*flags, "rev-parse", "HEAD"], text=True).strip()
            file.write_bytes(b"modified\n")
            suite = {"version": 1, "name": "pin", "train": [
                {"id": "repo", "project": "first", "git": {"repo": "repo", "commit": commit, "paths": ["solution.py"]},
                 "check": {"kind": "answer", "want": "ok"}}
            ], "heldout": [{"id": "sealed", "project": "sealed", "git": {"repo": "missing"}}]}
            path = root / "suite.json"
            path.write_text(json.dumps(suite))
            loaded = load_suite(path, training=True)
            self.assertNotIn("heldout", loaded)
            self.assertEqual(loaded["train"][0]["files"]["solution.py"], "first\n")
