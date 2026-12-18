"""Guard the release workflow's job conditions against a fail-open edit.

A job-level `if` containing no status check function is implicitly wrapped in
`success()`, which is false when any job in `needs` was skipped. The release
workflow's pre-activation gate is skipped by design, and that skip propagates
past `gate-release-ref` even though it survives via `always()`, so every job
below names a status function to stop inheriting it.

Naming a status function also discards the implicit `success()`. From then on,
adding an entry to that job's `needs` without also asserting its result lets the
job run when its new dependency FAILED. The `needs:` list and the `if:` line sit
two lines apart and are semantically decoupled, so review does not reliably catch
it. This test does.

Deliberately hand-parsed: PyYAML is not in the stdlib and the CI runners do not
install it, and a test that skips when its import fails is the same silent-pass
defect it exists to prevent.
"""

from __future__ import annotations

import http.server
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path

WORKFLOW = Path(__file__).resolve().parent.parent / ".github" / "workflows" / "release.yml"

STATUS_FUNCTIONS = ("success(", "failure(", "cancelled(", "always(")

# Jobs that legitimately keep the implicit success() wrap. Each is listed with
# why, so removing one is a deliberate act rather than an oversight.
IMPLICIT_SUCCESS_ALLOWED = {
    "resolve-release-ref": "root job, no needs",
    "verify-release-ref": "implicit success() over resolve-release-ref is what we want",
    "feature-020-v11-gate": "implicit success() plus the phase check; must not run if verification failed",
    "gate-release-ref": "always() by design; its result checks live in the step body",
}

# Strictly narrower, and deliberately NOT the set above: the only job allowed to
# name a status function without asserting its dependencies in the expression,
# because it asserts them in the step body instead. Reusing the wider set here
# would exempt any job that later grows a status function -- the exact fail-open
# this file exists to catch.
STEP_BODY_RESULT_CHECKS = {
    "gate-release-ref": "checks VERIFY_RESULT/FEATURE_GATE_RESULT in the step body",
}

JOB_RE = re.compile(r"^  ([A-Za-z0-9_-]+):\s*$")
NEEDS_ITEM_RE = re.compile(r"^      - ([A-Za-z0-9_-]+)\s*$")
IF_RE = re.compile(r"^    if:\s*(.+?)\s*$")


def parse_jobs(text: str) -> dict[str, dict[str, object]]:
    """Return {job_id: {"needs": [...], "if": str|None}} for release.yml."""
    jobs: dict[str, dict[str, object]] = {}
    current: str | None = None
    in_needs = False
    in_jobs = False
    for line in text.splitlines():
        if line.startswith("jobs:"):
            in_jobs = True
            continue
        if not in_jobs:
            continue
        # A non-indented key ends the jobs block.
        if line and not line.startswith(" ") and not line.startswith("#"):
            break
        job = JOB_RE.match(line)
        if job:
            current = job.group(1)
            jobs[current] = {"needs": [], "if": None}
            in_needs = False
            continue
        if current is None:
            continue
        if line.strip() == "needs:":
            in_needs = True
            continue
        if in_needs:
            item = NEEDS_ITEM_RE.match(line)
            if item:
                jobs[current]["needs"].append(item.group(1))  # type: ignore[union-attr]
                continue
            in_needs = False
        single = re.match(r"^    needs:\s*([A-Za-z0-9_-]+)\s*$", line)
        if single:
            jobs[current]["needs"] = [single.group(1)]
            continue
        condition = IF_RE.match(line)
        if condition:
            jobs[current]["if"] = condition.group(1)
    return jobs


class ReleaseWorkflowConditions(unittest.TestCase):
    def setUp(self) -> None:
        self.assertTrue(WORKFLOW.is_file(), f"missing {WORKFLOW}")
        self.jobs = parse_jobs(WORKFLOW.read_text(encoding="utf-8"))

    def test_parse_found_the_workflow_shape(self) -> None:
        """Fail loudly rather than vacuously if the hand parse stops matching."""
        self.assertGreaterEqual(len(self.jobs), 10, f"parsed only {sorted(self.jobs)}")
        for required in ("resolve-release-ref", "gate-release-ref", "prepare-release", "cargo-publish"):
            self.assertIn(required, self.jobs)
        self.assertEqual(self.jobs["verify-release-ref"]["needs"], ["resolve-release-ref"])
        self.assertGreaterEqual(len(self.jobs["cargo-publish"]["needs"]), 5)

    @staticmethod
    def _requires_success(condition: str, dependency: str) -> bool:
        """True only if the condition demands that dependency SUCCEEDED.

        Both reference forms are accepted. Matching the whole comparison matters:
        `needs.build.result != 'cancelled'` mentions the dependency but still
        permits `skipped` and `failure`.
        """
        return any(
            term in condition
            for term in (
                f"needs.{dependency}.result == 'success'",
                f"needs['{dependency}'].result == 'success'",
            )
        )

    def test_status_function_jobs_assert_every_dependency_succeeded(self) -> None:
        checked = 0
        for name, job in sorted(self.jobs.items()):
            condition = job["if"]
            if not isinstance(condition, str) or not any(f in condition for f in STATUS_FUNCTIONS):
                continue
            checked += 1
            if name in STEP_BODY_RESULT_CHECKS:
                continue
            for dependency in job["needs"]:  # type: ignore[union-attr]
                self.assertTrue(
                    self._requires_success(condition, dependency),
                    f"job {name!r} names a status function, which discards the implicit "
                    f"success(), but never requires needs.{dependency}.result == 'success' "
                    f"-- it will run when {dependency!r} fails",
                )
        self.assertGreaterEqual(
            checked, 6, "expected the six post-gate jobs to name a status function"
        )

    def test_conditions_never_reference_a_job_they_do_not_need(self) -> None:
        """A reference to a job absent from `needs` evaluates to null forever.

        `null == 'success'` is false, so the job never runs and nothing reports an
        error -- a permanent silent no-release, the same family as the skip bug in
        the opposite direction.
        """
        for name, job in sorted(self.jobs.items()):
            condition = job["if"]
            if not isinstance(condition, str):
                continue
            referenced = set(re.findall(r"needs\.([A-Za-z0-9_-]+)\.", condition))
            referenced |= set(re.findall(r"needs\['([A-Za-z0-9_-]+)'\]", condition))
            declared = set(job["needs"])  # type: ignore[arg-type]
            stray = sorted(referenced - declared)
            self.assertEqual(
                stray,
                [],
                f"job {name!r} references {stray} which are not in its needs; those "
                f"expressions evaluate to null and silently block the job forever",
            )

    def test_jobs_without_a_status_function_are_deliberate(self) -> None:
        for name, job in sorted(self.jobs.items()):
            condition = job["if"]
            if isinstance(condition, str) and any(f in condition for f in STATUS_FUNCTIONS):
                continue
            self.assertIn(
                name,
                IMPLICIT_SUCCESS_ALLOWED,
                f"job {name!r} relies on the implicit success() wrap; if anything it needs "
                f"is skipped it silently skips too. Add a status function plus explicit "
                f"result checks, or record why here.",
            )


FULL_VERIFY_CONDITION = "needs.resolve-release-ref.outputs.full_verify == 'true'"
FREE_DISK_CONDITION = "runner.environment == 'github-hosted' && " + FULL_VERIFY_CONDITION
SAVE_ZCCACHE_CONDITION = (
    "${{ !cancelled() && github.event_name == 'push' && github.ref == 'refs/heads/main' && "
    + FULL_VERIFY_CONDITION
    + " }}"
)
LIFECYCLE_CONDITION = "needs.resolve-release-ref.outputs.lifecycle_gate_active == 'true'"
HEAVY_STEPS = (
    "Install Rust toolchain (rust-toolchain.toml)",
    "Install nextest (prebuilt)",
    "Restore zccache",
    "Install and start zccache 1.15.6",
    "Clone phase0 golden-replay corpora",
    "Run Rust tests",
    "Smoke the observed-refresh benchmark (criterion --test mode)",
    "Build release binary on main pushes",
    "Build engine-only embed feature",
    "Run embed-feature lib tests",
    "Run embed parity and replay contracts",
    "Test npm package",
    "Install ripgrep (harness grep oracle)",
    "Verify tool correctness (both fixtures)",
)
FREE_DISK_STEP = "Free disk space for Rust builds"
SAVE_ZCCACHE_STEP = "Save zccache"
HEAVY_STEP_COUNT = 17
EVERY_PUSH_STEPS = (
    "uses:actions/checkout",
    "Report Rust build storage",
    "uses:actions/setup-python",
    "uses:actions/setup-node",
    "Test release-please recovery contracts",
    "Install GitHub CLI",
    "Validate commit subjects since last successful Release",
    "Validate manual run resolved tag commit subject",
    "Run version sync tests",
    "Check runner prerequisites and size build parallelism",
    "zccache stats and stop",
)
LIFECYCLE_EVIDENCE_STEPS = (
    "Verify Feature 020 V11 refreeze integrity",
    "Test and verify Feature 020 V11 lifecycle traceability",
    "Require code-owned Feature 020 V11 pre-approval evidence",
    "Upload code-owned Feature 020 V11 pre-approval evidence",
)
PUBLISHING_JOBS = ("build", "build-npm-package", "upload-release-assets", "cargo-publish", "npm-publish")
RELEASE_CREATED_TERM = "needs.prepare-release.outputs.release_created == 'true'"
PREPARE_RELEASE_TIMEOUT_MINUTES = 20
AUTO_MERGE_REFUSAL = (
    '          if [[ "$FULL_VERIFY" != "true" ]]; then\n'
    '            echo "::error::release-please opened a release PR on a push classified as unable to '
    'release, so the classification was wrong. The release PR stays open. Merging it by hand is safe: '
    'the release commit is fully verified before anything is published. Please report the misclassified '
    'commit."\n'
    "            exit 1\n"
    "          fi\n"
)
RETIRED_HELPER = "require_ci" + "_success"
STEP_START_RE = re.compile(r"^      - ")
STEP_NAME_RE = re.compile(r"^(?:      - |        )name:\s*(.+?)\s*$", re.M)
STEP_USES_RE = re.compile(r"^(?:      - |        )uses:\s*([^@\s]+)@", re.M)
STEP_ID_RE = re.compile(r"^(?:      - |        )id:\s*(.+?)\s*$", re.M)
STEP_IF_RE = re.compile(r"^        if:\s*(.+?)\s*$", re.M)


def job_block(text: str, name: str) -> str:
    lines = text.splitlines()
    start = lines.index(f"  {name}:")
    end = next(
        (i for i in range(start + 1, len(lines)) if JOB_RE.match(lines[i])),
        len(lines),
    )
    return "\n".join(lines[start:end])


def job_steps(block: str) -> list[str]:
    steps: list[list[str]] = []
    for line in block.splitlines():
        if STEP_START_RE.match(line):
            steps.append([line])
        elif steps and (line.startswith("        ") or not line.strip()):
            steps[-1].append(line)
        elif steps and line.startswith("      #"):
            continue
        elif steps:
            steps.append([])
    return ["\n".join(step) for step in steps if step]


def step_key(step: str) -> str:
    name = STEP_NAME_RE.search(step)
    if name:
        return name.group(1)
    uses = STEP_USES_RE.search(step)
    return f"uses:{uses.group(1)}" if uses else ""


def step_named(steps: list[str], name: str) -> str:
    found = [step for step in steps if step_key(step) == name]
    if len(found) != 1:
        raise AssertionError(f"expected exactly one step named {name!r}, found {len(found)}")
    return found[0]


def step_with_id(steps: list[str], step_id: str) -> str:
    found = [step for step in steps if (m := STEP_ID_RE.search(step)) and m.group(1) == step_id]
    if len(found) != 1:
        raise AssertionError(f"expected exactly one step with id {step_id!r}, found {len(found)}")
    return found[0]


def step_condition(step: str) -> str:
    match = STEP_IF_RE.search(step)
    return match.group(1) if match else ""


def run_script(step: str) -> str:
    lines = step.splitlines()
    start = lines.index("        run: |") + 1
    body = []
    for line in lines[start:]:
        if line and not line.startswith("          "):
            break
        body.append(line[10:])
    return "\n".join(body).rstrip() + "\n"


def expression_terms(condition: str) -> list[str]:
    inner = condition.strip()
    if inner.startswith("${{") and inner.endswith("}}"):
        inner = inner[3:-2].strip()
    return [term.strip() for term in inner.split("&&")]


class ReleaseVerifySkipsOnlyNonPublishingPushes(unittest.TestCase):
    def setUp(self) -> None:
        self.text = WORKFLOW.read_text(encoding="utf-8")
        self.verify_steps = job_steps(job_block(self.text, "verify-release-ref"))
        self.prepare_steps = job_steps(job_block(self.text, "prepare-release"))

    def test_resolve_exports_the_publish_scope(self) -> None:
        resolve = job_block(self.text, "resolve-release-ref")
        self.assertIn("      can_publish: ${{ steps.publish-scope.outputs.can_publish }}", resolve)
        self.assertIn("      full_verify: ${{ steps.publish-scope.outputs.full_verify }}", resolve)
        scope = step_with_id(job_steps(resolve), "publish-scope")
        self.assertIn("          WORKFLOW_EVENT: ${{ github.event_name }}\n", scope)
        self.assertNotIn("github.event_name", run_script(scope))

    def test_heavy_steps_carry_exactly_the_full_verify_condition(self) -> None:
        for name in HEAVY_STEPS:
            self.assertEqual(step_condition(step_named(self.verify_steps, name)), FULL_VERIFY_CONDITION, name)
        self.assertEqual(step_condition(step_named(self.verify_steps, FREE_DISK_STEP)), FREE_DISK_CONDITION)
        self.assertEqual(step_condition(step_named(self.verify_steps, SAVE_ZCCACHE_STEP)), SAVE_ZCCACHE_CONDITION)

    def test_every_verify_step_is_classified(self) -> None:
        heavy = 0
        lifecycle = []
        for step in self.verify_steps:
            key = step_key(step)
            condition = step_condition(step)
            if (
                condition == FULL_VERIFY_CONDITION
                or (key == FREE_DISK_STEP and condition == FREE_DISK_CONDITION)
                or (key == SAVE_ZCCACHE_STEP and condition == SAVE_ZCCACHE_CONDITION)
            ):
                heavy += 1
            elif condition == LIFECYCLE_CONDITION and key in LIFECYCLE_EVIDENCE_STEPS:
                lifecycle.append(key)
            elif key in EVERY_PUSH_STEPS and "full_verify" not in condition:
                continue
            else:
                self.fail(
                    "verify-release-ref step is neither an every-push step, nor gated exactly on "
                    f"full_verify, nor a lifecycle evidence step:\n{step}"
                )
        self.assertEqual(heavy, HEAVY_STEP_COUNT)
        self.assertEqual(sorted(lifecycle), sorted(LIFECYCLE_EVIDENCE_STEPS))

    def test_every_push_steps_still_run(self) -> None:
        for name in EVERY_PUSH_STEPS:
            if name.startswith("uses:"):
                continue
            self.assertNotIn("full_verify", step_condition(step_named(self.verify_steps, name)), name)
        for step in self.verify_steps:
            if "actions/checkout@" in step or "actions/setup-python@" in step:
                self.assertNotIn("full_verify", step)
        self.assertIn("check-push-range", step_named(self.verify_steps, EVERY_PUSH_STEPS[6]))

    def test_context_refuses_a_release_this_run_did_not_fully_verify(self) -> None:
        context = step_with_id(self.prepare_steps, "context")
        self.assertIn(
            "          RESOLVED_CAN_PUBLISH: ${{ needs.resolve-release-ref.outputs.can_publish }}",
            context,
        )
        guard = (
            '          if [[ "$RELEASE_READY" == "true" && "$RESOLVED_CAN_PUBLISH" != "true" ]]; then\n'
            '            echo "::error::This run skipped full verification but now resolves to a publishable release."\n'
            "            exit 1\n"
            "          fi\n"
        )
        self.assertEqual(context.count(guard), 1)
        output = 'echo "release_created=$RELEASE_READY"'
        self.assertEqual(context.count('echo "release_created='), 1)
        between = context[context.index(guard) + len(guard):context.index(output)]
        self.assertNotIn("RELEASE_READY=", between)

    def test_publishing_jobs_require_a_created_release(self) -> None:
        jobs = parse_jobs(self.text)
        for name in PUBLISHING_JOBS:
            condition = jobs[name]["if"]
            self.assertIsInstance(condition, str, name)
            self.assertNotIn("||", condition, name)
            self.assertIn(RELEASE_CREATED_TERM, expression_terms(condition), name)

    def test_auto_merge_refuses_a_run_that_skipped_verification(self) -> None:
        step = step_named(self.prepare_steps, "Auto-merge release PR")
        self.assertIn("          FULL_VERIFY: ${{ needs.resolve-release-ref.outputs.full_verify }}\n", step)
        self.assertNotIn("CI_LOOKUP_TOKEN", step)
        self.assertEqual(step.count(AUTO_MERGE_REFUSAL), 1)
        self.assertEqual(step.count("gh pr merge "), 1)
        refusal = AUTO_MERGE_REFUSAL.replace("\n          ", "\n")[10:]
        self.assertTrue(run_script(step).startswith("set -euo pipefail\n" + refusal))
        self.assertLess(step.index(AUTO_MERGE_REFUSAL), step.index("autorelease: pending"))
        self.assertLess(step.index(AUTO_MERGE_REFUSAL), step.index('gh pr merge "$PR"'))

    def test_prepare_release_keeps_its_original_timeout(self) -> None:
        block = job_block(self.text, "prepare-release")
        timeout = re.search(r"^    timeout-minutes:\s*([0-9]+)\s*$", block, re.M)
        self.assertIsNotNone(timeout)
        self.assertEqual(int(timeout.group(1)), PREPARE_RELEASE_TIMEOUT_MINUTES)

    def test_verify_release_ref_gets_90_minutes_on_hosted_and_custom_runners(self) -> None:
        block = job_block(self.text, "verify-release-ref")
        timeout = re.search(r"^    timeout-minutes:\s*(.+?)\s*$", block, re.M)
        self.assertIsNotNone(timeout)
        self.assertEqual(timeout.group(1), "90")
        self.assertNotIn("&& 90 || 45", block)
        gate = job_block(self.text, "gate-release-ref")
        self.assertIn("    permissions:\n      actions: read\n", gate)

    def test_the_ci_stand_in_is_gone(self) -> None:
        root = WORKFLOW.parent.parent.parent
        found = subprocess.run(
            ["git", "grep", "-l", "-F", RETIRED_HELPER], cwd=root, capture_output=True, check=False
        )
        self.assertIn(found.returncode, (0, 1), found.stderr)
        self.assertEqual(found.stdout.decode("utf-8").split(), [])
        self.assertFalse((root / "execution" / f"{RETIRED_HELPER}.py").exists())


class AutoMergeRefusalBehaviour(unittest.TestCase):
    def setUp(self) -> None:
        bash = find_bash()
        if bash is None:
            if os.name == "nt":
                self.skipTest("Git Bash is not available on this Windows host")
            self.fail("bash is required to exercise the auto-merge refusal")
        self.bash = bash
        refusal = AUTO_MERGE_REFUSAL.replace("\n          ", "\n")[10:]
        self.snippet = "set -euo pipefail\n" + refusal + "echo merged\n"

    def outcome(self, full_verify: str) -> subprocess.CompletedProcess[bytes]:
        env = {**os.environ, "FULL_VERIFY": full_verify}
        return subprocess.run([self.bash, "-c", self.snippet], env=env, capture_output=True)

    def test_fully_verified_run_reaches_the_merge(self) -> None:
        result = self.outcome("true")
        self.assertEqual(result.returncode, 0)
        self.assertIn(b"merged", result.stdout)

    def test_skipped_verification_stops_before_the_merge(self) -> None:
        for value in ("false", "", "TRUE"):
            with self.subTest(full_verify=value):
                result = self.outcome(value)
                self.assertEqual(result.returncode, 1)
                self.assertIn(b"classification was wrong", result.stdout)
                self.assertIn(b"The release PR stays open.", result.stdout)
                self.assertNotIn(b"merged", result.stdout)


class GateTimeoutMessageBehaviour(unittest.TestCase):
    def setUp(self) -> None:
        bash = find_bash()
        if bash is None:
            if os.name == "nt":
                self.skipTest("Git Bash is not available on this Windows host")
            self.fail("bash is required to exercise the gate timeout message")
        self.bash = bash
        text = WORKFLOW.read_text(encoding="utf-8")
        step = step_with_id(job_steps(job_block(text, "gate-release-ref")), "gate")
        self.script = run_script(step)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        bin_dir = self.root / "bin"
        bin_dir.mkdir()
        stub = bin_dir / "gh"
        stub.write_bytes(
            b"#!/usr/bin/env bash\n"
            b"set -u\n"
            b'if [[ -f "$STUB_DIR/fail_jobs" ]]; then exit 1; fi\n'
            b'case "$*" in\n'
            b'  *"/actions/runs/"*"/jobs?per_page=100")\n'
            b'    cat "$STUB_DIR/jobs.json"\n'
            b'    ;;\n'
            b'  *"/check-runs/"*"/annotations")\n'
            b'    if [[ -f "$STUB_DIR/fail_annotations" ]]; then exit 1; fi\n'
            b'    cat "$STUB_DIR/annotations.json"\n'
            b'    ;;\n'
            b'  *) exit 1 ;;\n'
            b'esac\n'
        )
        stub.chmod(0o755)
        self.env = {
            **{k: v for k, v in os.environ.items() if not k.startswith("GITHUB_")},
            "PATH": str(bin_dir) + os.pathsep + os.environ.get("PATH", ""),
            "STUB_DIR": self.root.as_posix(),
            "VERIFY_RESULT": "failure",
            "FEATURE_GATE_RESULT": "skipped",
            "LIFECYCLE_GATE_ACTIVE": "false",
            "RELEASE_REF": "a" * 40,
            "GH_TOKEN": "stub-token",
            "GITHUB_REPOSITORY": "special-place-ai-heaven/symforge",
            "GITHUB_RUN_ID": "12345",
        }

    def run_gate(
        self,
        jobs: dict[str, object],
        annotations: list[dict[str, object]],
        *,
        fail_jobs: bool = False,
        fail_annotations: bool = False,
    ) -> subprocess.CompletedProcess[bytes]:
        for marker in ("fail_jobs", "fail_annotations"):
            path = self.root / marker
            if path.exists():
                path.unlink()
        if fail_jobs:
            (self.root / "fail_jobs").write_text("", encoding="utf-8")
        if fail_annotations:
            (self.root / "fail_annotations").write_text("", encoding="utf-8")
        (self.root / "jobs.json").write_text(json.dumps(jobs), encoding="utf-8")
        (self.root / "annotations.json").write_text(json.dumps(annotations), encoding="utf-8")
        output = self.root / "github_output.txt"
        output.write_text("", encoding="utf-8")
        env = {**self.env, "GITHUB_OUTPUT": str(output)}
        return subprocess.run([self.bash, "-c", self.script], env=env, capture_output=True)

    def test_timeout_annotation_reports_no_check_reported_a_failure(self) -> None:
        result = self.run_gate(
            {"jobs": [{"name": "verify-release-ref", "id": 456}]},
            [{"message": "The job has exceeded the maximum execution time of 90m0s"}],
        )
        output = result.stdout.decode("utf-8", "replace")
        self.assertEqual(result.returncode, 1, output + result.stderr.decode("utf-8", "replace"))
        self.assertIn("ran out of time", output)
        self.assertIn("No check reported a failure", output)
        self.assertNotIn("Release verification did not succeed.", output)

    def test_ordinary_failure_missing_annotation_and_api_errors_keep_existing_message(self) -> None:
        jobs = {"jobs": [{"name": "verify-release-ref", "id": 456}]}
        cases = {
            "ordinary annotation": ([{"message": "Process completed with exit code 1."}], False, False),
            "missing annotation": ([], False, False),
            "failed jobs query": ([], True, False),
            "failed annotations query": (
                [{"message": "The job has exceeded the maximum execution time of 90m0s"}],
                False,
                True,
            ),
        }
        for name, (annotations, fail_jobs, fail_annotations) in cases.items():
            with self.subTest(case=name):
                result = self.run_gate(
                    jobs, annotations, fail_jobs=fail_jobs, fail_annotations=fail_annotations
                )
                output = result.stdout.decode("utf-8", "replace")
                self.assertEqual(
                    result.returncode, 1, output + result.stderr.decode("utf-8", "replace")
                )
                self.assertIn("Release verification did not succeed.", output)
                self.assertNotIn("ran out of time", output)
                self.assertNotIn("No check reported a failure", output)


def find_bash() -> str | None:
    if os.name != "nt":
        return shutil.which("bash")
    git = shutil.which("git")
    candidates = [Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "Git" / "bin" / "bash.exe"]
    if git:
        candidates.insert(0, Path(git).resolve().parent.parent / "bin" / "bash.exe")
    return next((str(c) for c in candidates if c.is_file()), None)


class PublishScopeScriptBehaviour(unittest.TestCase):
    def setUp(self) -> None:
        bash = find_bash()
        if bash is None:
            if os.name == "nt":
                self.skipTest("Git Bash is not available on this Windows host")
            self.fail("bash is required to exercise the publish-scope script")
        self.bash = bash
        text = WORKFLOW.read_text(encoding="utf-8")
        step = step_with_id(job_steps(job_block(text, "resolve-release-ref")), "publish-scope")
        self.script = run_script(step)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.repo = Path(self.tmp.name)
        self.env = {
            **{
                k: v
                for k, v in os.environ.items()
                if not k.startswith("GIT_") and not k.startswith("GITHUB_")
            },
            "GIT_AUTHOR_NAME": "t",
            "GIT_AUTHOR_EMAIL": "t" + "@" + "t",
            "GIT_COMMITTER_NAME": "t",
            "GIT_COMMITTER_EMAIL": "t" + "@" + "t",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "PATH": os.path.dirname(sys.executable) + os.pathsep + os.environ.get("PATH", ""),
        }
        (self.repo / "scope.sh").write_bytes(self.script.encode("utf-8"))
        exec_dir = WORKFLOW.parent.parent.parent / "execution"
        (self.repo / "execution").mkdir()
        for name in ("release_scope.py", "ci_plan.py"):
            helper = exec_dir / name
            if helper.is_file():
                (self.repo / "execution" / name).write_bytes(helper.read_bytes())
        self.git("init", "-q", "-b", "main")

    def git(self, *args: str) -> str:
        return subprocess.run(
            ["git", *args], cwd=self.repo, env=self.env, check=True, capture_output=True
        ).stdout.decode("utf-8").strip()

    def commit(self, version: str, message: str | None = None) -> str:
        manifest = self.repo / ".github" / ".release-please-manifest.json"
        manifest.parent.mkdir(exist_ok=True)
        manifest.write_bytes(json.dumps({".": version}).encode("utf-8"))
        self.git("add", ".github")
        self.git("commit", "-q", "--allow-empty", "-m", message or f"chore: {version}")
        return self.git("rev-parse", "HEAD")

    def scope(
        self,
        *,
        manual_tag: str = "",
        lifecycle: str = "false",
        event: str = "push",
        extra_env: dict[str, str] | None = None,
    ) -> dict[str, str]:
        output = self.repo / "out.txt"
        output.write_bytes(b"")
        env = {
            **self.env,
            "GITHUB_OUTPUT": str(output),
            "MANUAL_TAG": manual_tag,
            "LIFECYCLE_GATE_ACTIVE": lifecycle,
            "WORKFLOW_EVENT": event,
            "RELEASE_REF": self.git("rev-parse", "HEAD"),
            **(extra_env or {}),
        }
        subprocess.run([self.bash, "scope.sh"], cwd=self.repo, env=env, check=True, capture_output=True)
        pairs = output.read_bytes().decode("utf-8").split("\n")
        return dict(line.split("=", 1) for line in pairs if line)

    def test_missing_manifest_tag_can_publish(self) -> None:
        self.commit("1.0.0")
        self.assertEqual(self.scope(), {"can_publish": "true", "full_verify": "true"})

    def test_manifest_tag_on_head_can_publish(self) -> None:
        self.commit("1.0.0")
        self.git("tag", "v1.0.0")
        self.assertEqual(self.scope(), {"can_publish": "true", "full_verify": "true"})

    def test_manifest_tag_on_ancestor_cannot_publish(self) -> None:
        self.commit("1.0.0")
        self.git("tag", "v1.0.0")
        self.commit("1.0.0")
        self.assertEqual(self.scope(), {"can_publish": "false", "full_verify": "false"})

    def test_active_lifecycle_keeps_full_verification(self) -> None:
        self.commit("1.0.0")
        self.git("tag", "v1.0.0")
        self.commit("1.0.0")
        for lifecycle in ("true", ""):
            self.assertEqual(
                self.scope(lifecycle=lifecycle), {"can_publish": "false", "full_verify": "true"}
            )

    def test_manual_dispatch_forces_full_verification(self) -> None:
        self.commit("1.0.0")
        self.git("tag", "v1.0.0")
        self.commit("1.0.0")
        self.assertEqual(
            self.scope(event="workflow_dispatch"), {"can_publish": "false", "full_verify": "true"}
        )
        self.assertEqual(self.scope(event="push"), {"can_publish": "false", "full_verify": "false"})

    def tagged_then(self, *messages: str) -> dict[str, str]:
        self.commit("1.0.0")
        self.git("tag", "v1.0.0")
        for message in messages:
            self.commit("1.0.0", message)
        return self.scope()

    def test_only_never_releasing_commits_skip_verification(self) -> None:
        self.assertEqual(
            self.tagged_then("ci: a", "docs(readme): b", "chore: c", "test(x): d", "style: e", "build: f", "refactor: g"),
            {"can_publish": "false", "full_verify": "false"},
        )

    def test_a_releasable_commit_keeps_full_verification(self) -> None:
        for kind in ("fix", "feat", "perf", "revert", "deps"):
            with self.subTest(kind=kind):
                self.setUp()
                self.assertEqual(
                    self.tagged_then("ci: a", f"{kind}(x): b", "docs: c"),
                    {"can_publish": "false", "full_verify": "true"},
                )

    def test_breaking_or_release_as_commits_keep_full_verification(self) -> None:
        for message in (
            "chore!: x",
            "ci(scope)!: x",
            "chore: x\n\nBREAKING CHANGE: drops a flag",
            "docs: x\n\nBREAKING-CHANGE: drops a flag",
            "chore: x\n\nRelease-As: 13.0.0",
            "chore: x\n\nfix: a body paragraph release-please parses as its own commit",
        ):
            with self.subTest(message=message):
                self.setUp()
                self.assertEqual(
                    self.tagged_then("ci: a", message), {"can_publish": "false", "full_verify": "true"}
                )

    def test_unparsable_or_merge_commits_keep_full_verification(self) -> None:
        for message in ("Update readme", "Revert \"ci: a\"", "ci:missing space", "ci(): empty scope"):
            with self.subTest(message=message):
                self.setUp()
                self.assertEqual(self.tagged_then(message), {"can_publish": "false", "full_verify": "true"})
        self.setUp()
        self.commit("1.0.0")
        self.git("tag", "v1.0.0")
        self.git("checkout", "-q", "-b", "side")
        self.commit("1.0.0", "ci: side")
        self.git("checkout", "-q", "main")
        self.commit("1.0.0", "ci: main")
        self.git("merge", "-q", "--no-ff", "-m", "ci: merge side", "side")
        self.assertEqual(self.scope(), {"can_publish": "false", "full_verify": "true"})

    def test_manual_tag_can_publish(self) -> None:
        self.commit("1.0.0")
        self.git("tag", "v1.0.0")
        self.commit("1.0.0")
        self.assertEqual(self.scope(manual_tag="v1.0.0"), {"can_publish": "true", "full_verify": "true"})

    def test_unreadable_manifest_fails_the_step(self) -> None:
        self.commit("")
        with self.assertRaises(subprocess.CalledProcessError):
            self.scope()

    def _commit_cargo_version(self, version: str, *, code: str | None = None) -> str:
        (self.repo / "Cargo.toml").write_text(
            f'[package]\nname = "symforge"\nversion = "{version}"\n', encoding="utf-8"
        )
        manifest = self.repo / ".github" / ".release-please-manifest.json"
        manifest.parent.mkdir(exist_ok=True)
        manifest.write_bytes(json.dumps({".": version}).encode("utf-8"))
        if code is not None:
            src = self.repo / "src"
            src.mkdir(exist_ok=True)
            (src / "lib.rs").write_text(code, encoding="utf-8")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", f"chore(main): release {version}")
        return self.git("rev-parse", "HEAD")

    def test_verified_version_bump_skips_duplicate_full_verify_while_still_publishing(self) -> None:
        runs_payload: list[dict[str, object]] = []
        jobs_by_run: dict[int, list[dict[str, object]]] = {}

        def verify_jobs(step_conclusion: str) -> list[dict[str, object]]:
            return [
                {
                    "name": "verify-release-ref",
                    "conclusion": "success",
                    "steps": [
                        {"name": "Run Rust tests", "conclusion": step_conclusion},
                        {"name": "Verify tool correctness (both fixtures)", "conclusion": step_conclusion},
                    ],
                }
            ]

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                if "/actions/runs/" in self.path and "/jobs" in self.path:
                    run_id = int(self.path.split("/actions/runs/", 1)[1].split("/", 1)[0])
                    payload: dict[str, object] = {"jobs": jobs_by_run.get(run_id, [])}
                else:
                    payload = {"workflow_runs": runs_payload}
                body = json.dumps(payload).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args: object) -> None:
                pass

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()

        def cleanup() -> None:
            server.shutdown()
            thread.join(timeout=5)
            server.server_close()

        self.addCleanup(cleanup)
        gh_auth_key = "GITHUB_" + "TOKEN"
        api_env = {
            "GITHUB_API_URL": f"http://127.0.0.1:{server.server_port}",
            "GITHUB_REPOSITORY": "special-place-ai-heaven/symforge",
            gh_auth_key: "tok",
        }

        parent = self._commit_cargo_version("1.0.0", code="pub fn a() {}\n")
        self.git("tag", "v1.0.0")
        self._commit_cargo_version("1.0.1")

        # Parent has no successful Release push run yet -> keep full_verify=true.
        self.assertEqual(self.scope(extra_env=api_env), {"can_publish": "true", "full_verify": "true"})

        # Parent passed Release on main, but skipped full_verify -> keep full_verify=true.
        runs_payload.append(
            {"id": 42, "head_sha": parent, "conclusion": "success", "event": "push", "head_branch": "main"}
        )
        jobs_by_run[42] = verify_jobs("skipped")
        self.assertEqual(self.scope(extra_env=api_env), {"can_publish": "true", "full_verify": "true"})

        # Parent passed full_verify Release on main -> pure version bump skips duplicate full_verify, keeps can_publish=true.
        jobs_by_run[42] = verify_jobs("success")
        self.assertEqual(self.scope(extra_env=api_env), {"can_publish": "true", "full_verify": "false"})

        # Active lifecycle still forces full_verify=true.
        self.assertEqual(
            self.scope(lifecycle="true", extra_env=api_env),
            {"can_publish": "true", "full_verify": "true"},
        )

        # Any code change alongside a version bump forces full_verify=true even if its parent passed full_verify Release.
        parent2 = self.git("rev-parse", "HEAD")
        runs_payload.append(
            {"id": 43, "head_sha": parent2, "conclusion": "success", "event": "push", "head_branch": "main"}
        )
        jobs_by_run[43] = verify_jobs("success")
        self._commit_cargo_version("1.0.2", code="pub fn b() {}\n")
        self.assertEqual(self.scope(extra_env=api_env), {"can_publish": "true", "full_verify": "true"})

if __name__ == "__main__":
    unittest.main()
