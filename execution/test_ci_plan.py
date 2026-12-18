"""The CI plan: who may use self-hosted runners, and when heavy jobs may skip."""

from __future__ import annotations

import unittest
from unittest import mock

import ci_plan

REPO = "owner/symforge"
TOML_OLD = '[package]\nname = "symforge"\nkeywords = ["a"]\nversion = "1.2.3"\n\n[dependencies]\nfoo = "1"\n'
TOML_NEW = TOML_OLD.replace("1.2.3", "1.2.4")


def never_referenced(_path: str) -> bool:
    return False


def readers(old: dict[str, str], new: dict[str, str]):
    return old.get, new.get


class RunnerChoice(unittest.TestCase):
    def choose(self, event="push", head=REPO, labels=(), setting="", online=None, actor="", head_ref="", ref_name=""):
        return ci_plan.choose_runners(event, head, REPO, list(labels), setting, online or {}, actor, head_ref, ref_name)

    def test_trusted_events_default_to_self_hosted(self):
        chosen = self.choose()
        self.assertEqual(chosen["linux"][0], ci_plan.SELF_HOSTED["linux"])

    def test_windows_always_uses_hosted(self):
        for event in ("push", "pull_request", "schedule", "workflow_dispatch"):
            for online in (True, False, None):
                with self.subTest(event=event, online=online):
                    windows = self.choose(event=event, online={"linux": True, "windows": online})["windows"]
                    self.assertEqual(windows, ("windows-latest", "Windows jobs always use GitHub-hosted runners"))

    def test_fork_pull_requests_never_reach_self_hosted(self):
        for online in ({"linux": True, "windows": True}, {"linux": False}, {}):
            for head in ("someone/symforge", ""):
                chosen = self.choose(event="pull_request", head=head, online=online)
                self.assertEqual(chosen["linux"][0], "ubuntu-latest")
                self.assertEqual(chosen["windows"][0], "windows-latest")

    def test_dependabot_never_reaches_self_hosted(self):
        for online in ({"linux": True, "windows": True}, {"linux": False}, {}):
            for chosen in (
                self.choose(event="pull_request", actor="dependabot[bot]", online=online),
                self.choose(event="pull_request", head_ref="dependabot/cargo/serde-1.0.300", online=online),
                self.choose(event="workflow_dispatch", ref_name="dependabot/cargo/serde-1.0.300", online=online),
                self.choose(event="push", ref_name="dependabot/github_actions/x-2", online=online),
            ):
                self.assertEqual(chosen["linux"][0], "ubuntu-latest")
                self.assertEqual(chosen["windows"][0], "windows-latest")

    def test_label_and_variable_switches_choose_hosted(self):
        for online in ({"linux": True}, {"linux": False}, {}):
            with self.subTest(online=online):
                self.assertEqual(
                    self.choose(event="pull_request", labels=["ci-hosted"], online=online)["linux"][0],
                    "ubuntu-latest",
                )
                self.assertEqual(self.choose(setting="hosted", online=online)["linux"][0], "ubuntu-latest")
                self.assertEqual(self.choose(setting=" HOSTED-LINUX ", online=online)["linux"][0], "ubuntu-latest")
                only_windows = self.choose(setting="hosted-windows", online=online)
                self.assertEqual(only_windows["windows"][0], "windows-latest")
                self.assertEqual(only_windows["linux"][0], ci_plan.SELF_HOSTED["linux"])

    def test_trusted_linux_queues_for_busy_or_offline_self_hosted_pool(self):
        labels = [{"name": label} for label in ("self-hosted", "Linux", "X64", "fresh")]
        for runner_state in (
            [{"status": "online", "busy": True, "labels": labels} for _ in range(12)],
            [{"status": "offline", "busy": False, "labels": labels} for _ in range(12)],
        ):
            with self.subTest(state=runner_state[0]["status"]):
                env = {"RUNNER_STATUS_TOKEN": "token", "REPOSITORY_OWNER": "owner", "REPOSITORY": REPO}
                with mock.patch.object(ci_plan, "api_get", return_value={"runners": runner_state}):
                    online, note = ci_plan.runner_status(env)
                self.assertEqual(online, {"linux": False})
                self.assertIn("runners API checked", note)
                for event in ("push", "pull_request", "schedule", "workflow_dispatch"):
                    chosen = self.choose(event=event, online=online)
                    self.assertEqual(chosen["linux"][0], ci_plan.SELF_HOSTED["linux"])
                    self.assertEqual(chosen["windows"][0], "windows-latest")

    def test_non_pull_request_events_render_labels_as_null(self):
        for event in ("push", "schedule", "workflow_dispatch"):
            self.assertEqual(ci_plan.pull_request_labels({"EVENT_NAME": event, "PR_LABELS": "null"}), [])

    def test_scheduled_runs_use_self_hosted_linux(self):
        chosen = self.choose(event="schedule", online={"linux": False})
        self.assertEqual(chosen["windows"][0], "windows-latest")
        self.assertEqual(chosen["linux"][0], ci_plan.SELF_HOSTED["linux"])


class CodeChanged(unittest.TestCase):
    def classify(self, files, old=None, new=None, referenced=never_referenced):
        read_old, read_new = readers(old or {}, new or {})
        return ci_plan.classify(files, read_old, read_new, referenced)[0]

    def test_release_please_bump_skips_heavy_jobs(self):
        old = {"Cargo.toml": TOML_OLD, "Cargo.lock": 'name = "symforge"\nversion = "1.2.3"\n',
               "npm/platforms/x/package.json": '{"version": "1.2.3"}'}
        new = {path: text.replace("1.2.3", "1.2.4") for path, text in old.items()}
        new["Cargo.toml"] = TOML_NEW
        files = [*old, "CHANGELOG.md"]
        self.assertFalse(self.classify(files, old, new))

    def test_dependency_change_in_version_files_is_code(self):
        old = {"Cargo.toml": TOML_OLD, "Cargo.lock": 'version = "1.2.3"\nversion = "0.9.0"\n'}
        new = {"Cargo.toml": TOML_NEW, "Cargo.lock": 'version = "1.2.4"\nversion = "0.9.1"\n'}
        self.assertTrue(self.classify(list(old), old, new))
        same = {"Cargo.toml": TOML_OLD.replace('foo = "1"', 'foo = "2"')}
        self.assertTrue(self.classify(["Cargo.toml"], {"Cargo.toml": TOML_OLD}, same))

    def test_dependency_pin_sharing_the_version_prefix_is_code(self):
        lock = 'name = "symforge"\nversion = "{0}"\nname = "dep"\nversion = "{1}"\n'
        old = {"Cargo.toml": TOML_OLD.replace("1.2.3", "11.18.1"), "Cargo.lock": lock.format("11.18.1", "11.18.10")}
        new = {"Cargo.toml": TOML_OLD.replace("1.2.3", "11.18.2"), "Cargo.lock": lock.format("11.18.2", "11.18.20")}
        self.assertTrue(self.classify(list(old), old, new))
        bump_only = dict(new, **{"Cargo.lock": new["Cargo.lock"].replace("11.18.20", "11.18.10")})
        self.assertFalse(self.classify(list(old), old, bump_only))

    def test_vendored_files_are_code(self):
        self.assertTrue(self.classify(["vendor/tree-sitter-scss/README.md"]))

    def test_documents_tests_read_are_code(self):
        self.assertFalse(self.classify(["docs/guide.md", "specs/030-x/plan.md"]))
        for path in ("README.md", "AGENTS.md", "specs/020-x/contract.md", "tests/fixtures/a.md", "src/x.rs"):
            self.assertTrue(self.classify([path]), path)
        self.assertTrue(self.classify(["docs/ci/known.md"], referenced=lambda path: True))
        self.assertTrue(self.classify([]))


if __name__ == "__main__":
    unittest.main()
