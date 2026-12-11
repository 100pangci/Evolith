# SPDX-License-Identifier: MPL-2.0
"""Paired promotion evidence. Search never sees this split's scores."""
from collections import defaultdict
from fractions import Fraction
from math import comb


def assess(baseline, candidate, *, max_cost=None, max_latency=None, expected_versions=()):
    if not baseline or not candidate:
        return {"decision": "inconclusive", "reason": "missing_promotion_pairs"}
    left = {(row["case"], row["repeat"]): row for row in baseline}
    right = {(row["case"], row["repeat"]): row for row in candidate}
    if left.keys() != right.keys() or len(left) != len(baseline) or len(right) != len(candidate):
        raise ValueError("unmatched promotion trials")
    projects, families = defaultdict(list), defaultdict(list)
    tasks = defaultdict(list)
    for pair, before in left.items():
        after = right[pair]
        if not after["architecture_ok"] or after["regressions_passed"] < before["regressions_passed"]:
            return {"decision": "rejected", "reason": "architecture_or_regression"}
        if before["metrics"].get("api_failures") or after["metrics"].get("api_failures"):
            return {"decision": "inconclusive", "reason": "provider_errors"}
        tasks[pair[0]].append(int(after["success"]) - int(before["success"]))
    for (case, repeat), row in left.items():
        if repeat == 0:
            delta = Fraction(sum(tasks[case]), len(tasks[case]))
            projects[row["project"]].append(delta)
            families[row["family"]].append(delta)
    versions = {tuple(version) for row in [*baseline, *candidate]
                for version in row.get("observation", {}).get("versions", [])}
    project_deltas = {name: sum(values) / len(values) for name, values in projects.items()}
    family_deltas = {name: sum(values) / len(values) for name, values in families.items()}
    wins = sum(delta > 0 for delta in project_deltas.values())
    losses = sum(delta < 0 for delta in project_deltas.values())
    p_value = sum(comb(wins + losses, index) for index in range(wins, wins + losses + 1)) / 2**(wins + losses)
    cost = sum(row["metrics"].get("accounted_micro_usd", 0) for row in candidate)
    latency = max(row["wall_ms"] for row in candidate)
    reasons = {
        "architecture_or_regression": False,
        "task_family_regression": any(delta < 0 for delta in family_deltas.values()),
        "cost_limit": max_cost is not None and cost > max_cost,
        "latency_limit": max_latency is not None and latency > max_latency,
    }
    rejection = next((name for name, failed in reasons.items() if failed), None)
    if rejection:
        decision, reason = "rejected", rejection
    elif len(versions | set(map(tuple, expected_versions))) > 1:
        decision, reason = "inconclusive", "model_version_changed"
    elif not versions:
        decision, reason = "inconclusive", "model_version_unobserved"
    elif len(candidate) == len(tasks) or p_value > .05 or sum(project_deltas.values()) <= 0:
        decision, reason = "inconclusive", "insufficient_repeated_project_evidence"
    else:
        decision, reason = "approved", "paired_project_improvement"
    return {"decision": decision, "reason": reason, "pairs": len(left), "projects": len(projects),
            "project_deltas": {key: float(value) for key, value in project_deltas.items()},
            "family_deltas": {key: float(value) for key, value in family_deltas.items()},
            "project_sign_p": p_value, "project_wins": wins, "project_losses": losses,
            "candidate_accounted_micro_usd": cost, "candidate_max_wall_ms": latency,
            "server_versions": sorted(versions)}
