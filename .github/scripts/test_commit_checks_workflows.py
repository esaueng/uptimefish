"""Regression tests for the credential boundary of the commit-check workflows.

Run with: python3 -m unittest discover -s .github/scripts -p 'test_*.py'
No credentials are needed; the workflow files are read as text.
"""

from pathlib import Path
import re
import unittest

WORKFLOWS = Path(__file__).resolve().parents[1] / "workflows"
APP = WORKFLOWS / "commit-checks-app.yml"
PINNED = re.compile(r"uses: [\w.-]+/[\w./-]+@[0-9a-f]{40}(?: #|$)")


def text(path):
    return path.read_text(encoding="utf-8")


def triggers(source):
    return source.split("\npermissions:", 1)[0]


class AppWorkflowTests(unittest.TestCase):
    def test_runs_only_from_trusted_base_branch_events(self):
        events = triggers(text(APP))
        self.assertRegex(events, r"(?m)^  pull_request_target:\n    branches: \[main\]$")
        self.assertRegex(events, r"(?m)^  workflow_dispatch:$")
        # Branch-controlled events would run a PR's own copy with the App key.
        self.assertEqual(re.findall(r"(?m)^  (\w+):", events), ["pull_request_target", "workflow_dispatch"])

    def test_never_checks_out_or_runs_pull_request_code(self):
        source = text(APP)
        self.assertEqual(source.count("uses: actions/checkout@"), 1)
        self.assertIn("ref: ${{ github.workflow_sha }}", source)
        self.assertIn("persist-credentials: false", source)
        self.assertIn("sparse-checkout: .github/scripts", source)
        self.assertNotRegex(source, r"pull_request\.head\.(sha|ref)|github\.head_ref")
        self.assertNotIn("inputs.audit_head }}", source.split("jobs:", 1)[1])

    def test_publisher_token_is_checks_only_and_from_a_main_only_environment(self):
        source = text(APP)
        permissions = source.split("\npermissions:\n", 1)[1].split("\n\n", 1)[0]
        self.assertEqual(permissions.split(), ["contents:", "read", "pull-requests:", "read"])
        self.assertEqual(re.findall(r"[\w-]+:\s*write\b", source), ["permission-checks: write"])
        self.assertEqual(re.findall(r"permission-[\w-]+: \w+", source), ["permission-checks: write"])
        self.assertIn("environment: commit-checks", source)
        self.assertIn("github.ref == 'refs/heads/main'", source)
        self.assertNotRegex(source, r"(?m)^\s+(owner|repositories|skip-token-revoke):")
        for line in source.splitlines():
            if "uses:" in line:
                self.assertRegex(line.strip(), PINNED)
        self.assertEqual(re.findall(r"secrets\.\w+", source), ["secrets.HISTORY_PRIVACY_APP_PRIVATE_KEY"])
        self.assertIn("GH_TOKEN: ${{ steps.app.outputs.token }}", source)
        self.assertIn("GH_READ_TOKEN: ${{ github.token }}", source)

    def test_forks_need_an_exact_head_dispatch(self):
        condition = text(APP).split("    if: >-\n", 1)[1].split("\n    # ", 1)[0]
        self.assertIn("vars.HISTORY_PRIVACY_APP_CLIENT_ID != ''", condition)
        self.assertIn("github.event.pull_request.head.repo.id == github.event.repository.id", condition)
        self.assertIn("github.event.changes.base != null", condition)
        source = text(APP)
        self.assertRegex(source, r"audit_pr:\n\s+description: .*\n\s+required: true")
        self.assertRegex(source, r"audit_head:\n\s+description: .*\n\s+required: true")

    def test_job_name_is_not_a_required_context(self):
        names = re.findall(r"(?m)^    name: (\S+)$", text(APP))
        self.assertEqual(names, ["app-commit-checks"])


class TransitionTests(unittest.TestCase):
    def test_only_the_app_workflow_holds_credentials_or_write_access(self):
        for path in sorted(WORKFLOWS.glob("*.yml")):
            if path.name in (APP.name, "release.yml"):
                continue
            source = text(path)
            with self.subTest(path.name):
                self.assertNotIn("secrets.", source)
                self.assertNotRegex(source, r":\s*write\b")
                self.assertNotIn("environment:", source)

    def test_actions_checks_keep_the_required_names_until_the_ruleset_switch(self):
        for name, check in (("dco.yml", "dco"), ("commit-privacy.yml", "privacy")):
            source = text(WORKFLOWS / name)
            with self.subTest(name):
                self.assertIn("pull_request_target:", triggers(source))
                self.assertNotRegex(triggers(source), r"(?m)^  pull_request:")
                self.assertIn(f"commit_checks.py {check}\n", source)
                self.assertIn("GH_TOKEN: ${{ github.token }}", source)

    def test_only_the_app_workflow_publishes(self):
        publishers = [p.name for p in sorted(WORKFLOWS.glob("*.yml")) if "commit_checks.py publish" in text(p)]
        self.assertEqual(publishers, [APP.name])


if __name__ == "__main__":
    unittest.main()
