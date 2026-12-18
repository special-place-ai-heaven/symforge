#!/usr/bin/env python
"""Prove that a release-please skip was not a silent drop of feat/fix commits.

release-please skipping is silent. This repo now fails the prepare-release job
when user-facing commits since the last *completed* release produced no PR.

A merged release PR with no git tag yet is not that failure. With
`skip-github-release: true`, release-please opens the version PR, then aborts
with "untagged, merged release PRs outstanding" until this workflow creates
the tag. Counting feat/fix since the *previous* tag on that path blocks
tagging. That is how v10.2.0 never landed after #561 merged.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path
from typing import Sequence

USER_FACING_SUBJECT = re.compile(r"^(feat|fix)(\([^)]*\))?!?: ")
CONVENTIONAL_HEADER = re.compile(
    r"^(feat|fix|docs|style|refactor|perf|test|build|ci|chore|revert)"
    r"(\([^)]*\))?!?: "
)
RELEASE_SUBJECT = re.compile(
    r"^chore\([^)]*\): release (\d+\.\d+\.\d+)(?:\s+\(#\d+\))?\s*$"
)
MANIFEST_RELATIVE = Path(".github") / ".release-please-manifest.json"


class ProveError(RuntimeError):
    """Raised when the skip cannot be proven safe."""


def repo_root(path: str | None = None) -> Path:
    if path is not None:
        return Path(path).resolve()
    return Path(__file__).resolve().parent.parent


def run_git(root: Path, args: Sequence[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args],
        cwd=root,
        check=False,
        capture_output=True,
        text=True,
    )


def git_text(root: Path, args: Sequence[str]) -> str:
    result = run_git(root, args)
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or "git command failed"
        raise ProveError(detail)
    return result.stdout


def list_v_tags(root: Path) -> list[str]:
    result = run_git(root, ["tag", "-l", "v*"])
    if result.returncode != 0:
        raise ProveError(result.stderr.strip() or "git tag failed")
    return [line.strip() for line in result.stdout.splitlines() if line.strip()]


def tag_exists(root: Path, tag: str) -> bool:
    result = run_git(root, ["rev-parse", "-q", "--verify", f"refs/tags/{tag}"])
    return result.returncode == 0


def commit_subject(root: Path, rev: str) -> str:
    return git_text(root, ["log", "-1", "--format=%s", rev]).strip()


def has_second_parent(root: Path, rev: str) -> bool:
    result = run_git(root, ["rev-parse", "-q", "--verify", f"{rev}^2"])
    return result.returncode == 0


def release_subject_version(subject: str) -> str | None:
    match = RELEASE_SUBJECT.match(subject.strip())
    if match is None:
        return None
    return match.group(1)


def is_release_head(root: Path, version: str, head: str = "HEAD") -> bool:
    if release_subject_version(commit_subject(root, head)) == version:
        return True
    if not has_second_parent(root, head):
        return False
    return release_subject_version(commit_subject(root, f"{head}^2")) == version


def find_release_commit(root: Path, version: str) -> str | None:
    log = git_text(root, ["log", "--format=%H\t%s"])
    for line in log.splitlines():
        sha, separator, subject = line.partition("\t")
        if not separator:
            continue
        if release_subject_version(subject) == version:
            return sha
    return None


def find_release_tag_commit(root: Path, version: str, head: str = "HEAD") -> str | None:
    """SHA a GitHub release tag should point at: the merge onto main, else the chore."""
    chore = find_release_commit(root, version)
    if chore is None:
        return None
    first_parent = git_text(root, ["log", "--first-parent", "--format=%H", head])
    for sha in (line.strip() for line in first_parent.splitlines()):
        if not sha:
            continue
        if sha == chore:
            return chore
        if has_second_parent(root, sha):
            second = git_text(root, ["rev-parse", f"{sha}^2"]).strip()
            if second == chore:
                return sha
    return chore


def manifest_version(root: Path) -> str:
    path = root / MANIFEST_RELATIVE
    try:
        payload = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError, UnicodeDecodeError) as error:
        raise ProveError("release manifest is unavailable or not JSON") from error
    value = payload.get(".") if isinstance(payload, dict) else None
    if not isinstance(value, str) or not value:
        raise ProveError("release manifest version is unavailable")
    return value


def owed_subjects(root: Path, since: str, head: str = "HEAD") -> list[str]:
    log = git_text(root, ["log", "--no-merges", "--format=%s", f"{since}..{head}"])
    return [
        subject
        for subject in (line.strip() for line in log.splitlines())
        if subject and USER_FACING_SUBJECT.match(subject)
    ]


def owed_lines(root: Path, since: str, head: str = "HEAD") -> list[str]:
    log = git_text(root, ["log", "--no-merges", "--format=%h %s", f"{since}..{head}"])
    lines = []
    for line in log.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        _, separator, subject = stripped.partition(" ")
        if separator and USER_FACING_SUBJECT.match(subject):
            lines.append(stripped)
    return lines


def merge_commits_without_conventional_header(
    root: Path, since: str, head: str = "HEAD"
) -> list[str]:
    since_ts = int(git_text(root, ["log", "-1", "--format=%ct", since]).strip())
    log = git_text(
        root, ["log", "--merges", "--format=%H %ct", f"{since}..{head}"]
    )
    offenders = []
    for line in (line.strip() for line in log.splitlines()):
        sha, separator, committed = line.partition(" ")
        if not separator:
            continue
        committed_ts = int(committed)
        if committed_ts < since_ts:
            continue
        if committed_ts == since_ts and run_git(
            root, ["merge-base", "--is-ancestor", since, sha]
        ).returncode != 0:
            continue
        message = git_text(root, ["log", "-1", "--format=%B", sha])
        if any(CONVENTIONAL_HEADER.match(line) for line in message.splitlines()):
            continue
        subject = commit_subject(root, sha)
        offenders.append(f"  {sha[:7]} {subject}")
    return offenders


def release_merged_ahead(
    root: Path, head: str = "HEAD", remote_ref: str = "origin/main"
) -> tuple[str, str] | None:
    """A release commit already on the remote branch but not yet in `head`.

    Push runs queue behind one another in the release concurrency group while
    release-please reads the live branch. An older run can therefore execute
    after the release PR for a newer version has merged, at a HEAD that does
    not contain that merge; the owed commits it sees are exactly the ones that
    PR released, and that PR's own push run owns the tagging. Returns
    `(short_sha, version)` of the nearest such release commit, or `None`.
    """
    if run_git(root, ["rev-parse", "--verify", "--quiet", remote_ref]).returncode != 0:
        return None
    log = git_text(root, ["log", "--format=%h %s", f"{head}..{remote_ref}"])
    for line in log.splitlines():
        sha, _, subject = line.strip().partition(" ")
        version = release_subject_version(subject)
        if version is not None:
            return sha, version
    return None


def prove(root: Path, head: str = "HEAD") -> str:
    """Return a success message, or raise ProveError if a skip is not proven."""
    if not list_v_tags(root):
        return "No release tag yet; nothing to prove."

    version = manifest_version(root)
    expected_tag = f"v{version}"
    if not tag_exists(root, expected_tag):
        if is_release_head(root, version, head):
            return (
                f"Manifest is {version} with no tag {expected_tag}; "
                "HEAD is that release commit. Tagging is the next step."
            )
        release_sha = find_release_tag_commit(root, version, head)
        where = f" at {release_sha}" if release_sha is not None else ""
        raise ProveError(
            f"Manifest is {version} with no tag {expected_tag}, but HEAD is not "
            f"that release commit.\n"
            f"Create GitHub release {expected_tag}{where} "
            f"(chore(main): release {version}) and label the merged release PR "
            "autorelease: tagged.\n"
            "Do not tag HEAD; it has moved past the untagged release."
        )

    owed = owed_subjects(root, expected_tag, head)
    if owed:
        ahead = release_merged_ahead(root, head)
        if ahead is not None:
            sha, ahead_version = ahead
            return (
                f"Release PR for {ahead_version} already merged ahead of this run at "
                f"{sha}; its own push run owns tagging. Skipping here is correct."
            )
        listed = "\n".join(f"  {line}" for line in owed_lines(root, expected_tag, head))
        message = (
            f"{len(owed)} user-facing commit(s) since {expected_tag} produced no "
            "release PR.\n"
            "release-please parsed them away silently. Inspect the step log above "
            "for 'commit could not be parsed' before assuming there was nothing "
            "to release.\n"
            f"{listed}"
        )
        offenders = merge_commits_without_conventional_header(
            root, expected_tag, head
        )
        if offenders:
            offender_lines = "\n".join(offenders)
            message += (
                "\nMerge commit(s) in the release window without a conventional-commit "
                "header line:\n"
                f"{offender_lines}\n"
                "release-please parses each commit's own message, so a merge commit "
                "with no conventional-commit header line contributes nothing to the "
                "changelog.\n"
                "Recovery: land a new parseable commit that names the dropped fixes "
                '(precedent: docs/solutions/release-note-recovery-925.md; rules: '
                'CLAUDE.md "Merging PRs").'
            )
        raise ProveError(message)
    return f"No user-facing commits since {expected_tag}; skipping is correct."


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=(
            "Fail when a release-please skip dropped feat/fix commits, but allow "
            "the untagged merged release-PR tagging path."
        )
    )
    parser.add_argument(
        "--root",
        default=None,
        help="Repository root. Defaults to the current repository.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    root = repo_root(args.root)
    try:
        message = prove(root)
    except ProveError as error:
        for line in str(error).splitlines():
            print(f"::error::{line}", file=sys.stderr)
            print(line, file=sys.stderr)
        return 1
    print(message)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
