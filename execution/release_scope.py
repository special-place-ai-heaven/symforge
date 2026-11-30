#!/usr/bin/env python
"""Decide whether full release verification may safely be skipped.

The release workflow skips `verify-release-ref`'s heavy Rust/Node verification
in exactly two safe cases:
1. Non-publishing pushes (`can_publish == false`) where every commit since the
   last release tag is of a type release-please never releases for.
2. `release-please` version-bump commits (`can_publish == true`) whose diff
   from their first parent (`RELEASE_REF^1`) only bumps the package version
   (plus unread docs/CHANGELOG per `ci_plan.changed_code`) AND whose exact
   40-hex first parent already has a `conclusion == "success"` `Release` push
   run on `main` in which `verify-release-ref` actually executed `full_verify`.
   Downstream `build` and `cargo-publish` still compile the bumped version.
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request
from pathlib import Path

NEVER_RELEASING_TYPES = ("build", "chore", "ci", "docs", "refactor", "style", "test")
SUBJECT_RE = re.compile(r"(?P<type>[a-z]+)(?:\([^()\r\n]+\))?(?P<bang>!)?: \S")
BODY_HEADER_RE = re.compile(r"(?P<type>[A-Za-z][A-Za-z0-9_-]*)(?:\([^)\r\n]*\))?(?P<bang>!)?:\s")
RELEASING_FOOTER_RE = re.compile(r"breaking[ -]change|release-as", re.IGNORECASE)
COMMIT_RE = re.compile(r"[0-9a-f]{40}")
REQUIRED_FULL_VERIFY_STEPS = (
    "Run Rust tests",
    "Verify tool correctness (both fixtures)",
)


def message_never_releases(message: str) -> bool:
    lines = message.replace("\r\n", "\n").split("\n")
    subject = SUBJECT_RE.match(lines[0])
    if subject is None or subject.group("type") not in NEVER_RELEASING_TYPES or subject.group("bang"):
        return False
    if RELEASING_FOOTER_RE.search(message):
        return False
    for line in lines[1:]:
        header = BODY_HEADER_RE.match(line.strip())
        if header is None:
            continue
        if header.group("type").lower() not in NEVER_RELEASING_TYPES or header.group("bang"):
            return False
    return True


def range_never_releases(root: Path, base: str, head: str) -> bool:
    if not COMMIT_RE.fullmatch(base) or not COMMIT_RE.fullmatch(head) or base == head:
        return False
    result = subprocess.run(
        ["git", "log", "--format=%H%x00%P%x00%B%x1e", f"{base}..{head}"],
        cwd=root,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        return False
    try:
        output = result.stdout.decode("utf-8")
    except UnicodeDecodeError:
        return False
    records = [record.strip("\n") for record in output.split("\x1e") if record.strip("\n")]
    if not records:
        return False
    for record in records:
        fields = record.split("\x00")
        if len(fields) != 3 or not COMMIT_RE.fullmatch(fields[0]):
            return False
        if len(fields[1].split()) != 1:
            return False
        if not message_never_releases(fields[2]):
            return False
    return True


def _load_ci_plan():
    path = Path(__file__).resolve().with_name("ci_plan.py")
    if not path.is_file():
        return None
    spec = importlib.util.spec_from_file_location("ci_plan", path)
    if spec is None or spec.loader is None:
        return None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def first_parent(root: Path, commit: str) -> str | None:
    if not COMMIT_RE.fullmatch(commit):
        return None
    result = subprocess.run(
        ["git", "rev-parse", "--verify", "--end-of-options", f"{commit}^1^{{commit}}"],
        cwd=root,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        check=False,
    )
    parent = result.stdout.strip()
    if result.returncode != 0 or not COMMIT_RE.fullmatch(parent) or parent == commit:
        return None
    return parent


def _api_json(url: str, auth: str) -> object:
    request = urllib.request.Request(
        url,
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {auth}",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": "symforge-release-scope",
        },
    )
    with urllib.request.urlopen(request, timeout=20) as response:
        return json.load(response)


def _run_executed_full_verify(jobs_body: object) -> bool:
    jobs = jobs_body.get("jobs") if isinstance(jobs_body, dict) else None
    if not isinstance(jobs, list):
        return False
    for job in jobs:
        if (
            not isinstance(job, dict)
            or job.get("name") != "verify-release-ref"
            or job.get("conclusion") != "success"
        ):
            continue
        steps = job.get("steps")
        if not isinstance(steps, list):
            continue
        passed_steps = {
            step.get("name")
            for step in steps
            if isinstance(step, dict) and step.get("conclusion") == "success"
        }
        if all(required in passed_steps for required in REQUIRED_FULL_VERIFY_STEPS):
            return True
    return False


def parent_release_succeeded(
    parent: str,
    *,
    repository: str,
    auth: str,
    api_url: str = "https://api.github.com",
    current_run_id: str = "",
) -> tuple[bool, str]:
    if not COMMIT_RE.fullmatch(parent):
        return False, "parent commit is malformed"
    if not auth or not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository):
        return False, "GitHub API credentials or repository slug are unavailable"
    base_api = api_url.rstrip("/")
    runs_url = (
        f"{base_api}/repos/{repository}/actions/workflows/release.yml/runs"
        "?branch=main&event=push&status=success&per_page=10"
    )
    try:
        body = _api_json(runs_url, auth)
    except (urllib.error.URLError, OSError, ValueError) as error:
        return False, f"Release workflow run lookup failed ({error})"
    runs = body.get("workflow_runs") if isinstance(body, dict) else None
    if not isinstance(runs, list):
        return False, "Release workflow runs response is malformed"
    saw_skipped_verify = False
    for run in runs:
        if not isinstance(run, dict):
            continue
        run_id = str(run.get("id", ""))
        if current_run_id and run_id == current_run_id:
            continue
        if (
            run.get("head_sha") != parent
            or run.get("conclusion") != "success"
            or run.get("event") != "push"
            or run.get("head_branch") != "main"
            or not re.fullmatch(r"[1-9][0-9]*", run_id)
        ):
            continue
        jobs_url = f"{base_api}/repos/{repository}/actions/runs/{run_id}/jobs?per_page=100"
        try:
            jobs_body = _api_json(jobs_url, auth)
        except (urllib.error.URLError, OSError, ValueError) as error:
            return False, f"Release workflow jobs lookup failed ({error})"
        if _run_executed_full_verify(jobs_body):
            return True, f"first parent {parent} passed full Release verification on main (run {run_id})"
        saw_skipped_verify = True
    if saw_skipped_verify:
        return False, f"first parent {parent} passed Release on main without running full_verify"
    return False, f"first parent {parent} has no successful Release push run on main"


def verified_version_bump(
    root: Path,
    head: str,
    *,
    repository: str,
    auth: str,
    api_url: str = "https://api.github.com",
    current_run_id: str = "",
) -> tuple[bool, str]:
    parent = first_parent(root, head)
    if parent is None:
        return False, f"{head} has no canonical first parent"
    ci_plan = _load_ci_plan()
    if ci_plan is None:
        return False, "ci_plan.py is unavailable"
    previous_cwd = Path.cwd()
    try:
        os.chdir(root)
        code_changed, reason = ci_plan.changed_code(
            {"EVENT_NAME": "push", "BEFORE_SHA": parent, "GITHUB_SHA": head}
        )
    except (OSError, subprocess.CalledProcessError) as error:
        return False, f"could not classify {parent}..{head} ({error})"
    finally:
        os.chdir(previous_cwd)
    if code_changed or "only the release version moved" not in reason:
        return False, f"{parent}..{head} is not a pure version bump ({reason})"
    passed, run_note = parent_release_succeeded(
        parent,
        repository=repository,
        auth=auth,
        api_url=api_url,
        current_run_id=current_run_id,
    )
    if not passed:
        return False, run_note
    return True, f"{reason}; {run_note}"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Exit 0 only if full release verification may safely be skipped."
    )
    parser.add_argument("--base")
    parser.add_argument("--head", required=True)
    parser.add_argument("--root", default=".")
    parser.add_argument("--verified-version-bump", action="store_true")
    args = parser.parse_args(argv)
    root = Path(args.root)
    if args.verified_version_bump:
        gh_auth_key = "GITHUB_" + "TOKEN"
        gh_auth = os.environ.get(gh_auth_key, "")
        ok, reason = verified_version_bump(
            root,
            args.head,
            repository=os.environ.get("GITHUB_REPOSITORY", ""),
            auth=gh_auth,
            api_url=os.environ.get("GITHUB_API_URL", "https://api.github.com"),
            current_run_id=os.environ.get("GITHUB_RUN_ID", ""),
        )
        if ok:
            print(f"Skipping duplicate full_verify for {args.head}: {reason}.")
            return 0
        print(f"Keeping full_verify for {args.head}: {reason}.")
        return 1
    if not args.base:
        parser.error("--base is required unless --verified-version-bump is set")
    if range_never_releases(root, args.base, args.head):
        print(f"No commit in {args.base}..{args.head} can cause a release.")
        return 0
    print(f"A commit in {args.base}..{args.head} may cause a release.")
    return 1

if __name__ == "__main__":
    sys.exit(main())
