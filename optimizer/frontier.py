# SPDX-License-Identifier: MPL-2.0
"""Measure a fixed panel of Genomes across per-trial resource levels."""
from collections import defaultdict
from copy import copy
import time

from common import digest, mode, read, runtime_hash, validate, write
from evaluation import aggregate
from search import frontier
from training import billed, open_experiment, phase, setting, trial_cost


def measure(args, state, model, suite):
    base = read(args.genome)
    plan = read(args.plan)
    levels = plan["levels"]
    if not isinstance(levels, list) or not 1 <= len(levels) <= 16 or len({digest(level) for level in levels}) != len(levels):
        raise ValueError("frontier requires 1–16 distinct resource levels")
    genomes = {"default": base}
    arms = plan.get("genomes", {})
    if not isinstance(arms, dict) or len(arms) > 16 or "default" in arms:
        raise ValueError("invalid frontier Genome arms")
    for name, file in arms.items():
        genomes[name] = file if isinstance(file, dict) else read(args.plan.resolve().parent / file)
    cases = suite[args.split]
    model_file = state / "model.json"
    state.joinpath("traces").mkdir(exist_ok=True)
    identity = {"model": model, "mode": mode(args), "suite_hash": digest(suite), "split": args.split,
                "runtime_hash": runtime_hash(), "environment": args.environment, "levels": levels, "genome_hashes": {name: digest(genome) for name, genome in genomes.items()},
                "repeats": args.repeats, "trace_payloads": args.trace_payloads}
    args.concurrency = 1
    args.interactive_control = False
    with open_experiment(state) as db:
        if setting(db, "frontier_identity", identity) != identity or db.execute(
            "SELECT 1 FROM metadata WHERE key='identity'"
        ).fetchone():
            raise ValueError("experiment identity changed; select a new state directory")
        origin = setting(db, "started", time.time())
        deadline = time.monotonic() + (origin + args.budget_seconds - time.time())
        consumed = billed(db)
        if consumed[0] > args.budget_tokens or consumed[2] > args.budget_requests or (
            args.budget_micro_usd is not None and consumed[1] > args.budget_micro_usd
        ):
            raise ValueError("budget is below accounted usage")
        with db:
            db.execute("UPDATE trial SET status='interrupted' WHERE status='running'")
        write(model_file, model)
        write(state / "suite.snapshot.json", suite)
        paths = {}
        for index, (name, genome) in enumerate(genomes.items()):
            path = state / "genomes" / f"{index}.json"
            write(path, genome)
            validate(path)
            paths[name] = path

        report = {"environment": args.environment, "identity": identity, "mode": mode(args), "measurements": {}}
        summaries = {}
        for level in levels:
            run_args = copy(args)
            for key, limit in (("requests", 1000), ("tokens_per_run", 10**9), ("seconds_per_run", 3600)):
                value = level[key]
                if type(value) is not int or not 1 <= value <= limit:
                    raise ValueError(f"invalid frontier resource level: {key}")
                setattr(run_args, key, value)
            rows = phase(db, run_args, state, model_file, paths, f"frontier:{digest(level)}",
                         cases, deadline, trial_cost(run_args, model))
            default = aggregate(rows["default"])
            for name, measurements in rows.items():
                groups = defaultdict(list)
                difficulty = defaultdict(list)
                for row in measurements:
                    groups[row["family"]].append(row)
                    difficulty[row["difficulty"]].append(row)
                key = f"{name}@{digest(level)[:12]}"
                summary = aggregate(measurements)
                summaries[key] = summary
                report["measurements"][key] = {
                    "genome": name, "limits": level, "summary": summary, "cases": measurements,
                    "delta_vs_default": summary["success_rate"] - default["success_rate"],
                    "families": {family: aggregate(items) for family, items in groups.items()},
                    "difficulty": {level: aggregate(items) for level, items in difficulty.items()},
                }
        report["pareto"] = frontier(summaries)
        report["budget"] = dict(zip(("accounted_tokens", "accounted_micro_usd", "accounted_requests"), billed(db)))
        write(state / "report.json", report)
        return report
