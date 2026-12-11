# SPDX-License-Identifier: MPL-2.0
"""Observations derived from the runtime journal and the trusted oracle."""
from collections import Counter
import json


def observe(trace, verdict):
    failures = Counter()
    versions = set()
    tool_batches = Counter()
    events = Counter()
    seen_reads = set()
    omitted = changes = 0
    metrics = verdict["metrics"]
    for line in trace.read_text(encoding="utf-8").splitlines():
        event = json.loads(line)
        kind, data = event["event"], event["data"]
        events[kind] += 1
        if kind == "model_request":
            omitted += data.get("omitted_messages", 0)
        elif kind == "workspace" and (data["changed"] or data["removed"]):
            changes += 1
            seen_reads.clear()
        elif kind == "model_response":
            if data.get("server_model") or data.get("fingerprint"):
                versions.add((data.get("server_model") or "", data.get("fingerprint") or ""))
        elif kind == "model_error":
            failures[data.get("kind", "provider_error")] += 1
        elif kind == "tool":
            tool_batches[events["model_response"]] += 1
            if data.get("read_fingerprint") and data["ok"]:
                identity = (data["name"], data["read_fingerprint"])
                if identity in seen_reads:
                    failures["repeated_read"] += 1
                seen_reads.add(identity)
            if not data["ok"] and not data["suppressed"]:
                failures[data.get("failure") or "tool_failed"] += 1
    if metrics.get("repeated_batches"):
        failures["repeated_batch"] = metrics["repeated_batches"]
    if not verdict["success"]:
        if verdict["status"] == "finished":
            failures["finished_without_acceptance"] += 1
        if verdict["status"] == "budget_exhausted":
            failures["resource_exhausted"] += 1
        if omitted:
            failures["pruned_context_before_failure"] += 1
        if not changes and metrics.get("tools") and verdict.get("check_kind") in {"python_function", "sandbox_script"}:
            failures["no_workspace_progress"] += 1
        if not verdict["architecture_ok"]:
            failures["workspace_constraint"] += 1
        if verdict["checks_total"] > verdict["checks_passed"]:
            failures["acceptance_failed"] += 1
        if metrics.get("failed_tools") and not metrics.get("recovery_successes"):
            failures["unrecovered_tool_error"] += 1
    return {"failures": dict(failures), "versions": sorted(versions),
            "multi_tool_responses": sum(count > 1 for count in tool_batches.values()),
            "omitted_messages": omitted, "workspace_changes": changes}


def search_feedback(rows):
    failures = Counter()
    for row in rows:
        observed = row.get("observation", {}).get("failures", {})
        if not observed.get("provider_error"):
            failures.update(observed)
    return dict(failures)


def fingerprint(model, mode, conditions, probes, measurements):
    from evaluation import aggregate

    def summarize(rows):
        if not rows:
            return {}
        summary = aggregate(rows)
        summary["failures"] = search_feedback(rows)
        summary["multi_tool_responses"] = sum(
            row.get("observation", {}).get("multi_tool_responses", 0) for row in rows
        )
        return summary

    versions = sorted({tuple(version) for rows in [probes, *measurements.values()]
                       for row in rows for version in row.get("observation", {}).get("versions", [])})
    return {"version": 1, "model": model, "mode": mode, "conditions": conditions,
            "server_versions": versions,
            "probes": {case: summarize([row for row in probes if row["case"] == case])
                       for case in sorted({row["case"] for row in probes})},
            "measurements": {name: summarize(rows) for name, rows in measurements.items()}}
