"""The 10.2.0 tagging stall: prove must not treat an untagged release merge as a skip."""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

import prove_release_owed


def _run(root: Path, args: list[str]) -> None:
    subprocess.run(args, cwd=root, check=True, capture_output=True, text=True)


def _git(root: Path, *args: str) -> None:
    _run(root, ["git", *args])


def _init_repo(root: Path) -> None:
    _git(root, "init", "-b", "main")
    _git(root, "config", "user.email", "prove@example.test")
    _git(root, "config", "user.name", "Prove Test")
    _git(root, "config", "commit.gpgsign", "false")


def _write_manifest(root: Path, version: str) -> None:
    path = root / ".github" / ".release-please-manifest.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({".": version}, indent=2) + "\n", encoding="utf-8")


def _commit(root: Path, message: str, filename: str, content: str) -> None:
    (root / filename).write_text(content, encoding="utf-8")
    _git(root, "add", filename)
    _git(root, "commit", "-m", message)


class ProveReleaseOwedTests(unittest.TestCase):
    def test_release_pr_merged_ahead_of_head_is_the_tagging_path(self) -> None:
        # Observed 2026-08-25 (run 32891474365): an older push run was still
        # queued when release-please, reading origin/main, opened and
        # auto-merged the release PR for the newer version. When the older
        # run finally executed, its HEAD did not contain that merge, so the
        # gate saw owed commits and no release PR and went red -- while the
        # release PR's own push run was already tagging.
        with tempfile.TemporaryDirectory(prefix="prove-release-") as temp:
            root = Path(temp)
            _init_repo(root)
            _write_manifest(root, "1.0.0")
            _git(root, "add", ".github")
            _commit(root, "chore(main): release 1.0.0", "changelog.txt", "1.0.0\n")
            _git(root, "tag", "v1.0.0")
            _commit(root, "fix: owed by an older push", "a.txt", "a\n")
            older_head = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=root, check=True,
                capture_output=True, text=True,
            ).stdout.strip()
            _write_manifest(root, "1.0.1")
            _git(root, "add", ".github")
            _commit(root, "chore(main): release 1.0.1", "changelog.txt", "1.0.1\n")
            _git(root, "update-ref", "refs/remotes/origin/main", "HEAD")
            _git(root, "checkout", "--quiet", older_head)

            message = prove_release_owed.prove(root)

            self.assertIn("1.0.1", message)
            self.assertIn("ahead", message)

    def test_no_tags_is_vacuous_success(self) -> None:
        with tempfile.TemporaryDirectory(prefix="prove-release-") as temp:
            root = Path(temp)
            _init_repo(root)
            _write_manifest(root, "1.0.0")
            _commit(root, "feat: first", "a.txt", "a\n")
            self.assertEqual(
                prove_release_owed.prove(root),
                "No release tag yet; nothing to prove.",
            )

    def test_untagged_release_merge_is_tagging_not_a_silent_skip(self) -> None:
        """The 10.2.0 shape: last tag is 1.0.0, manifest is 1.1.0, HEAD is the merge."""
        with tempfile.TemporaryDirectory(prefix="prove-release-") as temp:
            root = Path(temp)
            _init_repo(root)
            _write_manifest(root, "1.0.0")
            _commit(root, "feat: initial", "a.txt", "a\n")
            _git(root, "tag", "v1.0.0")
            _commit(root, "feat(feature-020): Slice 1", "b.txt", "b\n")
            _git(root, "checkout", "-b", "release-please")
            _write_manifest(root, "1.1.0")
            _commit(root, "chore(main): release 1.1.0", "changelog.txt", "1.1.0\n")
            _git(root, "checkout", "main")
            _git(
                root,
                "merge",
                "--no-ff",
                "-m",
                "Merge pull request #561 from org/release-please",
                "release-please",
            )

            message = prove_release_owed.prove(root)
            self.assertIn("Tagging is the next step", message)
            self.assertIn("1.1.0", message)

    def test_head_past_untagged_release_refuses_to_tag_head(self) -> None:
        with tempfile.TemporaryDirectory(prefix="prove-release-") as temp:
            root = Path(temp)
            _init_repo(root)
            _write_manifest(root, "1.0.0")
            _commit(root, "feat: initial", "a.txt", "a\n")
            _git(root, "tag", "v1.0.0")
            _commit(root, "feat: owed", "b.txt", "b\n")
            _git(root, "checkout", "-b", "release-please")
            _write_manifest(root, "1.1.0")
            _commit(root, "chore(main): release 1.1.0", "changelog.txt", "1.1.0\n")
            _git(root, "checkout", "main")
            _git(
                root,
                "merge",
                "--no-ff",
                "-m",
                "Merge pull request #561 from org/release-please",
                "release-please",
            )
            merge_sha = subprocess.run(
                ["git", "rev-parse", "HEAD"],
                cwd=root,
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()
            _commit(root, "feat(knowledge): later", "c.txt", "c\n")

            with self.assertRaises(prove_release_owed.ProveError) as raised:
                prove_release_owed.prove(root)
            text = str(raised.exception)
            self.assertIn("Do not tag HEAD", text)
            self.assertIn(merge_sha, text)
            self.assertIn("v1.1.0", text)

    def test_feat_since_manifest_tag_is_owed(self) -> None:
        with tempfile.TemporaryDirectory(prefix="prove-release-") as temp:
            root = Path(temp)
            _init_repo(root)
            _write_manifest(root, "1.1.0")
            _commit(root, "chore(main): release 1.1.0", "a.txt", "a\n")
            _git(root, "tag", "v1.1.0")
            _commit(root, "feat(knowledge): answer-first", "b.txt", "b\n")

            with self.assertRaises(prove_release_owed.ProveError) as raised:
                prove_release_owed.prove(root)
            text = str(raised.exception)
            self.assertIn("1 user-facing commit", text)
            self.assertIn("v1.1.0", text)
            self.assertIn("feat(knowledge): answer-first", text)

    def test_owed_error_names_merge_commit_without_conventional_header(self) -> None:
        with tempfile.TemporaryDirectory(prefix="prove-release-") as temp:
            root = Path(temp)
            _init_repo(root)
            _write_manifest(root, "1.1.0")
            _commit(root, "chore(main): release 1.1.0", "a.txt", "a\n")
            _git(root, "tag", "v1.1.0")
            _git(root, "checkout", "-b", "feature")
            _commit(root, "fix: owed change", "b.txt", "b\n")
            _git(root, "checkout", "main")
            _git(
                root,
                "merge",
                "--no-ff",
                "-m",
                "Merge pull request #7 from org/branch\n\n"
                "Co-authored-by: OpenBot "
                "<335604065+openbotgit[bot]@users.noreply.github.com>",
                "feature",
            )
            merge_sha = subprocess.run(
                ["git", "rev-parse", "HEAD"],
                cwd=root,
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()

            with self.assertRaises(prove_release_owed.ProveError) as raised:
                prove_release_owed.prove(root)
            text = str(raised.exception)
            self.assertIn(merge_sha[:7], text)

    def test_owed_error_omits_merge_commit_with_conventional_header(self) -> None:
        with tempfile.TemporaryDirectory(prefix="prove-release-") as temp:
            root = Path(temp)
            _init_repo(root)
            _write_manifest(root, "1.1.0")
            _commit(root, "chore(main): release 1.1.0", "a.txt", "a\n")
            _git(root, "tag", "v1.1.0")
            _git(root, "checkout", "-b", "feature")
            _commit(root, "fix: owed change", "b.txt", "b\n")
            _git(root, "checkout", "main")
            _git(
                root,
                "merge",
                "--no-ff",
                "-m",
                "Merge pull request #8 from org/branch\n\n"
                "fix(codemode): reuse and coalesce standalone checkout opens (#1025)",
                "feature",
            )
            merge_sha = subprocess.run(
                ["git", "rev-parse", "HEAD"],
                cwd=root,
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()

            with self.assertRaises(prove_release_owed.ProveError) as raised:
                prove_release_owed.prove(root)
            text = str(raised.exception)
            self.assertNotIn(merge_sha[:7], text)

    def test_owed_error_omits_merge_older_than_release_tag(self) -> None:
        with tempfile.TemporaryDirectory(prefix="prove-release-") as temp:
            root = Path(temp)
            _init_repo(root)

            def git_at(when: str, *args: str) -> None:
                env = {
                    **os.environ,
                    "GIT_AUTHOR_DATE": when,
                    "GIT_COMMITTER_DATE": when,
                }
                subprocess.run(
                    ["git", *args],
                    cwd=root,
                    check=True,
                    capture_output=True,
                    text=True,
                    env=env,
                )

            def commit_at(
                when: str, message: str, filename: str, content: str
            ) -> None:
                (root / filename).write_text(content, encoding="utf-8")
                git_at(when, "add", filename)
                git_at(when, "commit", "-m", message)

            def head_sha() -> str:
                return subprocess.run(
                    ["git", "rev-parse", "HEAD"],
                    cwd=root,
                    check=True,
                    capture_output=True,
                    text=True,
                ).stdout.strip()

            base_time = "2026-01-01T00:00:00+00:00"
            old_time = "2026-01-03T00:00:00+00:00"
            tag_time = "2026-01-10T00:00:00+00:00"
            new_time = "2026-01-12T00:00:00+00:00"
            land_time = "2026-01-20T00:00:00+00:00"

            _write_manifest(root, "1.0.0")
            git_at(base_time, "add", ".github")
            git_at(base_time, "commit", "-m", "chore: base")

            git_at(old_time, "checkout", "-b", "old-topic", "main")
            commit_at(old_time, "chore: old work", "old-topic.txt", "old topic\n")
            git_at(old_time, "checkout", "-b", "old-side", "main")
            commit_at(old_time, "chore: old side", "old-side.txt", "old side\n")
            git_at(
                old_time,
                "merge",
                "--no-ff",
                "-m",
                "Merge branch 'old-topic' into old-side",
                "old-topic",
            )
            old_merge_sha = head_sha()

            git_at(tag_time, "checkout", "main")
            _write_manifest(root, "1.1.0")
            git_at(tag_time, "add", ".github")
            git_at(
                tag_time,
                "commit",
                "-m",
                "chore(main): release 1.1.0",
            )
            git_at(tag_time, "tag", "v1.1.0")

            git_at(new_time, "checkout", "-b", "new-topic", "main")
            commit_at(new_time, "fix: owed change", "new.txt", "new\n")
            git_at(new_time, "checkout", "main")
            git_at(
                new_time,
                "merge",
                "--no-ff",
                "-m",
                "Merge pull request #9 from org/new-topic\n\n"
                "Co-authored-by: OpenBot "
                "<335604065+openbotgit[bot]@users.noreply.github.com>",
                "new-topic",
            )
            new_merge_sha = head_sha()

            git_at(
                land_time,
                "merge",
                "--no-ff",
                "-m",
                "chore: bring old-side history into main",
                "old-side",
            )

            with self.assertRaises(prove_release_owed.ProveError) as raised:
                prove_release_owed.prove(root)
            text = str(raised.exception)
            self.assertNotIn(old_merge_sha[:7], text)
            self.assertIn(new_merge_sha[:7], text)

    def test_docs_since_manifest_tag_is_not_owed(self) -> None:
        with tempfile.TemporaryDirectory(prefix="prove-release-") as temp:
            root = Path(temp)
            _init_repo(root)
            _write_manifest(root, "1.1.0")
            _commit(root, "chore(main): release 1.1.0", "a.txt", "a\n")
            _git(root, "tag", "v1.1.0")
            _commit(root, "docs: note", "b.txt", "b\n")
            self.assertIn(
                "skipping is correct",
                prove_release_owed.prove(root),
            )


if __name__ == "__main__":
    unittest.main()
