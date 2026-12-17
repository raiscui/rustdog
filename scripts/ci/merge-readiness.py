#!/usr/bin/env python3
"""Read the seven required rustdog CI checks for a pinned GitHub PR head."""

from __future__ import annotations

import argparse
import json
import re
import subprocess


REPO = "raiscui/rustdog"
REQUIRED_CHECKS = (
    "build (ubuntu-latest)",
    "build (macos-latest)",
    "build (windows-latest)",
    "test (ubuntu-latest)",
    "test (macos-latest)",
    "test (windows-latest)",
    "knowledge carriers",
)
HEAD_SHA = re.compile(r"[0-9a-fA-F]{40}")
PENDING_STATUSES = {"queued", "in_progress", "pending", "waiting", "requested"}
FAILURE_CONCLUSIONS = {"failure", "timed_out"}


def github_api(path: str, *, paginate: bool = False):
    command = ["gh", "api", "--method", "GET"]
    if paginate:
        command.extend(["--paginate", "--slurp"])
    try:
        result = subprocess.run(
            [*command, path], capture_output=True, check=True, timeout=30
        )
    except subprocess.CalledProcessError as error:
        raise ValueError(f"gh api {path} exited with code {error.returncode}") from error
    except subprocess.TimeoutExpired as error:
        raise ValueError(f"gh api {path} timed out") from error
    except OSError as error:
        raise ValueError("could not launch gh") from error
    try:
        return json.loads(result.stdout)
    except (json.JSONDecodeError, UnicodeDecodeError) as error:
        raise ValueError(f"gh api {path} returned invalid JSON") from error


def read_pr(path: str, repo: str, number: int) -> tuple[str, str]:
    pr = github_api(path)
    if pr["number"] != number or pr["base"]["repo"]["full_name"].lower() != repo:
        raise ValueError("GitHub returned a different PR")
    sha, base = pr["head"]["sha"], pr["base"]["ref"]
    if not HEAD_SHA.fullmatch(sha) or not isinstance(base, str):
        raise ValueError("GitHub returned invalid PR refs")
    return sha.lower(), base


def read_check_runs(repo: str, head_sha: str) -> list[dict]:
    path = f"repos/{repo}/commits/{head_sha}/check-runs?per_page=100&filter=all"
    pages = github_api(path, paginate=True)
    runs = [run for page in pages for run in page["check_runs"]]
    if (
        {page["total_count"] for page in pages} != {len(runs)}
        or len({run["id"] for run in runs}) != len(runs)
    ):
        raise ValueError("GitHub returned incomplete check-run pages")
    return runs


def check_evidence(runs: list[dict], head_sha: str) -> list[dict]:
    by_name = {name: [] for name in REQUIRED_CHECKS}
    for run in runs:
        name = run["name"]
        if name in by_name and run["head_sha"] == head_sha:
            if (run["app"] or {}).get("slug") == "github-actions":
                by_name[name].append(run)

    checks = []
    for name, candidates in by_name.items():
        selected = max(
            candidates, key=lambda run: (run["status"] != "completed", run["id"]), default=None
        )
        if selected is None:
            checks.append({"name": name, "status": "missing", "conclusion": None})
        else:
            checks.append({"name": name, **{k: selected[k] for k in ("id", "status", "conclusion")}})
    return checks


def check_verdict(checks: list[dict]) -> str:
    if any(
        check["status"] == "completed" and check["conclusion"] in FAILURE_CONCLUSIONS
        for check in checks
    ):
        return "failed"
    if any(check["status"] in PENDING_STATUSES for check in checks):
        return "running"
    if all(check["status"] == "completed" and check["conclusion"] == "success" for check in checks):
        return "green"
    return "no_pass"


def assess(repo: str, number: int, head_sha: str) -> dict:
    result = {
        "repo": repo,
        "pr": number,
        "head_sha": head_sha,
        "current_head_sha": None,
        "verdict": "no_pass",
        "checks": [],
    }
    if repo != REPO:
        return {**result, "reason": "repo_mismatch"}

    pr_path = f"repos/{repo}/pulls/{number}"
    try:
        current_head, base = read_pr(pr_path, repo, number)
        result.update(current_head_sha=current_head, base=base)
        if current_head != head_sha:
            return {**result, "reason": "head_mismatch"}
        if base != "main":
            return {**result, "reason": "base_mismatch"}

        checks = check_evidence(read_check_runs(repo, head_sha), head_sha)
        current_head, base = read_pr(pr_path, repo, number)
        result.update(current_head_sha=current_head, base=base)
        if current_head != head_sha:
            return {**result, "reason": "head_mismatch"}
        if base != "main":
            return {**result, "reason": "base_mismatch"}
        return {**result, "verdict": check_verdict(checks), "checks": checks}
    except ValueError as error:
        return {**result, "reason": "github_read_error", "error": str(error)}
    except (AttributeError, KeyError, TypeError):
        return {**result, "reason": "github_read_error", "error": "invalid GitHub response shape"}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repo", help="GitHub owner/repo (raiscui/rustdog)")
    parser.add_argument("pr", type=int, help="pull request number")
    parser.add_argument("head_sha", help="full 40-character PR head SHA")
    args = parser.parse_args(argv)
    if args.pr <= 0:
        parser.error("pr must be a positive integer")
    if not HEAD_SHA.fullmatch(args.head_sha):
        parser.error("head_sha must be a full 40-character Git SHA")
    result = assess(args.repo.lower(), args.pr, args.head_sha.lower())
    print(json.dumps(result))
    return 0 if result["verdict"] == "green" else 1


if __name__ == "__main__":
    raise SystemExit(main())
