"""Regression tests for the order of the release workflow's jobs.

Run with: python3 -m unittest discover -s .github/scripts -p 'test_*.py'
The workflow file is read as text.
"""

from pathlib import Path
import re
import unittest

RELEASE = Path(__file__).resolve().parents[1] / "workflows" / "release.yml"


def needs(source):
    """Each job's `needs`, from the workflow's text."""
    jobs = source.split("\njobs:\n", 1)[1]
    found = {}
    for block in re.split(r"(?m)^  (?=[\w-]+:\n)", jobs):
        name = block.split(":", 1)[0].strip()
        if not name:
            continue
        match = re.search(r"(?m)^    needs: (\[[^\]]*\]|[\w-]+)$", block)
        found[name] = (
            [n.strip() for n in match.group(1).strip("[]").split(",")] if match else []
        )
    return found


class ReleaseOrderTests(unittest.TestCase):
    def setUp(self):
        self.needs = needs(RELEASE.read_text(encoding="utf-8"))

    def test_the_server_image_waits_for_the_agent_image(self):
        # A failed agent build must publish no server image, and so never
        # move its `latest`: the dashboard names the agent image of the
        # server's version.
        self.assertIn("agent-image", self.needs["image"])
        self.assertIn("binaries", self.needs["image"])
        self.assertIn("binaries", self.needs["agent-image"])
        self.assertNotIn("image", self.needs["agent-image"])

    def test_the_release_waits_for_both_images(self):
        self.assertTrue({"binaries", "image", "agent-image"} <= set(self.needs["publish"]))


if __name__ == "__main__":
    unittest.main()
