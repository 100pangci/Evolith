# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
# SPDX-License-Identifier: MPL-2.0

"""Reproducible search spaces and multi-objective selection."""
from copy import deepcopy
import itertools
import math
import random

from common import digest


DEFAULT_AXES = {
    "context": [["full@1", None], ["window@1", 1], ["window@1", 3], ["window@1", 6]],
    "dispatch": ["ordered@1", "read_parallel@1"],
    "temperature": [0.0, 0.1, 0.3],
    "recovery": ["retry", "stop"],
    "guidance": [False, True],
    "verify": [False, True],
}


def search_axes(overrides):
    if not isinstance(overrides, dict) or set(overrides) - DEFAULT_AXES.keys():
        raise ValueError("unknown search-space axis")
    axes = {**DEFAULT_AXES, **overrides}

    def context(value):
        return isinstance(value, list) and len(value) == 2 and (
            value == ["full@1", None] or
            value[0] == "window@1" and type(value[1]) is int and 0 <= value[1] <= 128
        )

    valid = {
        "context": context,
        "dispatch": lambda value: value in DEFAULT_AXES["dispatch"],
        "temperature": lambda value: type(value) in {int, float} and math.isfinite(value) and 0 <= value <= 2,
        "recovery": lambda value: value in DEFAULT_AXES["recovery"],
        "guidance": lambda value: type(value) is bool,
        "verify": lambda value: type(value) is bool,
    }
    for name, choices in axes.items():
        if not isinstance(choices, list) or not choices or len(choices) > 32 or not all(map(valid[name], choices)):
            raise ValueError(f"invalid search-space choices for {name}")
    if math.prod(map(len, axes.values())) > 20_000:
        raise ValueError("search space exceeds 20,000 combinations")
    return axes


def random_search(base, count, seed, baseline, probe=None, axes=None):
    metrics = dict(baseline["metrics"])
    if probe:
        for key in ("failed_tools", "api_failures"):
            metrics[key] = metrics.get(key, 0) + probe["metrics"].get(key, 0)
    has_failures = metrics.get("failed_tools", 0) + metrics.get("api_failures", 0) > 0
    early_finishes = baseline["early_finishes"] > 0
    space = itertools.product(*(axes or DEFAULT_AXES).values())
    rng = random.Random(seed)
    seen = {digest({key: value for key, value in base.items() if key != "name"})}
    scored = []
    for (context, keep), dispatch, temperature, recovery, guidance, verify in space:
        genome = deepcopy(base)
        stage = genome["stages"][genome["entry"]]
        stage["context"] = {"module": context}
        if keep is not None:
            stage["context"]["keep"] = keep
        stage["dispatch"] = dispatch
        if guidance:
            stage["instruction"] = "Read the relevant code before editing. Check the behavior after applying the change."
        if recovery == "stop":
            # Keep the error-recovery node reachable via API failures while
            # changing the control flow for a failed tool batch.
            if stage["edges"]["api_failed"] != stage["edges"]["tools_failed"]:
                continue
            stage["edges"]["tools_failed"] = "$fail"
        if metrics.get("repeated_batches", 0) and recovery == "retry":
            stage["loop_guard"] = {"module":"consecutive_calls@1","threshold":2}
        if verify:
            if stage["edges"]["answer"] != "$finish" or "verify" in genome["stages"] or len(genome["stages"]) == 32:
                continue
            stage["edges"]["answer"] = "verify"
            genome["stages"]["verify"] = {
                "context": {"module":"window@1","keep":4},
                "dispatch": dispatch,
                "instruction": "Review the proposed answer and the workspace evidence. Verify it and correct any remaining problem.",
                "edges": {"tools_ok":"verify","tools_failed":"verify","answer":"$finish","api_failed":"$fail"},
            }
        genome["temperature"] = temperature
        identity = digest({key: value for key, value in genome.items() if key != "name"})
        if identity in seen:
            continue
        seen.add(identity)
        genome["name"] = f"g_{identity[:16]}"
        weight = 1.0 + (has_failures and recovery == "retry") + (early_finishes and verify)
        scored.append((rng.random() ** (1 / weight), genome["name"], genome))
    for _, _, genome in sorted(scored, reverse=True)[:count]:
        yield genome


SEARCH_PROTOCOL = 1

OPTIMIZERS = {"random": random_search}


def objectives(result):
    metrics = result["metrics"]
    return (-result["success_rate"], metrics.get("accounted_tokens", 0), metrics.get("elapsed_ms", result["wall_ms"]))


def frontier(results):
    scores = {name: objectives(result) for name, result in results.items()}
    return [
        name for name, own in scores.items()
        if not any(all(a <= b for a, b in zip(other, own))
                   and any(a < b for a, b in zip(other, own))
                   for other in scores.values())
    ]
