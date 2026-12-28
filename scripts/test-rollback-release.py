import importlib.util
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

spec = importlib.util.spec_from_file_location(
    "rollback", Path(__file__).with_name("rollback-release.py")
)
rollback = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rollback)


class RollbackReleaseTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / "native" / "app").mkdir(parents=True)

    def test_clients_move_forward_to_the_rollback_and_stop_there(self):
        for installed, available in (
            ("2.0.1", True),
            ("2.0.2", True),
            ("2.0.3", False),
            ("2.0.4", False),
        ):
            with self.subTest(installed=installed):
                self.assertEqual(
                    rollback.update_available(installed, "2.0.3"), available
                )

    def test_plan_rejects_non_rollback_ordering(self):
        for good, bad, new in (
            ("2.0.2", "2.0.1", "2.0.3"),
            ("2.0.1", "2.0.3", "2.0.2"),
            ("2.0.1", "2.0.2", "2.0.2"),
            ("2.0.1", "2.0.1", "2.0.2"),
        ):
            with (
                self.subTest(good=good, bad=bad, new=new),
                self.assertRaises(ValueError),
            ):
                rollback.plan_rollback(good, bad, new)

    def test_plan_rejects_non_versions(self):
        with self.assertRaises(ValueError):
            rollback.plan_rollback("2.0.1", "2.0.2", "next")

    def test_apply_bumps_native_version_file(self):
        root = self.root
        (root / "native/app/Cargo.toml").write_text(
            '[package]\nname = "blockfield-native"\nversion = "2.0.1"\n'
        )
        changed = rollback.apply_version(root, "2.0.1", "2.0.3")
        self.assertEqual(changed, ["native/app/Cargo.toml"])
        current = rollback.read_current_versions(root)
        self.assertEqual(set(current.values()), {"2.0.3"})

    def test_apply_bumps_legacy_tauri_files_when_present(self):
        root = self.root
        (root / "src-tauri").mkdir()
        (root / "package.json").write_text(json.dumps({"version": "2.0.0"}) + "\n")
        (root / "src-tauri/Cargo.toml").write_text('[package]\nversion = "2.0.0"\n')
        (root / "src-tauri/tauri.conf.json").write_text(
            json.dumps({"version": "2.0.0"}) + "\n"
        )
        (root / "native/app/Cargo.toml").write_text(
            '[package]\nname = "blockfield-native"\nversion = "2.0.0"\n'
        )
        changed = rollback.apply_version(root, "2.0.0", "2.0.2")
        self.assertEqual(
            changed,
            sorted((*rollback.VERSION_FILES, *rollback.OPTIONAL_VERSION_FILES)),
        )
        current = rollback.read_current_versions(root)
        self.assertEqual(set(current.values()), {"2.0.2"})

    def test_apply_refuses_disagreeing_versions(self):
        root = self.root
        (root / "package.json").write_text(json.dumps({"version": "2.0.0"}) + "\n")
        (root / "native/app/Cargo.toml").write_text('[package]\nversion = "2.0.1"\n')
        with self.assertRaisesRegex(ValueError, "disagree"):
            rollback.apply_version(root, "2.0.0", "2.0.2")

    def test_apply_refuses_tree_at_bad_version(self):
        root = self.root
        (root / "native/app/Cargo.toml").write_text('[package]\nversion = "2.0.2"\n')
        with self.assertRaisesRegex(ValueError, "not the good version"):
            rollback.apply_version(root, "2.0.1", "2.0.3")
        self.assertEqual(set(rollback.read_current_versions(root).values()), {"2.0.2"})

    def test_dry_run_prints_steps_without_touching_files(self):
        script = Path(__file__).with_name("rollback-release.py")
        proc = subprocess.run(
            [
                sys.executable,
                str(script),
                "--good",
                "2.0.1",
                "--bad",
                "2.0.2",
                "--new",
                "2.0.3",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("rollback/launcher-v2.0.3", proc.stdout)
        self.assertIn("launcher-v2.0.1", proc.stdout)


@unittest.skipUnless(shutil.which("git"), "rollback recipe test needs git")
class RollbackRecipeRepoTests(unittest.TestCase):
    """End-to-end recipe checks on a scratch git repo (good tag + bad commit)."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self._git("init", "-q", "-b", "main", ".")
        self._git("config", "user.email", "rollback-test@example.com")
        self._git("config", "user.name", "rollback-test")
        (self.root / "native" / "app").mkdir(parents=True)
        self._write_versions("2.0.1")
        (self.root / "keep.txt").write_text("good\n")
        self._git("add", "-A")
        self._git("commit", "-qm", "good release")
        self._git("tag", "launcher-v2.0.1")
        self._write_versions("2.0.2")
        (self.root / "keep.txt").write_text("good\nbad\n")
        (self.root / "bad-feature.txt").write_text("bad\n")
        self._git("add", "-A")
        self._git("commit", "-qm", "bad release")
        self._git("tag", "launcher-v2.0.2")

    def _git(self, *args):
        proc = subprocess.run(
            ["git", "-C", str(self.root), *args],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        return proc.stdout

    def _write_versions(self, version):
        (self.root / "native/app/Cargo.toml").write_text(
            f'[package]\nname = "blockfield-native"\nversion = "{version}"\n'
        )

    def test_new_recipe_preserves_tooling_added_after_good_tag(self):
        for path in rollback.PRESERVED_TOOLING:
            full = self.root / path
            full.parent.mkdir(parents=True, exist_ok=True)
            full.write_text(f"# rollback tooling placeholder: {path}\n")
        self._git("add", "-A")
        self._git("commit", "-qm", "add rollback tooling")
        self._git("checkout", "-qb", "rollback/launcher-v2.0.3", "main")
        proc = subprocess.run(
            ["git", "-C", str(self.root), *rollback.restore_args("2.0.1")],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        for path in rollback.PRESERVED_TOOLING:
            self.assertTrue((self.root / path).is_file(), path)
        rollback.apply_version(self.root, "2.0.1", "2.0.3")
        self._git("commit", "-qam", "rollback to 2.0.1 code as v2.0.3")
        self.assertFalse((self.root / "bad-feature.txt").exists())
        self.assertEqual(
            rollback.verify_rollback_tree(self.root, "2.0.1"),
            sorted(set(rollback.VERSION_FILES) | set(rollback.PRESERVED_TOOLING)),
        )

    def test_verify_refuses_tree_carrying_bad_code(self):
        with self.assertRaisesRegex(ValueError, "bad-feature.txt"):
            rollback.verify_rollback_tree(self.root, "2.0.1")


if __name__ == "__main__":
    unittest.main()
