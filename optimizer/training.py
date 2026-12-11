# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# SPDX-License-Identifier: MPL-2.0

"""Budgeted, resumable search with a durable trial ledger."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, closing
from datetime import datetime, timezone
import platform_support as host
import json
from pathlib import Path
import sqlite3
import sys
import time

from common import digest, encode, mode, read, runtime_hash, runtime_version, validate, write
from evaluation import aggregate, run_case
from feedback import fingerprint, search_feedback
from promotion import assess
from search import SEARCH_PROTOCOL, adaptive_batch, frontier, genome_id, objectives, random_search, HYPOTHESES
from strategy import strategy_genome


class BudgetExhausted(RuntimeError):
    pass


@contextmanager
def open_experiment(state):
    lock = state / "experiment.lock"
    with lock.open("a+b") as handle:
        host.lock_file(handle, blocking=False)
        with closing(sqlite3.connect(state / "experiment.sqlite3")) as db:
            db.executescript("""
                PRAGMA journal_mode=WAL;
                PRAGMA synchronous=FULL;
                CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS trial (
                    job TEXT NOT NULL, attempt INTEGER NOT NULL, status TEXT NOT NULL,
                    reserved_tokens INTEGER NOT NULL, reserved_cost INTEGER NOT NULL,
                    charged_tokens INTEGER, charged_cost INTEGER, result TEXT,
                    reserved_requests INTEGER, charged_requests INTEGER,
                    PRIMARY KEY(job, attempt)
                );
            """)
            columns = {row[1] for row in db.execute("PRAGMA table_info(trial)")}
            with db:
                for column in ("reserved_requests", "charged_requests"):
                    if column not in columns:
                        db.execute(f"ALTER TABLE trial ADD COLUMN {column} INTEGER")
            yield db


def setting(db, key, value):
    with db:
        db.execute("INSERT OR IGNORE INTO metadata VALUES (?, ?)", (key, encode(value)))
    return json.loads(db.execute("SELECT value FROM metadata WHERE key=?", (key,)).fetchone()[0])


def billed(db):
    return db.execute("""
        SELECT COALESCE(SUM(COALESCE(charged_tokens,reserved_tokens)),0),
               COALESCE(SUM(COALESCE(charged_cost,reserved_cost)),0),
               COALESCE(SUM(COALESCE(charged_requests,reserved_requests)),0)
        FROM trial
    """).fetchone()


def reserve(db, job, tokens, cost, args):
    total_tokens, total_cost, total_requests = billed(db)
    if total_requests + args.requests > args.budget_requests or total_tokens + tokens > args.budget_tokens or (
        args.budget_micro_usd is not None and total_cost + cost > args.budget_micro_usd
    ):
        return None
    with db:
        attempt = db.execute("SELECT COALESCE(MAX(attempt),0)+1 FROM trial WHERE job=?", (job,)).fetchone()[0]
        db.execute("""
            INSERT INTO trial(job,attempt,status,reserved_tokens,reserved_cost,reserved_requests)
            VALUES (?,?,'running',?,?,?)
        """, (job, attempt, tokens, cost, args.requests))
    return attempt


def failure_is_external(result):
    return result["status"] == "infrastructure_error" or (
        result.get("observation", {}).get("failures", {}).get("provider_error", 0) > 0
    )


def finish(db, job, attempt, result):
    metrics = result["metrics"]
    status = "interrupted" if failure_is_external(result) else "done"
    def sqlite_integer(name):
        value = metrics.get(name)
        return min(value, 2**63 - 1) if value is not None else None
    with db:
        db.execute("""
            UPDATE trial SET status=?, charged_tokens=?, charged_cost=?, charged_requests=?, result=?
            WHERE job=? AND attempt=?
        """, (status, sqlite_integer("accounted_tokens"), sqlite_integer("accounted_micro_usd"),
              sqlite_integer("requests"), encode(result), job, attempt))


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
        if time.monotonic() >= deadline:
            raise BudgetExhausted("wall budget exhausted while paused")
        time.sleep(0.25)
        mode = read(path)["desired"]
    if mode == "stop":
        raise TrainingStopped("training stopped at a trial boundary; ledger saved")


def phase(db, args, state, model_file, genomes, split, cases, deadline, max_cost, generation=None):
    if not cases:
        raise ValueError(f"split {split} must contain cases")
    jobs = []
    results = {name: [] for name in genomes}
    # Interleave the paired arms across tasks and repeats.
    for case in cases:
        for repeat in range(args.repeats):
            for name, genome_file in genomes.items():
                job = digest([split, name, case["id"], repeat])
                result = completed(db, job)
                if result is None:
                    jobs.append((job, name, genome_file, case, repeat))
                else:
                    if result["status"] == "provider_budget_violation":
                        raise RuntimeError(f"{split}: recorded provider budget violation")
                    results[name].append(result)
    with ThreadPoolExecutor(max_workers=args.concurrency) as executor:
        while jobs:
            if args.interactive_control:
                write(state / "progress.json", {"phase": split, "generation": generation, "remaining": len(jobs),
                                               "finished": sum(map(len, results.values())), "running": []})
                control(state, deadline)
            pending = []
            for _ in range(min(args.concurrency, len(jobs))):
                job, name, genome_file, case, repeat = jobs[0]
                oracle = case["check"]
                allowance = args.seconds_per_run + 4 + 5 * len(oracle.get("tests", []))
                if time.monotonic() + allowance > deadline:
                    break
                attempt = reserve(db, job, args.tokens_per_run, max_cost or 0, args)
                if attempt is None:
                    break
                jobs.pop(0)
                trace = state / "traces" / f"{job}-{attempt}.jsonl"
                future = executor.submit(run_case, args, state, model_file, genome_file, case, trace, max_cost)
                pending.append((job, name, attempt, repeat, future))
            if not pending:
                raise BudgetExhausted(f"{split} is incomplete; increase the limiting budget and resume in {state}")
            if args.interactive_control:
                write(state / "progress.json", {"phase": split, "generation": generation, "remaining": len(jobs),
                                               "finished": sum(map(len, results.values())),
                                               "running": [name for _, name, _, _, _ in pending]})
            for job, name, attempt, repeat, future in pending:
                result = future.result()
                result["repeat"] = repeat
                finish(db, job, attempt, result)
                results[name].append(result)
            if any(row["status"] == "provider_budget_violation" or failure_is_external(row)
                   for rows in results.values() for row in rows):
                raise RuntimeError(f"{split}: provider budget violation or infrastructure failure; see trial ledger and traces")
    return {name: sorted(rows, key=lambda row: (row["case"], row["repeat"])) for name, rows in results.items()}


def guide(db, args, state, model_file, genome_file, generation, failures, deadline, max_cost):
    format_hint = (
        'Reply with a JSON object with axes (an array) and optional score (Python source defining '
        'def score(age, successful_tools, edited) with one return expression). The ranking expression '
        'can use small integer constants, arithmetic + - *, and if/else with a > comparison.'
        if args.code_candidates else 'Reply with a JSON array of unique axis names only.'
    )
    case = {"id": f"guide-{generation}",
            "task": f"[case:guidance] Propose experiment axes for the observed failure counts. {format_hint} "
                    f"Choose axes from {encode(HYPOTHESES)}, highest priority first. Observations: {encode(failures)}",
            "check": {"kind": "guidance", "axes": list(HYPOTHESES), "code": args.code_candidates}}
    rows = phase(db, args, state, model_file, {"guide": genome_file}, "guidance",
                 [case], deadline, max_cost, generation)["guide"]
    return (list(dict.fromkeys(axis for row in rows for axis in row["suggestions"])),
            next((row["score_source"] for row in rows if row["score_source"]), None))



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
        "validation": best["validation"], "heldout": {}, "promotion": best["promotion"],
        "lineage": [identity, digest(args.base_value)],
    }
    return {"id": digest(data), **data}


def train(args, state, model, suite):
    max_cost = trial_cost(args, model)
    state.joinpath("traces").mkdir(exist_ok=True)
    state.joinpath("genomes").mkdir(exist_ok=True)
    identity_data = {
        "runtime": runtime_version(), "runtime_hash": runtime_hash(),
        "python": list(sys.version_info[:2]), "environment": args.environment, "model": digest(model), "mode": mode(args),
        "suite": digest(suite), "base": digest(args.base_value), "seed": args.seed, "optimizer": args.optimizer,
        "requests": args.requests, "tokens_per_run": args.tokens_per_run,
        "seconds_per_run": args.seconds_per_run, "repeats": args.repeats,
        "finalists": args.finalists, "candidates": args.candidates, "trace_payloads": args.trace_payloads,
        "search_protocol": SEARCH_PROTOCOL, "probe": digest(args.probe_summary),
        "generations": args.generations, "patience": args.patience, "code_candidates": args.code_candidates,
        "max_promotion_micro_usd": args.max_promotion_micro_usd,
        "max_promotion_wall_ms": args.max_promotion_wall_ms,
    }
    if args.search_overrides:
        identity_data["search_space"] = digest(args.search_overrides)
    if args.candidate_policy != "pareto":
        identity_data["candidate_policy"] = args.candidate_policy
    with open_experiment(state) as db:
        if db.execute("SELECT 1 FROM metadata WHERE key='frontier_identity'").fetchone():
            raise ValueError("state directory belongs to a frontier experiment")
        if setting(db, "identity", identity_data) != identity_data:
            raise ValueError("experiment identity changed; select a new state directory")
        origin = setting(db, "started", time.time())
        deadline = time.monotonic() + (origin + args.budget_seconds - time.time())
        charged_tokens, charged_cost, charged_requests = billed(db)
        if charged_requests > args.budget_requests or charged_tokens > args.budget_tokens or (
            args.budget_micro_usd is not None and charged_cost > args.budget_micro_usd
        ):
            raise BudgetExhausted("configured budget is below already accounted usage")
        with db:
            db.execute("UPDATE trial SET status='interrupted' WHERE status='running'")
        model_file = state / "model.json"
        write(model_file, model)
        write(state / "suite.snapshot.json", suite)
        if args.probe_summary:
            write(state / "probe-report.json", args.probe_summary)
        genomes = {"baseline": args.base_value}
        paths = {}

        def add_genomes(entries):
            for name, genome in entries.items():
                path = state / "genomes" / f"{name}.json"
                write(path, genome)
                validate(path)
                paths[name] = path

        def run_split(split, selected, cases=None, generation=None):
            choices = {name: paths[name] for name in selected}
            return phase(db, args, state, model_file, choices, split,
                         suite.get(split, []) if cases is None else cases, deadline, max_cost, generation)

        add_genomes(genomes)
        probes = (args.probe_summary["cases"] if args.probe_summary else
                  run_split("probe", ["baseline"])["baseline"] if suite.get("probe") else [])
        measurements = run_split("train", ["baseline"])
        training = {name: aggregate(rows) for name, rows in measurements.items()}
        history = []
        incumbent, stale = "baseline", 0
        for generation in range(1, args.generations + 1):
            feedback = {name: search_feedback(rows) for name, rows in measurements.items()}
            for kind, count in search_feedback(probes).items():
                feedback["baseline"][kind] = feedback["baseline"].get(kind, 0) + count
            seed = args.seed + generation - 1
            before = setting(db, f"budget_before_{generation}", list(billed(db)))
            if args.optimizer == "random":
                candidates = random_search(args.base_value, args.candidates * generation, seed,
                                           args.search_axes)
                records = [{"name": genome["name"], "genome": genome, "parents": ["baseline"],
                            "change": {"axis": "random"}, "hypothesis": "Random baseline draw.",
                            "parent_failures": feedback["baseline"]}
                           for genome in candidates if genome["name"] not in genomes][:args.candidates]
            else:
                guidance, source = (guide(db, args, state, model_file, paths[incumbent], generation, feedback[incumbent],
                                          deadline, max_cost) if args.optimizer == "llm-guided" else ([], None))
                records = adaptive_batch(args.optimizer, genomes, training, feedback, history,
                                         args.candidates, seed, args.search_axes, guidance)
                if source:
                    try:
                        candidate, vectors = strategy_genome(genomes[incumbent], source)
                    except (ValueError, SyntaxError):
                        candidate = None
                    if candidate and genome_id(candidate) not in {
                        genome_id(genome) for genome in [*genomes.values(), *(row["genome"] for row in records)]
                    }:
                        plan_path = state / "strategies" / f"{candidate['name']}.json"
                        write(plan_path, {"levels": [{"requests": args.requests, "tokens_per_run": args.tokens_per_run,
                                                      "seconds_per_run": args.seconds_per_run}],
                                          "genomes": {"ranked": candidate, "control": genomes[incumbent]}})
                        records.insert(0, {"name": candidate["name"], "genome": candidate, "parents": [incumbent],
                                           "parent_failures": feedback[incumbent], "change": {
                                               "axis": "ranked_code", "source": source, "sandbox_scores": vectors,
                                               "ablation_plan": str(plan_path.relative_to(state))},
                                           "hypothesis": "Evaluate a generated history ranking function."})
                        records = records[:args.candidates]
            plan = {"generation": generation, "seed": seed, "candidates": records}
            if setting(db, f"plan_{generation}", plan) != plan:
                raise RuntimeError("recorded generation differs")
            if not records:
                break
            generated = {record["name"]: record["genome"] for record in records}
            genomes.update(generated)
            add_genomes(generated)
            survivors = list(generated)
            retired = {}
            if args.optimizer == "halving":
                cases = list(suite["train"])
                size = 1
                while size < len(cases) and len(survivors) > 1:
                    partial = run_split("train", survivors, cases[:size], generation)
                    ranks = sorted(survivors, key=lambda name: (*objectives(aggregate(partial[name])), name))
                    survivors = ranks[: (len(ranks) + 1) // 2]
                    retired.update({name: aggregate(partial[name]) for name in ranks if name not in survivors})
                    size *= 2
            measurements.update(run_split("train", survivors, generation=generation))
            training.update({name: aggregate(measurements[name]) for name in survivors})
            for record in records:
                name = record["name"]
                record["full_evaluation"] = name in survivors
                if name in survivors:
                    parent = training[record["parents"][0]]
                    record["result"] = training[name]
                    record["success_delta"] = training[name]["success_rate"] - parent["success_rate"]
                else:
                    record["result"] = retired[name]
            previous = incumbent
            incumbent = min(training, key=lambda name: (*objectives(training[name]), name != "baseline", name))
            stale = 0 if incumbent != previous else stale + 1
            after = billed(db)
            summary = {"generation": generation, "seed": seed, "incumbent": incumbent,
                       "success_delta": training[incumbent]["success_rate"] - training[previous]["success_rate"],
                       "candidates": records, "cost": dict(zip(
                           ("accounted_tokens", "accounted_micro_usd", "accounted_requests"),
                           (end - start for start, end in zip(before, after))))}
            history.append(setting(db, f"generation_{generation}", summary))
            write(state / "generations.json", history)
            if stale >= args.patience:
                break

        pareto = frontier(training)
        pool = pareto if args.candidate_policy == "pareto" else list(training)
        finalists = sorted((name for name in pool if name != "baseline"),
                           key=lambda name: (*objectives(training[name]), name))[:args.finalists]
        if not finalists:
            finalists = sorted((name for name in training if name != "baseline"),
                               key=lambda name: (*objectives(training[name]), name))[:args.finalists]
        validation_rows = run_split("validation", ["baseline", *finalists])
        validation = {name: aggregate(rows) for name, rows in validation_rows.items()}
        winner = min(validation, key=lambda name: (*objectives(validation[name]), name != "baseline", name))
        if setting(db, "frozen_winner", winner) != winner:
            raise RuntimeError("recorded selection differs")
        model_fingerprint = fingerprint(model, mode(args), identity_data, probes, measurements)
        write(state / "fingerprint.json", model_fingerprint)
        promotion_rows = (run_split("promotion", ["baseline", winner])
                          if winner != "baseline" and suite.get("promotion") else {})
        promotion = {name: aggregate(rows) for name, rows in promotion_rows.items()}
        decision = ({"decision": "inconclusive", "reason": "baseline_selected"} if winner == "baseline" else
                    assess(promotion_rows.get("baseline"), promotion_rows.get(winner),
                           max_cost=args.max_promotion_micro_usd, max_latency=args.max_promotion_wall_ms,
                           expected_versions=model_fingerprint["server_versions"]))
        decision.update(candidate_genome=digest(genomes[winner]), baseline_genome=digest(genomes["baseline"]),
                        suite_hash=digest(suite))
        if args.deterministic_test and decision["decision"] == "approved":
            decision.update(decision="inconclusive", reason="deterministic_test")
        charged_tokens, charged_cost, charged_requests = billed(db)
        schedule = {
            "created_at": datetime.fromtimestamp(origin, timezone.utc).isoformat(),
            "budget": {"limit_tokens": args.budget_tokens, "limit_micro_usd": args.budget_micro_usd,
                       "limit_seconds": args.budget_seconds, "concurrency": args.concurrency,
                       "limit_requests": args.budget_requests, "accounted_requests": charged_requests,
                       "accounted_tokens": charged_tokens,
                       "accounted_micro_usd": charged_cost if max_cost is not None else None},
        }
        baseline = {"train": training["baseline"], "validation": validation["baseline"], "heldout": {},
                    "promotion": promotion.get("baseline", {})}
        best = {"validation": validation[winner], "promotion": decision}
        profile = model_profile(args, model, genomes[winner], suite, best, baseline, schedule, digest(identity_data))
        file = state / "profile.json"
        write(file, profile)
        validate(file, profile=True)
        report = {"environment": args.environment, "mode": mode(args), "suite_hash": digest(suite), "train": training, "pareto": pareto,
                  "validation": validation, "selected": winner, "promotion": promotion,
                  "promotion_decision": decision, "generations": history, "fingerprint": model_fingerprint,
                  "profile": str(file), "budget": schedule["budget"]}
        write(state / "report.json", report)
        return report
