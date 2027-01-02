#!/usr/bin/env python3
"""blbench Slack sink: read a run dir's report.json and build the report message.

Behavior constraints (design 5.4):
- `enabled: false` (v1 default) or a missing webhook env var → do not send;
  write `slack-payload.json` plus one notice — an unconfigured webhook is
  naturally a dry-run;
- when enabled, POST via stdlib urllib; the webhook URL is never printed;
- no blind retries; a timeout is just an error (no exactly-once promise).

Usage: python3 report/notify.py <run_dir> [--report report.json]
"""

import argparse
import json
import os
import sys
import urllib.request
from pathlib import Path


def build_payload(report: dict) -> dict:
    ex = report.get("execution", {})
    run_name = report.get("run", {}).get("name", "?")
    head = (
        f"blbench `{run_name}`: {ex.get('suites_ran', 0)} suite(s), "
        f"{'all completed' if ex.get('ok') else 'execution failed: ' + ', '.join(ex.get('failed_suites', []))}"
    )
    blocks = [{"type": "header", "text": {"type": "plain_text", "text": head[:150]}}]
    lines = []
    for s in report.get("suites", []):
        status = ("not executed" if s["execution"]["ok"] is None
                  else ("ok" if s["execution"]["ok"] else "failed"))
        line = f"`{s['name']}` {status}"
        for o in s.get("ops", []):
            if o["op"] in ("create", "ready") and o["success_rate"] is not None:
                lat = o["latency_ms"]
                p95 = lat.get("p95_ms")
                p95_txt = f" p95={p95:.0f}ms" if isinstance(p95, (int, float)) else ""
                line += f" · {o['op']} {o['success_rate']:.4f}{p95_txt}"
        lines.append({"type": "mrkdwn", "text": line[:2900]})
    if lines:
        blocks.append({"type": "section", "text": {"type": "mrkdwn", "text": "\n".join(
            t["text"] for t in lines)[:2900]}})
    blocks.append({
        "type": "context",
        "elements": [{"type": "mrkdwn", "text":
                      f"run dir `{report.get('run_dir')}` · see report.md · verdicts deferred to AI"}],
    })
    return {"text": head[:150], "blocks": blocks}


def main() -> int:
    ap = argparse.ArgumentParser(description="blbench Slack sink (v1 default is dry-run)")
    ap.add_argument("run_dir", type=Path)
    ap.add_argument("--report", type=Path, default=None, help="report.json path (default run_dir/report.json)")
    args = ap.parse_args()

    report_path = args.report or (args.run_dir / "report.json")
    if not report_path.exists():
        sys.exit(f"cannot find {report_path} — run report/run.py first")
    report = json.loads(report_path.read_text(encoding="utf-8"))
    payload = build_payload(report)

    cfg = json.loads((args.run_dir / "run_config.json").read_text(encoding="utf-8"))
    slack_cfg = cfg.get("report", {}).get("slack", {})
    enabled = slack_cfg.get("enabled", False)
    webhook_env = slack_cfg.get("webhook_url_env", "")

    payload_path = args.run_dir / "slack-payload.json"
    payload_path.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")

    if not enabled:
        print(f"slack enabled=false: payload written to {payload_path} (not sent)")
        return 0
    webhook = os.environ.get(webhook_env, "")
    if not webhook:
        print(f"slack enabled but environment variable {webhook_env or '(webhook_url_env not set)'} "
              f"is empty: payload written to {payload_path} (not sent)")
        return 0
    req = urllib.request.Request(
        webhook,
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        print(f"slack push completed: HTTP {resp.status}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
