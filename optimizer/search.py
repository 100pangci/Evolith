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


def random_search(base, count, seed, axes):
    space = itertools.product(*(axes[axis] for axis in DEFAULT_AXES))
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
        scored.append((rng.random(), genome["name"], genome))
    for _, _, genome in sorted(scored, reverse=True)[:count]:
        yield genome


SEARCH_PROTOCOL = 2

OPTIMIZERS = ("random", "coordinate", "evolutionary", "halving", "bandit", "llm-guided")

HYPOTHESES = {
    "context": "Change retained tool rounds to balance evidence and noise.",
    "dispatch": "Change read scheduling to measure concurrency and ordering effects.",
    "temperature": "Change sampling variance under the same request budget.",
    "recovery": "Change the transition taken after an unsuccessful tool batch.",
    "guidance": "Measure the effect of explicit execution instructions.",
    "verify": "Measure whether an independent verification turn earns its cost.",
    "loop_guard": "Vary when identical tool batches are suppressed.",
    "tool_order": "Measure sensitivity to exposed tool ordering.",
    "tool_limit": "Bound read and search result sizes.",
    "output_budget": "Vary the maximum output budget per request.",
    "evidence": "Retain recent successful tool evidence alongside the current working window.",
    "first_tools": "Measure whether a smaller initial tool menu reduces premature edits.",
    "instruction_position": "Measure sensitivity to when and where stage guidance appears.",
    "repeat_recovery": "Route suppressed repeat batches into the evaluated recovery stage.",
    "low_budget": "Switch to bounded verification when few requests remain.",
}

VERIFY_INSTRUCTION = "Review the proposed answer and the workspace evidence. Verify it and correct any remaining problem."


def genome_id(genome):
    return digest({key: value for key, value in genome.items() if key != "name"})


def edit(genome, axis, choice):
    stage = genome["stages"][genome["entry"]]
    if axis == "context":
        module, keep = choice
        stage["context"] = {"module": module}
        if keep is not None:
            stage["context"]["keep"] = keep
    elif axis == "dispatch":
        stage[axis] = choice
    elif axis == "temperature":
        genome[axis] = choice
    elif axis == "recovery":
        if choice == "stop":
            stage["edges"]["tools_failed"] = "$fail"
        elif stage["edges"]["api_failed"] in genome["stages"]:
            stage["edges"]["tools_failed"] = stage["edges"]["api_failed"]
    elif axis == "guidance":
        stage["instruction"] = (
            "Read the relevant code before editing. Check the behavior after applying the change." if choice else ""
        )
    elif axis == "verify":
        if choice and stage["edges"]["answer"] == "$finish" and "verify" not in genome["stages"] and len(genome["stages"]) < 32:
            stage["edges"]["answer"] = "verify"
            genome["stages"]["verify"] = {
                "context": {"module": "window@1", "keep": 4}, "dispatch": stage["dispatch"],
                "instruction": VERIFY_INSTRUCTION,
                "edges": {"tools_ok": "verify", "tools_failed": "verify", "answer": "$finish", "api_failed": "$fail"},
            }
        elif not choice and stage["edges"]["answer"] == "verify" and (
            genome["stages"].get("verify", {}).get("instruction") == VERIFY_INSTRUCTION
        ):
            stage["edges"]["answer"] = "$finish"
            if stage.get("low_budget", {}).get("target") == "verify":
                stage.pop("low_budget")
    elif axis == "loop_guard":
        if choice:
            stage[axis] = {"module": "consecutive_calls@1", "threshold": choice}
        else:
            stage.pop(axis, None)
            stage.pop("on_repeat", None)
    elif axis == "tool_order":
        order = ["read", "search", "edit", "command"]
        genome["tools"].sort(key=lambda tool: order.index(tool["kind"]), reverse=choice == "reverse")
    elif axis == "tool_limit":
        for tool in genome["tools"]:
            if tool["kind"] in {"read", "search"}:
                if choice:
                    tool["result_limit"] = choice
                else:
                    tool.pop("result_limit", None)
    elif axis == "output_budget":
        genome["max_output_tokens"] = choice
        for node in genome["stages"].values():
            if node.get("max_output_tokens", 0) > choice:
                node["max_output_tokens"] = choice
    elif axis == "evidence":
        stage["context"] = ({"module": "evidence@1", "keep": 3, "evidence": choice}
                            if choice else {"module": "full@1"})
    elif axis == "first_tools":
        kinds = [tool["kind"] for tool in genome["tools"] if tool["kind"] in {"read", "search"}]
        if choice and kinds:
            stage["first_expose"] = kinds
        else:
            stage.pop("first_expose", None)
    elif axis == "instruction_position":
        if stage["instruction"]:
            stage[axis] = choice
    elif axis == "repeat_recovery":
        target = stage["edges"]["api_failed"]
        if choice and target in genome["stages"] and target != genome["entry"]:
            stage["loop_guard"] = {"module": "consecutive_calls@1", "threshold": 2}
            stage["on_repeat"] = target
        else:
            stage.pop("on_repeat", None)
    elif axis == "low_budget":
        if choice and "verify" in genome["stages"] and stage["edges"]["answer"] == "verify":
            stage["low_budget"] = {"requests_left": choice, "target": "verify"}
        elif not choice:
            stage.pop("low_budget", None)
    return prune(genome)


def prune(genome):
    stages = genome["stages"]
    reachable = set()
    pending = [genome["entry"]]
    while pending:
        current = pending.pop()
        if current in stages and current not in reachable:
            reachable.add(current)
            pending.extend(stages[current]["edges"].values())
            if target := stages[current].get("on_repeat"):
                pending.append(target)
            if fallback := stages[current].get("low_budget"):
                pending.append(fallback["target"])
    genome["stages"] = {name: stage for name, stage in stages.items() if name in reachable}
    return genome


def mutation_options(axes, base):
    return {**axes, "loop_guard": [0, 2, 4], "tool_order": ["default", "reverse"],
            "tool_limit": [0, 30, 80], "evidence": [0, 2, 4], "first_tools": [False, True],
            "instruction_position": ["system", "first_system", "task"], "repeat_recovery": [False, True], "low_budget": [0, 1, 2],
            "output_budget": sorted({base["max_output_tokens"], max(1, base["max_output_tokens"] // 2),
                                     min(65_536, base["max_output_tokens"] * 2)})}


def adaptive_batch(method, genomes, summaries, failures, history, count, seed, axes, guidance=()):
    rng = random.Random(seed)
    ranks = sorted(summaries, key=lambda name: (*objectives(summaries[name]), name != "baseline", name))
    parent = ranks[0]
    seen = {genome_id(genome) for genome in genomes.values()}
    observed = failures[parent]
    options = mutation_options(axes, genomes["baseline"])
    priorities = {
        "verify": observed.get("finished_without_acceptance", 0),
        "recovery": observed.get("unrecovered_tool_error", 0),
        "loop_guard": observed.get("repeated_batch", 0) + observed.get("repeated_read", 0),
        "repeat_recovery": observed.get("repeated_batch", 0),
        "evidence": observed.get("pruned_context_before_failure", 0),
        "first_tools": observed.get("edit_failed", 0),
        "guidance": observed.get("workspace_constraint", 0) + observed.get("tool_failed", 0)
                    + observed.get("no_workspace_progress", 0),
        "context": observed.get("resource_exhausted", 0),
        "output_budget": observed.get("resource_exhausted", 0) + observed.get("output_limit", 0),
        "low_budget": observed.get("resource_exhausted", 0),
        "tool_order": observed.get("tool_selection", 0),
    }
    rewards = {axis: [] for axis in options}
    for record in history:
        for item in record["candidates"]:
            axis = item["change"].get("axis")
            if axis in rewards and "success_delta" in item and item.get("full_evaluation"):
                rewards[axis].append(item["success_delta"])

    def order(axis):
        priority = float(priorities.get(axis, 0) > 0)
        if method == "bandit":
            samples = rewards[axis]
            priority += (sum(samples) / len(samples) + math.sqrt(2 * math.log(len(history) + 2) / len(samples))
                         if samples else 4)
        if axis in guidance:
            priority += 4 + 1 / (guidance.index(axis) + 1)
        return priority, rng.random()

    mutations = sorted(options, key=order, reverse=True)
    records = []

    def add(genome, parents, change, hypothesis):
        identity = genome_id(genome)
        if identity in seen:
            return
        seen.add(identity)
        genome["name"] = f"g_{identity[:16]}"
        records.append({"name": genome["name"], "parents": parents, "change": change,
                        "hypothesis": hypothesis, "parent_failures": failures[parents[0]], "genome": genome})

    # Exchange independent genome substructures between evaluated elites and prune
    # only when editing graph edges. The stage graph always comes from one parent.
    if method == "evolutionary" and len(ranks) > 1:
        for donor in ranks[1:4]:
            crossed = deepcopy(genomes[parent])
            for field in ("tools", "temperature"):
                crossed[field] = deepcopy(genomes[donor][field])
            if {tool["kind"] for tool in crossed["tools"]} != {tool["kind"] for tool in genomes[parent]["tools"]}:
                crossed["tools"] = deepcopy(genomes[parent]["tools"])
            add(crossed, [parent, donor], {"axis": "crossover", "fields": ["tools", "temperature"]},
                "Combine the elite strategy graph with another elite's tool and sampling settings.")
            if len(records) >= max(1, count // 3):
                break

    choices_by_axis = {axis: rng.sample(values, len(values)) for axis, values in options.items()}

    def changes(source, axis):
        identity = genome_id(genomes[source])
        for choice in choices_by_axis[axis]:
            candidate = edit(deepcopy(genomes[source]), axis, choice)
            if genome_id(candidate) != identity:
                yield choice, candidate

    for source in ranks:
        coordinates = itertools.zip_longest(*(changes(source, axis) for axis in mutations))
        for choices in coordinates:
            for axis, mutation in zip(mutations, choices):
                if mutation is None:
                    continue
                choice, candidate = mutation
                add(candidate, [source], {"axis": axis, "value": choice}, HYPOTHESES[axis])
                if len(records) >= count:
                    return records[:count]
    return records[:count]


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
