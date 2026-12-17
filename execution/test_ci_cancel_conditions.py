"""Guard CI's cancel-on-failure policy: PRs fail fast, nightly schedules report all."""

from __future__ import annotations

import re
import unittest
from pathlib import Path

WORKFLOW = Path(__file__).resolve().parent.parent / ".github" / "workflows" / "ci.yml"
EXPECTED_CONDITION = (
    "${{ failure() && github.event_name != 'schedule' && "
    "!contains(github.event.pull_request.labels.*.name, 'ci-full') }}"
)
CANCEL_STEP_RE = re.compile(
    r"^      - name: Cancel run after failure\n        if: (.+)$",
    re.MULTILINE,
)


class CiCancelConditions(unittest.TestCase):
    def setUp(self) -> None:
        self.text = WORKFLOW.read_text(encoding="utf-8")
        self.conditions = [line.strip() for line in CANCEL_STEP_RE.findall(self.text)]

    def test_every_cancel_step_skips_only_scheduled_runs(self) -> None:
        self.assertEqual(len(self.conditions), 16, self.conditions)
        for condition in self.conditions:
            self.assertEqual(condition, EXPECTED_CONDITION)
            self.assertIn("failure()", condition)
            self.assertIn("github.event_name != 'schedule'", condition)
            self.assertIn("!contains(github.event.pull_request.labels.*.name, 'ci-full')", condition)

    def test_ci_result_aggregator_keeps_the_schedule_exemption(self) -> None:
        job = self.text.split("  ci-result:\n", 1)[1]
        self.assertIn("      - name: Cancel run after failure\n        if: " + EXPECTED_CONDITION, job)

    def test_concurrency_keeps_main_runs_and_schedules_uncancelled(self) -> None:
        self.assertIn(
            "  cancel-in-progress: ${{ github.ref != 'refs/heads/main' }}",
            self.text,
        )

    def test_policy_truth_table(self) -> None:
        # Mirrors the condition above: failure() && event != schedule && no ci-full label.
        def cancels(failed: bool, event: str, labels: tuple[str, ...]) -> bool:
            return failed and event != "schedule" and "ci-full" not in labels

        self.assertTrue(cancels(True, "pull_request", ()))
        self.assertFalse(cancels(True, "pull_request", ("ci-full",)))
        self.assertTrue(cancels(True, "push", ()))
        self.assertFalse(cancels(True, "schedule", ()))
        self.assertFalse(cancels(False, "pull_request", ()))


if __name__ == "__main__":
    unittest.main()
