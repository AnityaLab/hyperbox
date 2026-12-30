#!/usr/bin/env python3
"""Tests of slot.py and disk_clean.py: `python3 tools/test_slots.py`.

They make their own repo, slots and build files in a temporary folder and start no build. The gate
runs them when one of these files changes (ci.py)."""
import contextlib
import fcntl
import io
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

import disk_clean
import slot
from disk_clean import HOUR

TOOLS = Path(__file__).resolve().parent


def git(*args, cwd):
    return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


class Repo(unittest.TestCase):
    """A repo with its origin and two slots without a branch, as `slot.py warm` leaves them."""

    free = 100e9  # the test must not depend on this machine's disk

    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        (self.root / "bin").mkdir()
        # No maintenance: git starts it in the background after a commit, and the slot is in use until it ends.
        config = self.root / "gitconfig"
        config.write_text("[user]\nname = Test\nemail = test@example.com\n[maintenance]\nauto = false\n")
        env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        env |= {"PATH": f"{self.root / 'bin'}:{env['PATH']}", "GIT_CONFIG_GLOBAL": str(config), "GIT_CONFIG_NOSYSTEM": "1"}
        self.enterContext(mock.patch.dict(os.environ, env, clear=True))
        self.enterContext(mock.patch("shutil.disk_usage", lambda _: mock.Mock(free=self.free)))
        self.built = self.root / "built"
        self.program("cargo", f'pwd -P >> "{self.built}"')  # a wrong `warm` must not start a real build
        self.program("qmake6", "echo 6.12.0")

        self.repo, origin = self.root / "repo", self.root / "origin"
        git("init", "-q", "-b", "main", self.repo, cwd=self.root)
        (self.repo / ".gitignore").write_text("target\n")
        git("add", ".gitignore", cwd=self.repo)
        git("commit", "-q", "-m", "Start", cwd=self.repo)
        git("clone", "-q", "--bare", self.repo, origin, cwd=self.root)
        git("remote", "add", "origin", origin, cwd=self.repo)
        git("fetch", "-q", "origin", cwd=self.repo)
        self.slots = [self.repo / ".claude" / "worktrees" / f"slot-{n}" for n in (1, 2)]
        for path in self.slots:
            git("worktree", "add", "-q", "--detach", path, "origin/main", cwd=self.repo)
        self.enterContext(contextlib.chdir(self.repo))

    def program(self, name, script):
        """A fake program in the PATH."""
        path = self.root / "bin" / name
        path.write_text(f"#!/bin/sh\n{script}\n")
        path.chmod(0o755)

    def run_tool(self, tool, *args):
        out = io.StringIO()
        with mock.patch("sys.argv", [tool.__name__, *args]), contextlib.redirect_stdout(out):
            tool.main()
        return out.getvalue()

    def claim(self, branch):
        return Path(self.run_tool(slot, "claim", branch).strip())

    def state(self, path):
        return slot.state(path, disk_clean.busy_paths())

    def merge_work(self, path):
        """A commit in this slot, merged on origin as a pull request is."""
        git("commit", "-q", "--allow-empty", "-m", "Work", cwd=path)
        self.assertEqual(self.state(path), "work not merged")
        git("merge", "-q", "--no-ff", "-m", "Merge", git("branch", "--show-current", cwd=path), cwd=self.repo)
        git("push", "-q", "origin", "main", cwd=self.repo)


class Claim(Repo):
    def test_a_branch_without_commits_is_not_free_after_it_takes_a_newer_main(self):
        waiting, working = self.claim("fix/waiting"), self.claim("fix/working")
        self.merge_work(working)
        git("pull", "-q", cwd=waiting)
        self.assertEqual(self.state(waiting), "claimed, no commits")
        self.assertEqual(self.claim("fix/next"), working)

    def test_a_merged_branch_is_free(self):
        path = self.claim("fix/first")
        self.merge_work(path)
        self.assertEqual(self.state(path), "free")
        self.assertEqual(self.claim("fix/second"), path)

    def test_a_slot_without_a_branch_is_free(self):
        path = self.claim("fix/given-back")
        git("switch", "-q", "--detach", cwd=path)
        self.assertEqual(self.state(path), "free")

    def test_two_claims_at_once_get_two_slots(self):
        # `git switch` waits until the other claim switches too, one second at most. It waits outside
        # the slot, as a process in the slot keeps the others out.
        switching = self.root / "switching"
        switching.mkdir()
        self.program("git", f'''if [ "$1" = switch ]; then
  slot=$PWD
  cd /
  touch "{switching}/$$"
  for _ in $(seq 100); do [ "$(ls "{switching}" | wc -l)" -ge 2 ] || sleep 0.01; done
  cd "$slot"
fi
exec "{shutil.which("git")}" "$@"''')

        def start(branch):
            return subprocess.Popen([sys.executable, TOOLS / "slot.py", "claim", branch], stdout=subprocess.PIPE, text=True)

        first = start("fix/first")
        while first.poll() is None and not any(switching.iterdir()):
            time.sleep(0.01)
        paths = [Path(claim.communicate()[0].strip()) for claim in (first, start("fix/second"))]
        self.assertEqual(paths, self.slots)


class Warm(Repo):
    def test_it_stops_before_the_slot_that_would_fill_the_disk(self):
        git("commit", "-q", "--allow-empty", "-m", "Newer", cwd=self.repo)
        git("push", "-q", "origin", "main", cwd=self.repo)
        with mock.patch("shutil.disk_usage", side_effect=[mock.Mock(free=40e9), mock.Mock(free=39.9e9)]):
            out = self.run_tool(slot, "warm")
        self.assertEqual(set(self.built.read_text().split()), {str(self.slots[0])})
        behind = [git("rev-list", "--count", "HEAD..origin/main", cwd=path) for path in self.slots]
        self.assertEqual(behind, ["0", "1"])
        self.assertIn("39.9 GB free", out.splitlines()[-1])


class ReplacedCopies(Repo):
    def setUp(self):
        super().setUp()
        self.path, self.count = self.slots[0], 0

    def file(self, name, hours):
        path = self.path / "target" / "debug" / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.touch(0o755)  # programs can run; the 48 hour rule looks at this
        os.utime(path, (time.time() - hours * HOUR,) * 2)
        return path

    def build(self, kind, hours, package="mail", folder="deps", end=""):
        """What cargo leaves of one build: its record, and the file with the same hash."""
        self.count += 1
        self.file(f".fingerprint/{package}-{self.count:016x}/{kind}.json", hours)
        return self.file(f"{folder}/{kind.rpartition('-')[2]}-{self.count:016x}{end}", hours)

    def incremental(self, crate, hours):
        self.count += 1
        session = self.file(f"incremental/{crate}-{self.count:x}/session/query-cache.bin", hours)
        folder = session.parent.parent
        os.utime(folder, (time.time() - hours * HOUR,) * 2)
        return folder

    def process(self, name, *args, cwd):
        """A running program of this name; it ends with the `with`."""
        return subprocess.Popen([name, "-c", "read line", *args], executable="/bin/bash", stdin=subprocess.PIPE, cwd=cwd)

    def assert_left(self, files, left):
        self.assertEqual([f.name for f in files if f.exists()], [f.name for f in left])

    def test_the_newest_copies_stay(self):
        for self.path in (self.slots[0], self.repo / ".claude" / "worktrees" / "review"):
            if not self.path.exists():
                git("worktree", "add", "-q", "--detach", self.path, cwd=self.repo)
            with self.subTest(self.path.name):
                tests = [self.build("test-lib-mail", hours) for hours in (2, 3, 4)]
                examples = [self.build("example-scan", hours, folder="examples") for hours in (2, 3, 4)]
                crates = [self.incremental("mail", hours) for hours in (2, 3, 4, 5)]
                self.free = 40e9
                self.run_tool(disk_clean, "--apply")
                self.assert_left(tests + examples + crates, tests[:2] + examples[:2] + crates[:3])
                self.free = 39.9e9
                self.run_tool(disk_clean, "--apply")
                self.assert_left(tests + examples + crates, tests[:1] + examples[:1] + crates[:3])

    def test_targets_with_the_same_name_do_not_replace_each_other(self):
        self.free = 0
        files = [self.build("bin-mail", 2), self.build("test-bin-mail", 3), self.build("test-lib-mail", 4),
                 self.build("test-lib-mail", 5, package="other")]
        self.run_tool(disk_clean, "--apply")
        self.assert_left(files, files)

    def test_finished_programs_libraries_and_unknown_files_stay(self):
        self.free = 0
        self.build("bin-mail", 2), self.build("lib-mail", 2, end=".rlib")
        finished = self.build("bin-mail", 3)
        os.link(finished, self.path / "target" / "debug" / "mail")
        files = [finished, self.build("lib-mail", 3, end=".rlib"), self.file("deps/mail-notahashofcargo", 3)]
        self.run_tool(disk_clean, "--apply")
        self.assert_left(files, files)

    def test_a_young_copy_stays(self):
        self.free = 0
        files = [self.build("test-lib-mail", hours) for hours in (0.1, 0.9, 1.1)]
        files += [self.incremental("mail", hours) for hours in (0.1, 0.2, 0.3, 0.9, 1.1)]
        self.assertIn("(2 old programs", self.run_tool(disk_clean, "--apply"))
        self.assert_left(files, files[:2] + files[3:7])

    def test_a_running_build_keeps_its_slot(self):
        self.free = 0
        files = [self.build("test-lib-mail", hours) for hours in (2, 3)]
        with self.process("cargo", cwd=self.path):
            self.assertIn(f"keep   {self.path}  (a build runs)", self.run_tool(disk_clean, "--apply"))
        with self.process("rustc", str(self.path / "src" / "lib.rs"), cwd="/"):
            self.assertIn(f"keep   {self.path}  (a build runs)", self.run_tool(disk_clean, "--apply"))
        self.assert_left(files, files)

    def test_a_build_that_starts_after_the_plan_keeps_its_files(self):
        files = [self.build("test-lib-mail", hours) for hours in (2, 3, 0.1)]
        profile = self.path / "target" / "debug"
        with open(profile / ".cargo-lock", "w") as lock:  # cargo compiles
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.assertFalse(disk_clean.delete_build_files(profile, files))
        with self.process("cargo", cwd=self.path):  # cargo runs the tests
            self.assertFalse(disk_clean.delete_build_files(profile, files))
        self.assert_left(files, files)
        self.assertTrue(disk_clean.delete_build_files(profile, files))
        self.assert_left(files, files[2:])  # a build has made this one again

    def test_a_slot_in_use_loses_only_replaced_copies(self):
        files = [self.build("test-lib-mail", hours) for hours in (72, 73, 74)]
        with self.process("vim", cwd=self.path):
            self.run_tool(disk_clean, "--apply")
        self.assert_left(files, files[:2])
        self.run_tool(disk_clean, "--apply")
        self.assert_left(files, [])

    def test_only_slots_lose_replaced_copies(self):
        self.path = self.root / "worktree"
        git("worktree", "add", "-q", "--detach", self.path, cwd=self.repo)
        files = [self.build("test-lib-mail", hours) for hours in (2, 3, 4)]
        self.run_tool(disk_clean, "--apply")
        self.assert_left(files, files)

    def test_the_plan_deletes_nothing(self):
        files = [self.build("test-lib-mail", hours) for hours in (2, 3, 4)]
        self.assertRegex(self.run_tool(disk_clean), rf"prune +0\.0 GB  {self.path}/target  \(1 ")
        self.assert_left(files, files)


if __name__ == "__main__":
    unittest.main()
