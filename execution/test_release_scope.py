"""Which commits can never make release-please cut a release."""

from __future__ import annotations

import io
import json
import os
import subprocess
import tempfile
import unittest
import urllib.error
from pathlib import Path
from unittest import mock

import release_scope


class NeverReleases(unittest.TestCase):
    def test_never_releasing_types(self) -> None:
        for kind in release_scope.NEVER_RELEASING_TYPES:
            with self.subTest(kind=kind):
                self.assertTrue(release_scope.message_never_releases(f"{kind}: a"))
                self.assertTrue(release_scope.message_never_releases(f"{kind}(scope): a\n\nplain body text"))
        self.assertEqual(
            set(release_scope.NEVER_RELEASING_TYPES),
            {"ci", "docs", "chore", "test", "style", "build", "refactor"},
        )

    def test_releasable_or_unknown_types(self) -> None:
        for subject in ("fix: a", "feat(x): a", "perf: a", "revert: a", "deps: a", "wip: a", "feature: a"):
            with self.subTest(subject=subject):
                self.assertFalse(release_scope.message_never_releases(subject))

    def test_breaking_markers_and_release_as(self) -> None:
        for message in (
            "chore!: a",
            "chore(x)!: a",
            "chore: a\n\nBREAKING CHANGE: b",
            "chore: a\n\nBREAKING-CHANGE: b",
            "chore: a\n\nbreaking change: b",
            "chore: a\n\nRelease-As: 2.0.0",
            "chore: a\n\nrelease-as: 2.0.0",
        ):
            with self.subTest(message=message):
                self.assertFalse(release_scope.message_never_releases(message))

    def test_body_lines_parsed_as_commits(self) -> None:
        self.assertFalse(release_scope.message_never_releases("chore: a\n\nfix(x): b"))
        self.assertFalse(release_scope.message_never_releases("chore: a\n\n  feat: b"))
        self.assertTrue(release_scope.message_never_releases("chore: a\n\ndocs: b"))
        self.assertFalse(release_scope.message_never_releases("chore: a\n\ndocs!: b"))

    def test_unparsable_subjects(self) -> None:
        for subject in ("", "Update readme", 'Revert "ci: a"', "ci:a", "ci(): a", "CI: a", "ci: ", "Merge pull request #1"):
            with self.subTest(subject=subject):
                self.assertFalse(release_scope.message_never_releases(subject))


class VerifiedVersionBump(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.env = {
            **{
                k: v
                for k, v in os.environ.items()
                if not k.startswith("GIT_") and not k.startswith("GITHUB_")
            },
            "GIT_AUTHOR_NAME": "Release Scope Test",
            "GIT_AUTHOR_EMAIL": "t" + "@" + "example.com",
            "GIT_COMMITTER_NAME": "Release Scope Test",
            "GIT_COMMITTER_EMAIL": "t" + "@" + "example.com",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
        }
        self.git("init", "-q", "-b", "main")
        self.git("config", "commit.gpgsign", "false")

    def git(self, *args: str) -> str:
        return subprocess.run(
            ["git", *args],
            cwd=self.root,
            env=self.env,
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()

    def write_version_files(self, version: str, *, extra_file: tuple[str, str] | None = None) -> str:
        (self.root / "Cargo.toml").write_text(
            f'[package]\nname = "symforge"\nversion = "{version}"\n', encoding="utf-8"
        )
        manifest = self.root / ".github" / ".release-please-manifest.json"
        manifest.parent.mkdir(parents=True, exist_ok=True)
        manifest.write_text(json.dumps({".": version}) + "\n", encoding="utf-8")
        (self.root / "CHANGELOG.md").write_text(f"## {version}\n", encoding="utf-8")
        if extra_file is not None:
            target = self.root / extra_file[0]
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(extra_file[1], encoding="utf-8")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", f"chore(main): release {version}")
        return self.git("rev-parse", "HEAD")

    @staticmethod
    def _full_verify_jobs(
        *,
        rust_tests: str = "success",
        verify_tools: str = "success",
        job_conclusion: str = "success",
    ) -> list[dict[str, object]]:
        return [
            {
                "name": "verify-release-ref",
                "conclusion": job_conclusion,
                "steps": [
                    {"name": "Run Rust tests", "conclusion": rust_tests},
                    {"name": "Verify tool correctness (both fixtures)", "conclusion": verify_tools},
                ],
            }
        ]

    @classmethod
    def _mock_api(
        cls,
        runs: list[dict[str, object]],
        jobs_by_run: dict[int, list[dict[str, object]]] | None = None,
    ):
        mapping = jobs_by_run if jobs_by_run is not None else {99: cls._full_verify_jobs()}

        def opener(req, timeout=20):  # noqa: ARG001
            url = req.full_url
            if "/actions/workflows/release.yml/runs?" in url:
                payload = {"workflow_runs": runs}
            elif "/actions/runs/" in url and url.endswith("/jobs?per_page=100"):
                run_id = int(url.split("/actions/runs/", 1)[1].split("/", 1)[0])
                payload = {"jobs": mapping.get(run_id, [])}
            else:
                raise AssertionError(f"unexpected URL: {url}")
            response = mock.MagicMock()
            response.__enter__.return_value = io.BytesIO(json.dumps(payload).encode("utf-8"))
            return response

        return opener

    def test_pure_version_bump_with_green_parent_release_skips(self) -> None:
        parent = self.write_version_files("1.0.0", extra_file=("src/lib.rs", "pub fn x() {}\n"))
        head = self.write_version_files("1.0.1")
        runs = [
            {
                "id": 99,
                "head_sha": parent,
                "conclusion": "success",
                "event": "push",
                "head_branch": "main",
            }
        ]
        with mock.patch("urllib.request.urlopen", side_effect=self._mock_api(runs)) as urlopen:
            ok, reason = release_scope.verified_version_bump(
                self.root,
                head,
                repository="special-place-ai-heaven/symforge",
                auth="tok",
            )
        self.assertTrue(ok, reason)
        self.assertIn("only the release version moved (1.0.0 -> 1.0.1)", reason)
        self.assertIn(parent, reason)
        urls = [call.args[0].full_url for call in urlopen.call_args_list]
        self.assertEqual(
            urls,
            [
                "https://api.github.com/repos/special-place-ai-heaven/symforge/actions/workflows/release.yml/runs?branch=main&event=push&status=success&per_page=10",
                "https://api.github.com/repos/special-place-ai-heaven/symforge/actions/runs/99/jobs?per_page=100",
            ],
        )

    def test_parent_release_that_skipped_full_verify_keeps_full_verify(self) -> None:
        parent = self.write_version_files("1.0.0", extra_file=("src/lib.rs", "pub fn x() {}\n"))
        head = self.write_version_files("1.0.1")
        runs = [{"id": 99, "head_sha": parent, "conclusion": "success", "event": "push", "head_branch": "main"}]
        for jobs in (
            self._full_verify_jobs(rust_tests="skipped", verify_tools="skipped"),
            self._full_verify_jobs(rust_tests="success", verify_tools="skipped"),
            self._full_verify_jobs(rust_tests="skipped", verify_tools="success"),
            self._full_verify_jobs(job_conclusion="failure"),
            [],
        ):
            with self.subTest(jobs=jobs):
                with mock.patch("urllib.request.urlopen", side_effect=self._mock_api(runs, {99: jobs})):
                    ok, reason = release_scope.verified_version_bump(
                        self.root,
                        head,
                        repository="special-place-ai-heaven/symforge",
                        auth="tok",
                    )
                self.assertFalse(ok)
                self.assertIn("without running full_verify", reason)

    def test_two_parent_no_ff_merge_commit_and_current_run_id_exclusion(self) -> None:
        parent = self.write_version_files("1.0.0", extra_file=("src/lib.rs", "pub fn x() {}\n"))
        self.git("checkout", "-q", "-b", "release-please--branches--main")
        self.write_version_files("1.0.1")
        self.git("checkout", "-q", "main")
        self.git("merge", "-q", "--no-ff", "-m", "chore(main): release 1.0.1", "release-please--branches--main")
        merge_head = self.git("rev-parse", "HEAD")
        self.assertEqual(release_scope.first_parent(self.root, merge_head), parent)

        runs = [{"id": 99, "head_sha": parent, "conclusion": "success", "event": "push", "head_branch": "main"}]
        with mock.patch("urllib.request.urlopen", side_effect=self._mock_api(runs)):
            excluded, _ = release_scope.verified_version_bump(
                self.root,
                merge_head,
                repository="special-place-ai-heaven/symforge",
                auth="tok",
                current_run_id="99",
            )
            accepted, _ = release_scope.verified_version_bump(
                self.root,
                merge_head,
                repository="special-place-ai-heaven/symforge",
                auth="tok",
                current_run_id="100",
            )
        self.assertFalse(excluded)
        self.assertTrue(accepted)

        # Poisoned second parent carrying a code modification alongside the bump must run full_verify.
        self.git("checkout", "-q", "-b", "poisoned-release")
        self.write_version_files("1.0.2", extra_file=("src/lib.rs", "pub fn poisoned() {}\n"))
        self.git("checkout", "-q", "main")
        self.git("merge", "-q", "--no-ff", "-m", "chore(main): release 1.0.2", "poisoned-release")
        poisoned_merge = self.git("rev-parse", "HEAD")
        runs.append(
            {"id": 100, "head_sha": merge_head, "conclusion": "success", "event": "push", "head_branch": "main"}
        )
        with mock.patch("urllib.request.urlopen", side_effect=self._mock_api(runs)) as urlopen:
            ok, reason = release_scope.verified_version_bump(
                self.root,
                poisoned_merge,
                repository="special-place-ai-heaven/symforge",
                auth="tok",
            )
        self.assertFalse(ok)
        self.assertIn("not a pure version bump", reason)
        urlopen.assert_not_called()

    def test_code_change_alongside_version_bump_keeps_full_verify(self) -> None:
        parent = self.write_version_files("1.0.0", extra_file=("src/lib.rs", "pub fn x() {}\n"))
        head = self.write_version_files("1.0.1", extra_file=("src/lib.rs", "pub fn y() {}\n"))
        runs = [{"id": 99, "head_sha": parent, "conclusion": "success", "event": "push", "head_branch": "main"}]
        with mock.patch("urllib.request.urlopen", side_effect=self._mock_api(runs)) as urlopen:
            ok, reason = release_scope.verified_version_bump(
                self.root,
                head,
                repository="special-place-ai-heaven/symforge",
                auth="tok",
            )
        self.assertFalse(ok)
        self.assertIn("not a pure version bump", reason)
        urlopen.assert_not_called()

    def test_missing_or_failed_parent_release_run_keeps_full_verify(self) -> None:
        parent = self.write_version_files("1.0.0", extra_file=("src/lib.rs", "pub fn x() {}\n"))
        head = self.write_version_files("1.0.1")
        for runs in (
            [],
            [{"id": 99, "head_sha": parent, "conclusion": "failure", "event": "push", "head_branch": "main"}],
            [{"id": 99, "head_sha": parent, "conclusion": "success", "event": "workflow_dispatch", "head_branch": "main"}],
            [{"id": 99, "head_sha": "a" * 40, "conclusion": "success", "event": "push", "head_branch": "main"}],
        ):
            with self.subTest(runs=runs):
                with mock.patch("urllib.request.urlopen", side_effect=self._mock_api(runs)):
                    ok, _ = release_scope.verified_version_bump(
                        self.root,
                        head,
                        repository="special-place-ai-heaven/symforge",
                        auth="tok",
                    )
                self.assertFalse(ok)

    def test_missing_auth_or_api_error_fails_closed(self) -> None:
        self.write_version_files("1.0.0", extra_file=("src/lib.rs", "pub fn x() {}\n"))
        head = self.write_version_files("1.0.1")
        ok, _ = release_scope.verified_version_bump(
            self.root, head, repository="special-place-ai-heaven/symforge", auth=""
        )
        self.assertFalse(ok)
        with mock.patch("urllib.request.urlopen", side_effect=urllib.error.URLError("boom")):
            ok, _ = release_scope.verified_version_bump(
                self.root, head, repository="special-place-ai-heaven/symforge", auth="tok"
            )
        self.assertFalse(ok)

if __name__ == "__main__":
    unittest.main()
