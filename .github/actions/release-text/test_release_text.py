import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import release_notes_tool as rn
import release_text as rt

REPO = "Blockfield/Blockfield-Launcher"
TAG = "launcher-v2.1.4"
PREVIOUS = "launcher-v2.1.3"


class LauncherRelease(unittest.TestCase):
    def setUp(self):
        self.out = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.dict(os.environ, {}, clear=True))
        self.enterContext(patch.object(rt, "annotate"))
        commits = [{"commit": {"message": f"Fix (#{n})"}} for n in (7, 8)]
        self.responses = {
            "releases": [[{"tag_name": PREVIOUS, "draft": False}]],
            f"git/ref/tags/{PREVIOUS}": {},
            f"compare/{PREVIOUS}...{TAG}": [{"commits": commits}],
            "pulls/7": {"title": "Resume downloads", "merged_at": "2026-10-01"},
            "pulls/8": {"title": "Unmerged change", "merged_at": None},
            "pulls/7/commits": [],
            "pulls/8/commits": [],
        }
        self.enterContext(patch("subprocess.check_output", self.github))
        self.tokens = {}
        self.chat = self.enterContext(patch.object(rt, "chat"))

    def github(self, command, *, env=None, **kwargs):
        path = command[-1].removeprefix(f"repos/{REPO}/").split("?")[0]
        env = os.environ if env is None else env
        self.tokens[path] = (env.get("GH_TOKEN"), env.get("GITHUB_TOKEN"))
        return json.dumps(self.responses[path])

    def generate(self, *args):
        rt.main(
            [
                "release",
                "--repository",
                REPO,
                "--version",
                TAG,
                "--kind",
                "launcher",
                "--server-repository",
                "none",
                "--out-dir",
                str(self.out),
                *args,
            ]
        )
        path = self.out / "release-notes.md"
        self.assertEqual(rn.check(path, REPO, TAG, "launcher"), [])
        self.assertTrue(rn.check(path, REPO, PREVIOUS, "launcher"))
        self.assertFalse((self.out / "announcement.json").exists())
        return path.read_text(encoding="utf-8")

    def test_rejected_model_output_falls_back_to_publishable_pr_titles(self):
        os.environ["OPENROUTER_API_KEY"] = "test"
        self.chat.return_value = '{"release_notes": {"brief": "incomplete"}}'
        self.responses["pulls/8"]["title"] = "See https://example.org/private"
        with patch("time.sleep"):
            notes = self.generate("--model", "test")
        self.chat.assert_called()
        self.assertIn("Resume downloads", notes)
        self.assertNotIn("incomplete", notes)
        self.assertNotIn("example.org", notes)

    def test_long_player_list_is_sent_back_and_shortened(self):
        os.environ["OPENROUTER_API_KEY"] = "test"
        short = ["- Загрузка продолжается после обрыва связи."] * 6

        def answer(items):
            sections = {key: "Лаунчер удобнее." for key, _ in rt.SECTIONS}
            return json.dumps(
                {"release_notes": {**sections, "players": "\n".join(items)}}
            )

        self.chat.side_effect = [
            answer([*short, "- Лишний пункт."]),
            answer(["- " + "слово " * 40]),
            answer(short),
        ]
        with patch("time.sleep"):
            notes = self.generate("--model", "test")
        self.assertEqual(self.chat.call_count, 3)
        self.assertEqual(notes.count(short[0]), 6)
        self.assertNotIn("Лишний пункт", notes)

    def test_backfill_uses_source_credentials_and_excludes_unmerged_prs(self):
        os.environ.update(GH_TOKEN="release", SOURCE_GH_TOKEN="source")
        self.responses["releases"] = []
        notes = self.generate("--backfill", "--previous", PREVIOUS)
        self.chat.assert_not_called()
        self.assertIn("backfilled: true", notes)
        self.assertIn("Resume downloads", notes)
        self.assertNotIn("Unmerged change", notes)
        self.assertEqual(self.tokens.pop("releases"), ("release", None))
        self.assertIn("pulls/8", self.tokens)
        self.assertEqual(set(self.tokens.values()), {("source", "source")})


class Announcement(unittest.TestCase):
    def test_final_attempt_still_rejects_external_links(self):
        facts = {"version": "v2.1.4", "pins": [], "pull_requests": []}
        announcement = {
            "title": "Blockfield v2.1.4",
            "summary": "Загрузка продолжается после обрыва связи.",
        }
        self.assertEqual(rt.validate_announcement(announcement, facts)[1], [])
        announcement["summary"] += " https://example.org/download"
        self.assertTrue(rt.validate_announcement(announcement, facts, final=True)[1])
