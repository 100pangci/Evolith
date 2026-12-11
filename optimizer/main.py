# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# SPDX-License-Identifier: MPL-2.0

"""Evolith CLI for objective evaluations and Genome training."""
import argparse
import atexit
from datetime import datetime, timezone
from decimal import Decimal, InvalidOperation
import platform_support as host
import json
import shutil
import os
from pathlib import Path
import sys
import time
import uuid

from common import ROOT, call, digest, mode, read, validate, write
from evaluation import aggregate, load_suite, preflight
from search import OPTIMIZERS, search_axes
from exporting import export_experiment
from feedback import fingerprint
from frontier import measure
from strategy import build
from training import open_experiment, phase, train, trial_cost


def usd(text):
    try:
        value = Decimal(text) * 1_000_000
        if not value.is_finite() or not 1 <= value <= 10**12 or value != value.to_integral_value():
            raise ValueError()
        return int(value)
    except (InvalidOperation, ValueError) as error:
        raise argparse.ArgumentTypeError("use a positive USD amount with up to six decimal places") from error


def bounded(low, high):
    def parse(text):
        value = int(text)
        if not low <= value <= high:
            raise argparse.ArgumentTypeError(f"expected a value from {low} through {high}")
        return value
    return parse


def options():
    parser = argparse.ArgumentParser(prog="evolith")
    actions = parser.add_subparsers(dest="action", required=True)
    for name in ("benchmark", "train", "evaluate", "probe", "frontier"):
        action = actions.add_parser(name)
        action.add_argument("--model", type=Path, required=True)
        action.add_argument("--suite", type=Path, default=ROOT / "benchmark/coding.json")
        action.add_argument("--state", type=Path, required=True)
        action.add_argument("--genome", type=Path, default=ROOT / "genomes/default.json")
        action.add_argument("--requests", type=bounded(1, 1000), default=12)
        action.add_argument("--tokens-per-run", type=bounded(1, 10**9), default=250_000)
        action.add_argument("--seconds-per-run", type=bounded(1, 3600), default=90)
        action.add_argument("--repeats", type=bounded(1, 100), default=1)
        action.add_argument("--trace-payloads", action="store_true")
        action.add_argument("--deterministic-test", action="store_true", help=argparse.SUPPRESS)
        action.add_argument("--budget-tokens", type=bounded(1, 10**12))
        action.add_argument("--budget-usd", dest="budget_micro_usd", type=usd)
        action.add_argument("--budget-seconds", type=bounded(1, 10**7))
        action.add_argument("--budget-requests", type=bounded(1, 10**8))
        if name == "train":
            action.add_argument("--interactive-control", action="store_true", help=argparse.SUPPRESS)
            action.add_argument("--probe-report", type=Path)
            action.add_argument("--code-candidates", action="store_true")
            action.add_argument("--search-space", type=Path)
            action.add_argument("--candidate-policy", choices=("pareto", "quality"), default="pareto")
            action.add_argument("--optimizer", choices=OPTIMIZERS, default="evolutionary")
            action.add_argument("--candidates", type=bounded(1, 100), default=4)
            action.add_argument("--finalists", type=bounded(1, 100), default=2)
            action.add_argument("--seed", type=int, default=1)
            action.add_argument("--concurrency", type=bounded(1, 32), default=1)
            action.add_argument("--generations", type=bounded(1, 100))
            action.add_argument("--patience", type=bounded(1, 100), default=3)
            action.add_argument("--max-promotion-usd", dest="max_promotion_micro_usd", type=usd)
            action.add_argument("--max-promotion-wall-ms", type=bounded(1, 3_600_000))
        if name in {"benchmark", "evaluate"}:
            action.add_argument("--split", choices=("train", "validation", "heldout"),
                                default="heldout" if name == "evaluate" else "train")
        if name == "frontier":
            action.add_argument("--plan", type=Path, required=True)
            action.add_argument("--split", choices=("train", "validation"), default="validation")
        if name == "evaluate":
            action.add_argument("--profile", type=Path, required=True)
            action.add_argument("--transfer", action="store_true",
                                help="evaluate the Profile Genome on a different model identity")
    exporting = actions.add_parser("export-experiment")
    exporting.add_argument("--state", type=Path, required=True)
    exporting.add_argument("--output", type=Path, required=True)
    strategy = actions.add_parser("strategy")
    strategy.add_argument("--source", type=Path, required=True)
    strategy.add_argument("--state", type=Path, required=True)
    strategy.add_argument("--genome", type=Path, default=ROOT / "genomes/default.json")
    strategy.add_argument("--stage")
    strategy.add_argument("--keep", type=bounded(0, 128), default=3)
    strategy.add_argument("--recall", type=bounded(1, 32), default=4)
    strategy.add_argument("--requests", type=bounded(1, 1000), default=12)
    strategy.add_argument("--tokens-per-run", type=bounded(1, 10**9), default=250_000)
    strategy.add_argument("--seconds-per-run", type=bounded(1, 3600), default=90)
    profile = actions.add_parser("profile")
    default_store = Path(os.environ.get("EVOLITH_STATE_DIR", host.state_base() / "evolith")) / "profiles"
    profile.add_argument("--store", type=Path, default=default_store)
    commands = profile.add_subparsers(dest="profile_action", required=True)
    commands.add_parser("list")
    commands.add_parser("active")
    for name in ("import", "export", "compare", "rollback"):
        command = commands.add_parser(name)
        if name == "import":
            command.add_argument("file", type=Path)
        else:
            command.add_argument("id")
        if name == "export":
            command.add_argument("file", type=Path)
        if name == "compare":
            command.add_argument("other")
    return parser.parse_args()


def manage(args):
    store = args.store.resolve()
    store.mkdir(parents=True, exist_ok=True, mode=0o700)

    def lookup(profile_id):
        if len(profile_id) != 64 or any(c not in "0123456789abcdef" for c in profile_id):
            raise ValueError("invalid Profile ID")
        return read(store / f"{profile_id}.json")

    with (store / ".lock").open("a+b") as lock:
        host.lock_file(lock)
        return manage_locked(args, store, lookup)


def manage_locked(args, store, lookup):
    action = args.profile_action
    index = store / "active.json"
    active = read(index) if index.exists() else {}
    if action == "active":
        return active
    if action == "list":
        return [{"id": item["id"], "model": item["model"], "created_at": item["created_at"],
                 "mode": item["mode"], "active": item["id"] in active.values()}
                for path in sorted(store.glob("[0-9a-f]" * 64 + ".json")) if (item := read(path))]
    if action == "import":
        validate(args.file, profile=True)
        item = read(args.file)
        content = {key: value for key, value in item.items() if key != "id"}
        if digest(content) != item["id"]:
            raise ValueError("Profile content hash differs")
        target = store / f"{item['id']}.json"
        if target.exists() and read(target) != item:
            raise ValueError("Profile ID collision")
        if not target.exists():
            write(target, item)
        return {"id": item["id"], "file": str(target), "status": "challenger"}
    item = lookup(args.id)
    if action == "rollback":
        active[digest([item["model"], item["mode"]])] = item["id"]
        write(index, active)
        return {"active": item["id"], "file": str(store / f"{item['id']}.json")}
    if action == "export":
        with args.file.open("x") as handle:
            json.dump(item, handle, ensure_ascii=False, indent=2)
            handle.write("\n")
        return {"file": str(args.file)}
    other = lookup(args.other)
    fields = ("model", "genome", "validation", "promotion", "heldout")
    return {"same_model": item["model"] == other["model"],
            "same_suite": item["suite_hash"] == other["suite_hash"], "same_mode": item["mode"] == other["mode"],
            "left": {key: item.get(key) for key in fields}, "right": {key: other.get(key) for key in fields}}


def research_budget(args):
    required = ("budget_tokens", "budget_seconds", "budget_requests", "budget_micro_usd")
    if not args.deterministic_test and any(getattr(args, field) is None for field in required):
        raise ValueError("live experiments require --budget-tokens, --budget-seconds, --budget-requests and --budget-usd")
    for field, default in (("budget_tokens", 10_000_000), ("budget_seconds", 3600), ("budget_requests", 10_000)):
        if getattr(args, field) is None:
            setattr(args, field, default)


def execute(args):
    if args.action == "profile":
        return manage(args)
    if args.action == "strategy":
        return build(args)
    if args.action == "export-experiment":
        return export_experiment(args.state, args.output)
    research_budget(args)
    model = read(args.model)
    # Runtime serializes optional identity fields consistently for Profile matching.
    for field in ("checkpoint", "reasoning_effort", "pricing", "parallel_tool_calls",
                  "include_stream_usage", "echo_reasoning", "output_token_field"):
        model.setdefault(field, None)
    if model["pricing"] is not None:
        model["pricing"].setdefault("cached_input_micro_usd_per_million", None)
    opens_holdout = args.action in {"benchmark", "evaluate"} and args.split == "heldout"
    suite = load_suite(args.suite, training=not opens_holdout)
    state = args.state.resolve()
    state.mkdir(parents=True, exist_ok=True, mode=0o700)
    preflight(state)
    args.environment = host.environment()
    args.genome = args.genome.resolve()
    args.model = args.model.resolve()
    if args.action == "frontier":
        return measure(args, state, model, suite)
    if args.action == "train":
        if args.code_candidates and args.optimizer != "llm-guided":
            raise ValueError("code-candidates requires llm-guided search")
        if args.generations is None:
            args.generations = 1 if args.optimizer == "random" else 3
        if args.max_promotion_micro_usd is not None and model["pricing"] is None:
            raise ValueError("promotion cost limit requires declared provider pricing")
        args.search_overrides = read(args.search_space) if args.search_space else {}
        args.search_axes = search_axes(args.search_overrides)
        args.base_value = read(args.genome)
        args.probe_summary = None
        if args.probe_report:
            probe = read(args.probe_report)
            if probe["split"] != "probe" or probe["mode"] != mode(args) or probe["model"] != model:
                raise ValueError("probe report must come from the same model identity and mode")
            if probe.get("environment") != args.environment:
                raise ValueError("probe execution environment changed; run a fresh probe on this platform")
            if probe["genome_hash"] != digest(args.base_value):
                raise ValueError("probe report must use the same baseline Genome")
            args.probe_summary = probe
        return train(args, state, model, suite)

    case_split = "probe" if args.action == "probe" else args.split
    cases = suite.get(case_split, [])
    if not cases:
        raise ValueError(f"empty split {case_split}")
    result_dir = state / f"{case_split}-{uuid.uuid4().hex}"
    result_dir.mkdir(mode=0o700)
    write(result_dir / "suite.snapshot.json", suite)
    genome_file = args.genome
    source_profile = None
    if args.action == "evaluate":
        validate(args.profile, profile=True)
        profile = read(args.profile)
        if profile["mode"] != mode(args) or (profile["model"] != model and not args.transfer):
            raise ValueError("Profile model identity or experiment mode mismatch")
        source_profile = profile["id"]
        genome_file = result_dir / "genome.json"
        write(genome_file, profile["genome"])
    validate(genome_file)
    model_file = result_dir / "model.json"
    write(model_file, model)
    args.interactive_control = False
    args.concurrency = 1
    result_dir.joinpath("traces").mkdir()
    with open_experiment(result_dir) as db:
        results = phase(db, args, result_dir, model_file, {"evaluation": genome_file}, case_split, cases,
                        time.monotonic() + args.budget_seconds, trial_cost(args, model))["evaluation"]
    report = {"environment": args.environment, "mode": mode(args), "model": model, "split": case_split, "suite_hash": digest(suite),
              "created_at": datetime.now(timezone.utc).isoformat(), "summary": aggregate(results), "cases": results,
              "profile": source_profile, "genome_hash": digest(read(genome_file))}
    if args.action == "probe":
        report["fingerprint"] = fingerprint(model, mode(args), {
            "suite_hash": digest(suite), "genome_hash": report["genome_hash"], "environment": args.environment,
            "requests": args.requests, "repeats": args.repeats,
        }, results, {})
        report["observations"] = {case["id"]: aggregate([row for row in results if row["case"] == case["id"]])
                                  for case in cases}
    report["report"] = str(result_dir / "report.json")
    write(result_dir / "report.json", report)
    if any(row["status"] in {"infrastructure_error", "provider_budget_violation"} for row in results):
        raise RuntimeError(f"benchmark infrastructure or provider budget failure; inspect {result_dir}")
    return report


if __name__ == "__main__":
    bundle = os.environ.get("EVOLITH_BUNDLE_DIR")
    if bundle and Path(bundle).resolve() == ROOT and ROOT.name.startswith(".tmp") and (ROOT / "evolith").is_file():
        atexit.register(shutil.rmtree, ROOT, ignore_errors=True)
    try:
        args = options()
        result = execute(args)
        state = os.environ.get("EVOLITH_ACCEPT_STATE")
        identity = os.environ.get("EVOLITH_ACCEPT_EXPERIMENT")
        if bundle and state and identity and args.action == "train" and result["mode"] == "live":
            call(["accept-experiment", state, identity], timeout=30)
        print(json.dumps(result, ensure_ascii=False, indent=2))
    except (ValueError, KeyError, TypeError, OSError, RuntimeError, SyntaxError) as error:
        sys.exit(f"evolith: {error}")
    except KeyboardInterrupt:
        sys.exit(130)
