#!/usr/bin/env python3
"""blbench read side: aggregate a run directory into report.json + report.md.

Only generic metrics are aggregated (success rates, latency percentiles,
sample counts, time ranges, error classes). No business verdicts are produced
here — deeper analysis and degradation detection are done by AI reading this
report and the daily series (design 3.6, "verdict and report contract").

Usage: python3 report/run.py <run_dir> [--out report.json]
Deps: Python standard library only (run_config.json is written by blbench, so
no YAML library is needed).
"""

import argparse
import json
import math
import sys
from datetime import datetime, timezone
from pathlib import Path

P95_MIN_SAMPLES = 20
P99_MIN_SAMPLES = 100
REPORT_SCHEMA = "blbench-report/1"


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds")


def read_jsonl(path: Path):
    """Read JSONL line by line; count bad lines instead of failing (data
    integrity first, strictness second)."""
    rows, bad = [], 0
    if not path.exists():
        return rows, bad
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            rows.append(json.loads(line))
        except json.JSONDecodeError:
            bad += 1
    return rows, bad


def ms_to_iso(ms):
    if ms is None:
        return "-"
    from datetime import datetime, timezone
    return datetime.fromtimestamp(ms / 1000, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def percentile(values, p):
    """Nearest-rank percentile; None for an empty list."""
    if not values:
        return None
    vals = sorted(values)
    k = max(1, math.ceil(p / 100 * len(vals)))
    return vals[k - 1]


def latency_stats(latencies_ms):
    n = len(latencies_ms)
    return {
        "samples": n,
        "p50_ms": percentile(latencies_ms, 50),
        "p95_ms": percentile(latencies_ms, 95),
        "p99_ms": percentile(latencies_ms, 99),
        "p95_sample_ok": n >= P95_MIN_SAMPLES,
        "p99_sample_ok": n >= P99_MIN_SAMPLES,
    }


def aggregate_suite(events, suite_rows_by_name, meta):
    """Generic-metric aggregation for one suite."""
    name = meta["name"]
    ops = {}  # key: (phase_label, op) → dict
    error_kinds = {}
    timestamps = []
    for e in events:
        timestamps.append(e.get("ts_ms"))
        phase = e.get("phase")
        phase_label = str(phase) if phase is not None else "suite"
        key = (phase_label, e.get("op", "unknown"))
        slot = ops.setdefault(
            key,
            {"count": 0, "ok": 0, "failed": 0, "latencies": [], "error_kinds": {}},
        )
        slot["count"] += 1
        if e.get("ok") is True:
            slot["ok"] += 1
            lat = e.get("latency_ms")
            if isinstance(lat, (int, float)) and lat >= 0:
                slot["latencies"].append(lat)
        else:
            slot["failed"] += 1
        kind = e.get("error_kind")
        if kind:
            error_kinds[kind] = error_kinds.get(kind, 0) + 1
            slot["error_kinds"][kind] = slot["error_kinds"].get(kind, 0) + 1

    suite_details = []
    for e in events:
        if e.get("phase") is None and e.get("detail"):
            suite_details.append({"op": e.get("op"), "detail": e["detail"]})

    ops_out = []
    for (phase_label, op) in sorted(ops.keys(), key=lambda k: (k[0] != "suite", k[0], k[1])):
        slot = ops[(phase_label, op)]
        stats = latency_stats(slot["latencies"])
        ops_out.append(
            {
                "phase": phase_label,
                "op": op,
                "count": slot["count"],
                "ok": slot["ok"],
                "failed": slot["failed"],
                "success_rate": round(slot["ok"] / slot["count"], 6) if slot["count"] else None,
                "latency_ms": stats,
            }
        )

    execution = suite_rows_by_name.get(name)
    ts_vals = [t for t in timestamps if isinstance(t, (int, float))]

    return {
        "name": name,
        "introduction": meta.get("introduction", ""),
        "enabled": meta.get("enabled", True),
        "execution": (
            {
                "ok": execution.get("ok"),
                "error": execution.get("error"),
                "started_at": execution.get("started_at"),
                "ended_at": execution.get("ended_at"),
            }
            if execution
            else {"ok": None, "error": "no suites.jsonl row", "started_at": None, "ended_at": None}
        ),
        "time_range": {
            "start_ts_ms": min(ts_vals) if ts_vals else None,
            "end_ts_ms": max(ts_vals) if ts_vals else None,
            "start": utc_now() if not ts_vals else datetime.fromtimestamp(min(ts_vals) / 1000, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z",
            "end": utc_now() if not ts_vals else datetime.fromtimestamp(max(ts_vals) / 1000, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z",
        },
        "phases": meta.get("_phase_rows", []),
        "ops": ops_out,
        "error_kinds": dict(sorted(error_kinds.items())),
        "events_total": len(events),
        "suite_events": suite_details,
    }


def build_report(run_dir: Path):
    cfg_path = run_dir / "run_config.json"
    if not cfg_path.exists():
        sys.exit(f"run dir is missing run_config.json (not produced by blbench?): {run_dir}")
    cfg = json.loads(cfg_path.read_text(encoding="utf-8"))

    events, events_bad = read_jsonl(run_dir / "events.jsonl")
    phase_rows, phases_bad = read_jsonl(run_dir / "phases.jsonl")
    suite_rows, suites_bad = read_jsonl(run_dir / "suites.jsonl")
    integrity = {
        "bad_lines": {"events": events_bad, "phases": phases_bad, "suites": suites_bad}
    }

    suite_rows_by_name = {r.get("suite"): r for r in suite_rows}
    phase_rows_by_suite = {}
    for r in phase_rows:
        phase_rows_by_suite.setdefault(r.get("suite"), []).append(r)

    order = [s.get("name") for s in cfg.get("suites", [])]
    seen = set()
    metas = []
    for name in order:
        if name in seen:
            continue
        seen.add(name)
        entry = next(s for s in cfg["suites"] if s.get("name") == name)
        entry = dict(entry)
        entry["_phase_rows"] = sorted(
            phase_rows_by_suite.get(name, []),
            key=lambda r: r.get("phase", 0),
        )
        metas.append(entry)
    # Suites with events but absent from the current config (old run dirs can
    # still be reported).
    extra = [s for s in {e.get("suite") for e in events} if s and s not in seen]
    for name in sorted(extra):
        metas.append({"name": name, "introduction": "(not in current config)", "enabled": None,
                      "_phase_rows": phase_rows_by_suite.get(name, [])})

    suites_out = [
        aggregate_suite([e for e in events if e.get("suite") == m["name"]], suite_rows_by_name, m)
        for m in metas
    ]

    failed = [s for s in suite_rows if s.get("ok") is not True]
    return {
        "schema": REPORT_SCHEMA,
        "generated_at": utc_now(),
        "run_dir": str(run_dir),
        "run": {
            "name": cfg.get("run", {}).get("name"),
            "platform_url": cfg.get("run", {}).get("platform", {}).get("url"),
        },
        "execution": {
            "suites_ran": len(suite_rows),
            "suites_failed": len(failed),
            "ok": len(failed) == 0 and len(suite_rows) > 0,
            "failed_suites": [r.get("suite") for r in failed],
        },
        "data_integrity": integrity,
        "suites": suites_out,
        "note": (
            "This report carries generic metrics only (success rates / latency / time "
            "windows / error classes) and no business verdict; deeper analysis and "
            "degradation detection are done by AI reading this report and the daily series."
        ),
    }


def fmt_ms(v):
    return "-" if v is None else f"{v:.0f}"


def render_markdown(report) -> str:
    lines = []
    ex = report["execution"]
    lines.append(f"# blbench run report: {report['run']['name']}")
    lines.append("")
    lines.append(f"- run dir: `{report['run_dir']}`")
    lines.append(f"- generated at: {report['generated_at']} (UTC)")
    lines.append(f"- platform: {report['run']['platform_url']}")
    lines.append(
        f"- execution result: {ex['suites_ran']} suite(s), "
        f"{'all completed' if ex['ok'] else 'execution failed: ' + ', '.join(ex['failed_suites'])}"
    )
    bad = report["data_integrity"]["bad_lines"]
    if any(bad.values()):
        lines.append(f"- warning: ledger has bad lines {bad} (skipped, not counted)")
    lines.append("")

    for s in report["suites"]:
        status = ("not executed" if s["execution"]["ok"] is None
                  else ("ok" if s["execution"]["ok"] else "failed"))
        lines.append(f"## {s['name']} ({status})")
        lines.append("")
        if s["introduction"]:
            lines.append(f"> {s['introduction']}")
            lines.append("")
        if s["execution"]["error"]:
            lines.append(f"- execution error: {s['execution']['error']}")
        tr = s["time_range"]
        if tr["start_ts_ms"] is not None:
            lines.append(f"- event time window: {ms_to_iso(tr['start_ts_ms'])} ~ {ms_to_iso(tr['end_ts_ms'])} (UTC)")
        lines.append(
            f"- total events: {s['events_total']}; error classes: {s['error_kinds'] or 'none'}"
        )
        lines.append("")

        if s["phases"]:
            lines.append("### Load phases")
            lines.append("")
            lines.append("| phase | issued | window | params |")
            lines.append("|---|---|---|---|")
            for p in s["phases"]:
                params = json.dumps(p.get("params", {}), ensure_ascii=False)
                lines.append(
                    f"| {p.get('phase')} | {p.get('issued')} "
                    f"| {p.get('started_at')} ~ {p.get('ended_at')} | `{params}` |"
                )
            lines.append("")

        if s["ops"]:
            lines.append(
                "### Operation stats (latency in ms; percentiles below the sample floors are flagged)"
            )
            lines.append("")
            lines.append("| phase | op | ok/failed | success rate | p50 | p95 | p99 | samples |")
            lines.append("|---|---|---|---|---|---|---|---|")
            for o in s["ops"]:
                lat = o["latency_ms"]
                p95 = fmt_ms(lat["p95_ms"])
                p99 = fmt_ms(lat["p99_ms"])
                if not lat["p95_sample_ok"]:
                    p95 += f" (samples<{P95_MIN_SAMPLES})"
                if not lat["p99_sample_ok"]:
                    p99 += f" (samples<{P99_MIN_SAMPLES})"
                lines.append(
                    f"| {o['phase']} | {o['op']} | {o['ok']}/{o['failed']} "
                    f"| {o['success_rate'] if o['success_rate'] is not None else '-'} "
                    f"| {fmt_ms(lat['p50_ms'])} | {p95} | {p99} | {lat['samples']} |"
                )
            lines.append("")

    lines.append("---")
    lines.append(
        "> Generic metrics only; no business verdict. Deeper analysis and degradation "
        "detection are done by AI reading this report and the daily series."
    )
    return "\n".join(lines) + "\n"


def render_summary(report) -> str:
    """Text-template summary: what ran, what passed, what needs eyes."""
    ex = report["execution"]
    L = []
    L.append(f"=== blbench {report['run']['name']} summary ===")
    if ex["ok"]:
        L.append(f"  result: all {ex['suites_ran']} suites completed")
    else:
        L.append(f"  result: FAILED suites: " + ", ".join(ex["failed_suites"]))

    for s in report["suites"]:
        st = ("not executed" if s["execution"]["ok"] is None
              else ("ok" if s["execution"]["ok"] else "FAILED"))
        L.append(f"  [{st}] {s['name']}")
        tr = s.get("time_range", {})
        if tr.get("start_ts_ms") is not None:
            L.append(f"    time window: {ms_to_iso(tr['start_ts_ms'])} ~ {ms_to_iso(tr['end_ts_ms'])} (UTC)")
        if s["execution"]["error"]:
            L.append(f"    error: {s['execution']['error']}")
        for ev in s.get("suite_events", []):
            op, d = ev["op"], ev.get("detail", {})
            if op == "round_summary":
                rate = d.get("success_rate")
                rate_s = f"{rate:.4f}" if rate is not None else "n/a"
                L.append(f"    egress: {d.get('attempts',0)} attempts / "
                         f"{d.get('successes',0)} successes (rate {rate_s}), "
                         f"{d.get('missing',0)} missing, {d.get('incomplete',0)} incomplete, "
                         f"{d.get('zero_sample',0)} zero-sample, {d.get('zero_success',0)} zero-success")
            elif op == "reconcile":
                L.append(f"    reconcile: platform {d.get('platform_count')} vs ledger {d.get('ledger_count')} "
                         f"(mismatch {d.get('mismatch')})")
            elif op == "churn_summary":
                h = d.get("health", {})
                L.append(f"    churn: {d.get('completed',0)}/{d.get('planned',0)} replacements, "
                         f"min_stock {d.get('min_stock')}, fleet_end {d.get('fleet_size_end')}, "
                         f"health running {h.get('running','?')}/{h.get('fleet_size','?')}")
            elif op == "survival":
                h = d.get("health", {})
                L.append(f"    survival {d.get('survival_secs',0)}s: running {h.get('running','?')}/{h.get('fleet_size','?')}")
            elif op == "progress":
                L.append(f"    progress evidence: {d.get('evidenced',0)}/{d.get('boxes',0)} boxes")

    L.append("")
    L.append("  (investigate: check events.jsonl + platform metrics for the time windows above)")
    return "\n".join(L)


def main() -> int:
    ap = argparse.ArgumentParser(description="blbench read side: aggregate a run dir into a generic-metric report")
    ap.add_argument("run_dir", type=Path)
    ap.add_argument("--out", type=Path, default=None, help="report.json output path (default run_dir/report.json)")
    args = ap.parse_args()

    report = build_report(args.run_dir)
    out_json = args.out or (args.run_dir / "report.json")
    out_json.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    out_txt = out_json.with_suffix(".summary.txt")
    out_txt.write_text(render_summary(report), encoding="utf-8")
    out_md = out_json.with_suffix(".md")
    out_md.write_text(render_markdown(report), encoding="utf-8")
    print(f"report.json → {out_json}")
    print(f"report.md   → {out_md}")
    print(f"summary.txt → {out_txt}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
