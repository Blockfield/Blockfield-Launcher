"""Local Cargo queue: serialization across processes, bypasses and the job cap."""

import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

QUALITY = Path(__file__).resolve().parents[1] / "scripts" / "quality.py"

HOLDER = """
import importlib.util, sys, time
spec = importlib.util.spec_from_file_location("quality", sys.argv[1])
quality = importlib.util.module_from_spec(spec)
spec.loader.exec_module(quality)
with quality.cargo_slot(("cargo", *sys.argv[2:])):
    print("start", time.monotonic(), flush=True)
    time.sleep(0.5)
    print("end", time.monotonic(), flush=True)
"""


def load_quality():
    spec = importlib.util.spec_from_file_location("quality", QUALITY)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@unittest.skipIf(os.name == "nt", "the queue is POSIX-only")
class CargoSlotTest(unittest.TestCase):
    def intervals(self, *cargo_args, **extra_env):
        with tempfile.TemporaryDirectory() as runtime:
            env = {k: v for k, v in os.environ.items() if k != "CI"}
            env.update(XDG_RUNTIME_DIR=runtime, **extra_env)
            holders = [
                subprocess.Popen(
                    [sys.executable, "-c", HOLDER, str(QUALITY), *cargo_args],
                    env=env,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.DEVNULL,
                    text=True,
                )
                for _ in range(2)
            ]
            spans = []
            for holder in holders:
                output, _ = holder.communicate(timeout=30)
                self.assertEqual(holder.returncode, 0)
                spans.append([float(line.split()[1]) for line in output.splitlines()])
        return sorted(spans)

    def test_heavy_commands_run_one_at_a_time(self):
        first, second = self.intervals("test", "--workspace")
        self.assertGreaterEqual(second[0], first[1])

    def test_ci_and_light_commands_skip_the_lock_file(self):
        quality = load_quality()
        with tempfile.TemporaryDirectory() as runtime:
            for command, ci in (("fmt", ""), ("run", ""), ("test", "true")):
                with patch.dict(os.environ, XDG_RUNTIME_DIR=runtime, CI=ci):
                    with quality.cargo_slot(("cargo", command)):
                        self.assertFalse(quality.cargo_slot_path().exists())

    def test_job_cap_is_local_and_overridable(self):
        quality = load_quality()
        with patch.dict(os.environ, CI=""):
            os.environ.pop("CARGO_BUILD_JOBS", None)
            self.assertEqual(
                quality.command_env(("cargo", "test"))["CARGO_BUILD_JOBS"], "4"
            )
            self.assertNotIn("CARGO_BUILD_JOBS", quality.command_env(("git", "status")))
            os.environ["CARGO_BUILD_JOBS"] = "2"
            self.assertEqual(
                quality.command_env(("cargo", "test"))["CARGO_BUILD_JOBS"], "2"
            )
            os.environ.pop("CARGO_BUILD_JOBS")
            os.environ["CI"] = "true"
            self.assertNotIn("CARGO_BUILD_JOBS", quality.command_env(("cargo", "test")))

    def test_native_tests_are_incremental_only_locally(self):
        quality = load_quality()
        name = "CARGO_PROFILE_CI_TEST_INCREMENTAL"
        with patch.dict(os.environ, CI=""):
            os.environ.pop(name, None)
            self.assertEqual(quality.command_env(("cargo", "test"))[name], "true")
            os.environ[name] = "false"
            self.assertEqual(quality.command_env(("cargo", "test"))[name], "false")
            os.environ.pop(name)
            os.environ["CI"] = "true"
            self.assertNotIn(name, quality.command_env(("cargo", "test")))

    def test_sccache_is_shared_locally_only_when_installed(self):
        quality = load_quality()
        cargo = ("cargo", "test")
        with (
            patch.dict(os.environ, CI=""),
            patch.object(quality.shutil, "which", return_value="/bin/sccache") as which,
        ):
            os.environ.pop("RUSTC_WRAPPER", None)
            env = quality.command_env(cargo)
            self.assertEqual(env["RUSTC_WRAPPER"], "sccache")
            self.assertIn(
                "CARGO_MANIFEST_DIR", env["SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS"]
            )
            os.environ["RUSTC_WRAPPER"] = ""
            self.assertEqual(quality.command_env(cargo)["RUSTC_WRAPPER"], "")
            os.environ.pop("RUSTC_WRAPPER")
            which.return_value = None
            self.assertNotIn("RUSTC_WRAPPER", quality.command_env(cargo))
            which.return_value = "/bin/sccache"
            os.environ["CI"] = "true"
            self.assertNotIn("RUSTC_WRAPPER", quality.command_env(cargo))


if __name__ == "__main__":
    unittest.main()
