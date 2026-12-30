"""Read-only admission for an ultra native tag, before requesting cloud credentials."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys

REPO = "boxlite-ai/boxlite"
BRANCH = "milion-boxes"
CHECKS = {"check", "native-services", "native-runtime", "management"}
WORKFLOW = ".github/workflows/control-plane.yml"
VERSION = r"ultra-v(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}(?:-rc\.[1-9][0-9]*)?"


def api(endpoint):
    raw = subprocess.check_output(
        ["gh", "api", "--hostname", "github.com", f"repos/{REPO}/{endpoint}"],
        timeout=30, stderr=subprocess.DEVNULL)
    return json.loads(raw)


def page(data, key):
    if data["total_count"] != len(data[key]):
        raise ValueError("incomplete CI evidence")
    return data[key]


def successful(item):
    return item["status"] == "completed" and item["conclusion"] == "success"


def require_job(jobs, name, run_id, sha):
    found = [j for j in jobs if j["name"] == name]
    if (len(found) != 1 or not successful(found[0]) or found[0]["head_sha"] != sha
            or found[0]["run_id"] != run_id):
        raise ValueError(f"missing or unsuccessful CI job {name}")


def evidence(sha, *, operator_only=False):
    if not re.fullmatch("[a-f0-9]{40}", sha):
        raise ValueError("expected an immutable commit")
    data = api(f"actions/runs?branch={BRANCH}&event=push&head_sha={sha}&per_page=100")
    runs = [r for r in page(data, "workflow_runs") if r["path"] == WORKFLOW]
    if len(runs) != 1:
        raise ValueError("expected one branch CI run")
    run = runs[0]
    if (run["event"] != "push" or run["head_branch"] != BRANCH or run["head_sha"] != sha
            or run["repository"]["full_name"] != REPO or run["head_repository"]["full_name"] != REPO
            or not operator_only and not successful(run)):
        raise ValueError("branch CI is not green for the selected commit")
    run_id, attempt = int(run["id"]), int(run["run_attempt"])
    if run_id <= 0 or attempt <= 0:
        raise ValueError("invalid run identity")
    jobs = page(api(f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100"), "jobs")
    if operator_only and any(job["name"] == "operator" for job in jobs):
        # This is the Mac tool gate only. Business candidates and tags still
        # require successful(run) and every member of CHECKS.
        for name in ("privacy", "management", "operator"):
            require_job(jobs, name, run_id, sha)
        return run_id, attempt, jobs
    if not successful(run):
        raise ValueError("operator build pending or missing; check the approved workflow")
    for name in CHECKS:
        require_job(jobs, name, run_id, sha)
    return run_id, attempt, jobs


def check_ci(sha):
    return evidence(sha)[0]


def verify(env, event):
    tag, sha = env["GITHUB_REF_NAME"], env["GITHUB_SHA"]
    if (env["GITHUB_REPOSITORY"] != REPO or env["GITHUB_EVENT_NAME"] != "push"
            or env["GITHUB_REF_PROTECTED"] != "true" or env["GITHUB_RUN_ATTEMPT"] != "1"
            or len(tag) > 128 or not re.fullmatch(VERSION, tag) or not re.fullmatch("[a-f0-9]{40}", sha)
            or env["GITHUB_REF"] != f"refs/tags/{tag}" or event["ref"] != env["GITHUB_REF"]
            or event["created"] is not True or event["deleted"] is not False or event["forced"] is not False):
        raise ValueError("expected a newly created protected ultra version tag")
    # Full checkout fetches the branch and both lightweight and annotated tags.
    for ref in ("HEAD", f"refs/remotes/origin/{BRANCH}", env["GITHUB_REF"]):
        commit = subprocess.check_output(["git", "rev-parse", "--verify", f"{ref}^{{commit}}"],
                                         text=True, stderr=subprocess.DEVNULL).strip()
        if commit != sha:
            raise ValueError("checkout, tag and branch tip must match")
    return check_ci(sha)


if __name__ == "__main__":
    try:
        run = verify(os.environ, json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes()))
    except (LookupError, TypeError, ValueError, OSError, subprocess.SubprocessError):
        sys.exit("Ultra tag blocked. Check tag rules, branch tip and completed CI jobs.")
    print(f"Verified branch CI run {run}")
