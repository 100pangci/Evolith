# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# SPDX-License-Identifier: MPL-2.0

"""Budgeted, resumable search with a durable trial ledger."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, closing
from datetime import datetime, timezone
import fcntl
import json
from pathlib import Path
import sqlite3
import time

from common import digest, encode, mode, read, runtime_version, validate, write
from evaluation import aggregate, run_case
from search import OPTIMIZERS, SEARCH_PROTOCOL, frontier, objectives


class BudgetExhausted(RuntimeError):
    pass


@contextmanager
def open_experiment(state):
    lock = state / "experiment.lock"
    with lock.open("a") as handle:
        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with closing(sqlite3.connect(state / "experiment.sqlite3")) as db:
            db.executescript("""
                PRAGMA journal_mode=WAL;
                PRAGMA synchronous=FULL;
                CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS trial (
                    job TEXT NOT NULL, attempt INTEGER NOT NULL, status TEXT NOT NULL,
                    reserved_tokens INTEGER NOT NULL, reserved_cost INTEGER NOT NULL,
                    charged_tokens INTEGER, charged_cost INTEGER, result TEXT,
                    PRIMARY KEY(job, attempt)
                );
            """)
            yield db


def setting(db, key, value):
    with db:
        db.execute("INSERT OR IGNORE INTO metadata VALUES (?, ?)", (key, encode(value)))
    return json.loads(db.execute("SELECT value FROM metadata WHERE key=?", (key,)).fetchone()[0])


def billed(db):
    tokens = cost = 0
    for charged_tokens, charged_cost in db.execute("""
        SELECT COALESCE(charged_tokens,reserved_tokens),
               COALESCE(charged_cost,reserved_cost) FROM trial
    """):
        tokens += charged_tokens
        cost += charged_cost
    return tokens, cost


def reserve(db, job, tokens, cost, args):
    total_tokens, total_cost = billed(db)
    if total_tokens + tokens > args.budget_tokens or (
        args.budget_micro_usd is not None and total_cost + cost > args.budget_micro_usd
    ):
        return None
    with db:
        attempt = db.execute("SELECT COALESCE(MAX(attempt),0)+1 FROM trial WHERE job=?", (job,)).fetchone()[0]
        db.execute("INSERT INTO trial VALUES (?,?,'running',?,?,NULL,NULL,NULL)", (job, attempt, tokens, cost))
    return attempt


def finish(db, job, attempt, result):
    metrics = result["metrics"]
    status = "interrupted" if result["status"] == "infrastructure_error" else "done"
    def sqlite_integer(name):
        value = metrics.get(name)
        return min(value, 2**63 - 1) if value is not None else None
    with db:
        db.execute("""
            UPDATE trial SET status=?, charged_tokens=?, charged_cost=?, result=?
            WHERE job=? AND attempt=?
        """, (status, sqlite_integer("accounted_tokens"), sqlite_integer("accounted_micro_usd"),
              encode(result), job, attempt))


def completed(db, job):
    row = db.execute("SELECT result FROM trial WHERE job=? AND status='done' ORDER BY attempt DESC LIMIT 1", (job,)).fetchone()
    return json.loads(row[0]) if row else None


def trial_cost(args, model):
    if model["pricing"] is None:
        if args.budget_micro_usd is not None:
            raise ValueError("budget-usd requires declared provider pricing")
        return None
    price = model["pricing"]
    worst = max(price["input_micro_usd_per_million"], price["output_micro_usd_per_million"])
    # Integer ceiling per request, including usage-less and failed responses.
    return (args.tokens_per_run * worst + 999_999) // 1_000_000 + args.requests


class TrainingStopped(RuntimeError):
    """Stop admitting trials and retain the committed ledger."""


def control(state, deadline):
    path = state / "control.json"
    try:
        mode = read(path)["desired"]
    except FileNotFoundError:
        return
    while mode == "pause":
        if time.time() >= deadline:
            raise BudgetExhausted("wall budget exhausted while paused")
        time.sleep(0.25)
        mode = read(path)["desired"]
    if mode == "stop":
        raise TrainingStopped("training stopped at a trial boundary; ledger saved")


def phase(db, args, state, model_file, genomes, split, cases, deadline, max_cost):
    if not cases:
        raise ValueError(f"split {split} must contain cases")
    jobs = []
    results = {name: [] for name in genomes}
    for name, genome_file in genomes.items():
        for case in cases:
            for repeat in range(args.repeats):
                job = digest([split, name, case["id"], repeat])
                result = completed(db, job)
                if result is None:
                    jobs.append((job, name, genome_file, case))
                else:
                    results[name].append(result)
    with ThreadPoolExecutor(max_workers=args.concurrency) as executor:
        while jobs:
            if args.interactive_control:
                write(state / "progress.json", {"phase": split, "remaining": len(jobs),
                                               "finished": sum(map(len, results.values())), "running": []})
                control(state, deadline)
            pending = []
            for _ in range(min(args.concurrency, len(jobs))):
                job, name, genome_file, case = jobs[0]
                oracle = case["check"]
                allowance = args.seconds_per_run + 4 + 5 * len(oracle.get("tests", []))
                if time.time() + allowance > deadline:
                    break
                attempt = reserve(db, job, args.tokens_per_run, max_cost or 0, args)
                if attempt is None:
                    break
                jobs.pop(0)
                trace = state / "traces" / f"{job}-{attempt}.jsonl"
                future = executor.submit(run_case, args, state, model_file, genome_file, case, trace, max_cost)
                pending.append((job, name, attempt, future))
            if not pending:
                raise BudgetExhausted(f"{split} is incomplete; increase the limiting budget and resume in {state}")
            if args.interactive_control:
                write(state / "progress.json", {"phase": split, "remaining": len(jobs),
                                               "finished": sum(map(len, results.values())),
                                               "running": [name for _, name, _, _ in pending]})
            for job, name, attempt, future in pending:
                result = future.result()
                finish(db, job, attempt, result)
                results[name].append(result)
            if any(row["status"] in {"provider_budget_violation", "infrastructure_error"} for rows in results.values() for row in rows):
                raise RuntimeError(f"{split}: provider budget violation or infrastructure failure; see trial ledger and traces")
    return {name: aggregate(rows) for name, rows in results.items()}


def model_profile(args, model, genome, suite, best, baseline, schedule, identity):
    stage_modules = {stage["context"]["module"] for stage in genome["stages"].values()}
    stage_modules |= {stage["dispatch"] for stage in genome["stages"].values()}
    stage_modules |= {stage["loop_guard"]["module"] for stage in genome["stages"].values() if "loop_guard" in stage}
    data = {
        "schema_version": 1, "mode": mode(args), "runtime": runtime_version(), "model": model,
        "genome": genome, "suite": suite["name"], "suite_hash": digest(suite),
        "strategy_versions": sorted(stage_modules), "created_at": schedule["created_at"],
        "budget": schedule["budget"],
        "baseline": {"train": baseline["train"], "validation": baseline["validation"], "heldout": baseline["heldout"]},
        "validation": best["validation"], "heldout": best["heldout"],
        "lineage": [identity, digest(args.base_value)],
    }
    return {"id": digest(data), **data}


def train(args, state, model, suite):
    if args.repeats < 1:
        raise ValueError("at least one repeat is required")
    max_cost = trial_cost(args, model)
    state.joinpath("traces").mkdir(exist_ok=True)
    state.joinpath("genomes").mkdir(exist_ok=True)
    identity_data = {
        "runtime": runtime_version(), "model": digest(model), "mode": mode(args),
        "suite": digest(suite), "base": digest(args.base_value), "seed": args.seed, "optimizer": args.optimizer,
        "requests": args.requests, "tokens_per_run": args.tokens_per_run,
        "seconds_per_run": args.seconds_per_run, "repeats": args.repeats,
        "finalists": args.finalists, "candidates": args.candidates, "trace_payloads": args.trace_payloads,
        "search_protocol": SEARCH_PROTOCOL, "probe": digest(args.probe_summary),
    }
    if args.search_overrides:
        identity_data["search_space"] = digest(args.search_overrides)
    if args.candidate_policy != "pareto":
        identity_data["candidate_policy"] = args.candidate_policy
    with open_experiment(state) as db:
        if setting(db, "identity", identity_data) != identity_data:
            raise ValueError("experiment identity changed; select a new state directory")
        origin = setting(db, "started", time.time())
        deadline = origin + args.budget_seconds
        charged_tokens, charged_cost = billed(db)
        if charged_tokens > args.budget_tokens or (
            args.budget_micro_usd is not None and charged_cost > args.budget_micro_usd
        ):
            raise BudgetExhausted("configured budget is below already accounted usage")
        with db:
            db.execute("UPDATE trial SET status='interrupted' WHERE status='running'")
        model_file = state / "model.json"
        write(model_file, model)
        genomes = {"baseline": args.base_value}
        paths = {}

        def add_genomes(entries):
            for name, genome in entries.items():
                path = state / "genomes" / f"{name}.json"
                write(path, genome)
                validate(path)
                paths[name] = path

        def run_split(split, selected):
            choices = {name: paths[name] for name in selected}
            return phase(db, args, state, model_file, choices, split, suite.get(split, []), deadline, max_cost)

        add_genomes(genomes)
        training = run_split("train", ["baseline"])
        candidates = list(OPTIMIZERS[args.optimizer](args.base_value, args.candidates, args.seed, training["baseline"], args.probe_summary, args.search_axes))
        if len(candidates) != args.candidates:
            raise ValueError("search space cannot produce the requested number of distinct candidates")
        generated = {candidate["name"]: candidate for candidate in candidates}
        if setting(db, "candidates", generated) != generated:
            raise RuntimeError("recorded candidate set differs")
        genomes.update(generated)
        add_genomes(generated)
        training.update(run_split("train", generated))
        pareto = frontier(training)
        pool = pareto if args.candidate_policy == "pareto" else list(training)
        finalists = sorted((name for name in pool if name != "baseline"),
                           key=lambda name: (*objectives(training[name]), name))[:args.finalists]
        if not finalists:
            remaining = sorted((name for name in paths if name != "baseline"),
                               key=lambda name: (*objectives(training[name]), name))
            finalists = remaining[:args.finalists]
        validation = run_split("validation", ["baseline", *finalists])
        winner = min(validation, key=lambda name: (*objectives(validation[name]), name != "baseline", name))
        if setting(db, "frozen_winner", winner) != winner:
            raise RuntimeError("recorded selection differs")
        heldout = run_split("heldout", list(dict.fromkeys(["baseline", winner])))
        charged_tokens, charged_cost = billed(db)
        schedule = {
            "created_at": datetime.fromtimestamp(origin, timezone.utc).isoformat(),
            "budget": {"limit_tokens": args.budget_tokens, "limit_micro_usd": args.budget_micro_usd,
                       "limit_seconds": args.budget_seconds, "concurrency": args.concurrency,
                       "accounted_tokens": charged_tokens,
                       "accounted_micro_usd": charged_cost if max_cost is not None else None},
        }
        baseline = {split: data["baseline"] for split, data in
                    (("train", training), ("validation", validation), ("heldout", heldout))}
        best = {"validation": validation[winner], "heldout": heldout[winner]}
        profile = model_profile(args, model, genomes[winner], suite, best, baseline, schedule, digest(identity_data))
        file = state / "profile.json"
        write(file, profile)
        validate(file, profile=True)
        report = {"mode": mode(args), "train": training, "pareto": pareto, "validation": validation,
                  "selected": winner, "heldout": heldout, "profile": str(file), "budget": schedule["budget"]}
        write(state / "report.json", report)
        return report
