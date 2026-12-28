"""Run the repository's pinned checks with argument lists on every supported OS."""

import os
import shutil
import subprocess
import sys
import tempfile
from contextlib import contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
from toolchain import canonical_python, child_env, native, tool  # noqa: E402


def _git(root, *args):
    """git bound to this checkout's git dir.

    An invalid `.git` entry makes git fail instead of silently resolving to
    an outer repository (whose config we must never touch).
    """
    return ["git", f"--git-dir={root / '.git'}", *args]


def wire_hooks(root=ROOT, strict=False):
    """Point this checkout at the versioned hooks in `.githooks`.

    Wires only when git would run no other hooks here: core.hooksPath unset at
    every scope and no active hook in the hooks dir. Otherwise warns and leaves
    git alone. Returns True when `.githooks` is the hooks path afterwards.
    With strict, failing to read or write git config exits: `just setup`
    must not pass without the hooks (pre-push runs the secret scan).
    Notices go to stderr: callers capture the stdout of `quality.py run`.
    """
    if not (root / ".git").exists() or not (root / ".githooks").is_dir():
        return False

    def git(*args, check=False):
        return subprocess.run(
            _git(root, *args),
            cwd=root,
            env=child_env(),
            stdout=subprocess.PIPE,
            text=True,
            errors="replace",  # a non-UTF-8 hooksPath must not crash every just call
            check=check,
        )

    try:
        read = git("config", "--get", "core.hooksPath")
        # 1 = unset. Today git's later rev-parse fails on the same configs, but
        # strict setup must not rely on that.
        if read.returncode not in (0, 1):
            raise subprocess.CalledProcessError(read.returncode, read.args)
        current = read.stdout.strip()
        if current == ".githooks":
            return True
        if current:
            print(
                f"warning: keeping core.hooksPath {current!r}; "
                "versioned .githooks not wired",
                file=sys.stderr,
            )
            return False
        hooks = (
            root / git("rev-parse", "--git-path", "hooks", check=True).stdout.strip()
        )
        active = (
            sorted(p.name for p in hooks.iterdir() if not p.name.endswith(".sample"))
            if hooks.is_dir()
            else []
        )
        if active:
            print(
                f"warning: keeping active hooks {', '.join(active)} in {hooks}; "
                "versioned .githooks not wired",
                file=sys.stderr,
            )
            return False
        git("config", "--local", "core.hooksPath", ".githooks", check=True)
    except (OSError, subprocess.CalledProcessError) as error:
        if strict:
            raise SystemExit(
                f"just setup: cannot wire versioned hooks in {root}: {error}"
            )
        print(
            f"warning: cannot wire versioned hooks in {root}: {error}", file=sys.stderr
        )
        return False
    print(
        "commits and pushes now run the versioned .githooks (bypass: --no-verify)",
        file=sys.stderr,
    )
    return True


LOCAL_CARGO_JOBS = "4"
QUEUED_CARGO_COMMANDS = ("build", "check", "clippy", "test")
SCCACHE_ENV = {
    "RUSTC_WRAPPER": "sccache",
    "SCCACHE_BASEDIRS_GIT_ROOT": "true",
    "SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS": "CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH",
    "SCCACHE_CACHE_PROC_MACROS": "1",
    "SCCACHE_IGNORE_SERVER_IO_ERROR": "1",
}


def cargo_slot_path():
    """Lock file shared by every checkout of the current user."""
    directory = Path(os.environ.get("XDG_RUNTIME_DIR") or tempfile.gettempdir())
    return directory / f"blockfield-cargo-{os.getuid()}.lock"


@contextmanager
def cargo_slot(args):
    """Run one heavy Cargo command at a time across local worktrees.

    CI runners, Windows and lightweight Cargo commands skip the queue. The
    kernel releases the lock when this process exits, even after a crash.
    """
    if (
        os.name == "nt"
        or os.environ.get("CI")
        or str(args[0]) != "cargo"
        or not set(QUEUED_CARGO_COMMANDS) & set(map(str, args[1:2]))
    ):
        yield
        return
    import fcntl

    with cargo_slot_path().open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            print(
                "waiting for another worktree's Cargo command to finish",
                file=sys.stderr,
                flush=True,
            )
            fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def command_env(args):
    """Child environment for a command, tuned for local Cargo runs.

    Caps Cargo jobs, builds the ci-test profile incrementally and, when sccache
    is installed, shares compiled crates between worktrees. Explicit CARGO_BUILD_JOBS and RUSTC_WRAPPER values win;
    an empty RUSTC_WRAPPER turns the shared cache off.

    Crates that embed CARGO_MANIFEST_DIR are cached per worktree: tests resolve
    fixtures through it and must never read another checkout.
    """
    env = child_env()
    if str(args[0]) == "cargo" and not env.get("CI"):
        env.setdefault("CARGO_BUILD_JOBS", LOCAL_CARGO_JOBS)
        env.setdefault("CARGO_PROFILE_CI_TEST_INCREMENTAL", "true")
        if "RUSTC_WRAPPER" not in env and shutil.which("sccache", path=env["PATH"]):
            env.update(SCCACHE_ENV)
    return env


def run(*args, capture=False):
    name = str(args[0])
    if name in (
        "ruff",
        "shellcheck",
        "shfmt",
        "actionlint",
        "prettier",
        "just",
    ):
        executable = str(tool(name))
    elif name == "python":
        executable = str(canonical_python())
    else:
        executable = native(name)
    command = [
        executable,
        *(["-I", "-X", "utf8"] if name == "python" else []),
        *map(str, args[1:]),
    ]
    with cargo_slot(args):
        result = subprocess.run(
            command,
            cwd=ROOT,
            env=command_env(args),
            check=True,
            stdout=subprocess.PIPE if capture else None,
            text=True,
            shell=os.name == "nt"
            and Path(executable).suffix.lower() in (".bat", ".cmd"),
        )
    return result.stdout


def sources():
    tracked = run(
        "git",
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
        capture=True,
    )
    return sorted(
        {name for name in tracked.split("\0") if name and (ROOT / name).is_file()}
    )


def batches(files):
    batch, length = [], 0
    for name in files:
        size = len(name.encode("utf-16-le")) // 2 + 3
        if batch and length + size > 5000:
            yield batch
            batch, length = [], 0
        batch.append(name)
        length += size
    if batch:
        yield batch


def each(command, files):
    for batch in batches(files):
        run(*command, *batch)


def eol():
    output = run("git", "ls-files", "--eol", capture=True)
    bad = []
    for line in output.splitlines():
        fields = line.split("\t")
        if len(fields) != 4:
            continue
        index, _worktree, attr, path = fields
        if "attr/-text" in attr:
            continue  # stored byte-for-byte, Git never converts
        if index in ("i/crlf", "i/mixed") or path.lower().endswith((".bat", ".cmd")):
            bad.append(line.split("\t", 1)[1])
    if bad:
        raise SystemExit(
            "CRLF in the Git index or .bat/.cmd without -text:\n"
            + "\n".join(sorted(bad))
            + "\nFix with: git add --renormalize ."
        )


def lint(files):
    run("actionlint")
    each(["ruff", "check"], [f for f in files if f.endswith(".py")])
    each(["shellcheck", "--severity=error"], [f for f in files if f.endswith(".sh")])
    run("cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings")
    run("python", "scripts/check-i18n.py")


def formatting(files, write=False, rust=True, recipes=True):
    eol()
    each(
        ["ruff", "format", *([] if write else ["--check"])],
        [f for f in files if f.endswith(".py")],
    )
    each(
        ["shfmt", "-i", "4", "-ci", "-w" if write else "-d"],
        [f for f in files if f.endswith(".sh")],
    )
    if rust:
        run("cargo", "fmt", "--all", *([] if write else ["--", "--check"]))
    each(
        ["prettier", "--write" if write else "--check"],
        [
            f
            for f in files
            if f.endswith(".md")
            or (f.startswith(".github/") and f.endswith((".yml", ".yaml")))
        ],
    )
    if recipes:
        run("just", "--fmt", *([] if write else ["--check"]))


def staged_files():
    """Staged, still-present worktree files, repo-relative (empty outside commits)."""
    try:
        staged = run(
            "git",
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--diff-filter=ACMR",
            "--",
            capture=True,
        )
    except subprocess.CalledProcessError:
        return []
    return sorted({n for n in staged.split("\0") if n and (ROOT / n).is_file()})


def format_staged():
    """Format the staged files with the same pinned formatters `format-check`
    uses, and re-stage them. Files with unstaged edits are skipped with a
    warning (formatting the worktree copy would stage unreviewed hunks), so
    only fully staged files are re-added.

    Per-file writers (prettier, ruff, shfmt) run only on staged files;
    repo-wide steps (cargo fmt, just --fmt) run only when a file in their
    scope is staged. Repo-wide steps may reformat other worktree files of the
    same type, but those are never staged by this hook.
    """
    files = staged_files()
    if not files:
        return
    # Fail closed: if the worktree diff cannot be read, the hook must stop
    # the commit rather than risk staging unreviewed hunks.
    worktree = run(
        "git",
        "diff",
        "--name-only",
        "-z",
        "--",
        capture=True,
    )
    dirty = {n for n in worktree.split("\0") if n} & set(files)
    if dirty:
        print(
            "pre-commit: skipping partially staged files "
            "(format them after staging, or unstage first):\n"
            + "\n".join(f"  {n}" for n in sorted(dirty))
        )
        files = [f for f in files if f not in dirty]
        if not files:
            return
    formatting(
        files,
        write=True,
        rust=any(f.endswith((".rs", ".toml")) for f in files),
        recipes="justfile" in files,
    )
    run("git", "add", "--", *files)


def tests():
    for directory in ("tests", ".github/actions/release-text"):
        run(
            "python",
            "-m",
            "unittest",
            "discover",
            "-s",
            directory,
            "-p",
            "test_*.py",
            "-v",
        )
    run("cargo", "test", "--workspace", "--locked")
    run("python", "scripts/test-prepare-updater.py")
    run("python", "scripts/test-rollback-release.py")


def main():
    python = canonical_python()
    if Path(sys.executable).resolve() != python.resolve():
        raise SystemExit(
            subprocess.run(
                [str(python), "-I", "-X", "utf8", __file__, *sys.argv[1:]],
                env=child_env(),
            ).returncode
        )
    files = sources()
    mode = sys.argv[1]
    # Every just entry point wires the versioned hooks first, so a fresh
    # clone gets them on first use even when `just setup` never ran.
    # Only sets core.hooksPath when it is unset; never fails the command.
    wire_hooks()
    if mode == "run":
        run(*sys.argv[2:])
        return
    if mode == "setup":
        wire_hooks(strict=True)
        for name in ("ruff", "actionlint", "prettier", "shellcheck", "shfmt"):
            tool(name)
        return
    if mode in ("lint", "check"):
        lint(files)
    if mode in ("format-check", "check"):
        formatting(files)
    if mode == "format":
        formatting(files, write=True)
    if mode == "format-staged":
        format_staged()
        return
    if mode in ("test", "check"):
        tests()


if __name__ == "__main__":
    main()
