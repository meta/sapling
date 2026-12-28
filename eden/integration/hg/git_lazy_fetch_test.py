#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

import shutil
import subprocess
from pathlib import Path

from eden.integration.lib import hgrepo, testcase


def git(*args: str) -> str:
    git_bin = shutil.which("git.real") or "git"
    return subprocess.run(
        [git_bin, *args], check=True, capture_output=True, text=True
    ).stdout.strip()


@testcase.eden_test
class GitLazyFetchTest(testcase.EdenTestCase):
    git_dir: Path
    read_blob: str
    untouched_blob: str

    def setup_eden_test(self) -> None:
        self.unsetenv("GIT_DIR")
        self.unsetenv("GIT_WORK_TREE")
        self.unsetenv("GIT_INDEX_FILE")
        super().setup_eden_test()

        server = Path(self.repos_dir) / "server"
        files = server / "files"
        files.mkdir(parents=True)
        (files / "read").write_text("read me\n")
        (files / "untouched").write_text("leave me\n")
        git("init", "-q", str(server))
        git("-C", str(server), "config", "uploadpack.allowFilter", "true")
        git("-C", str(server), "add", "-A")
        git(
            "-C",
            str(server),
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-qm",
            "Initial commit.",
        )
        commit = git("-C", str(server), "rev-parse", "HEAD")
        self.read_blob = git("-C", str(server), "rev-parse", "HEAD:files/read")
        self.untouched_blob = git(
            "-C", str(server), "rev-parse", "HEAD:files/untouched"
        )

        backing = Path(self.repos_dir) / "backing"
        hgrepo.HgRepository(self.repos_dir, temp_mgr=self.temp_mgr).hg(
            "clone",
            "--git",
            "-U",
            "--config",
            "git.shallow=1",
            f"file://{server}",
            str(backing),
        )
        (self.git_dir,) = backing.glob(".*/store/git")
        self.eden.run_cmd("clone", "--rev", commit, str(backing), self.mount)

    def missing_objects(self) -> set[str]:
        out = git(
            "--git-dir",
            str(self.git_dir),
            "rev-list",
            "--objects",
            "--all",
            "--missing=print",
        )
        return {line[1:] for line in out.splitlines() if line.startswith("?")}

    def test_read_fetches_only_that_blob(self) -> None:
        self.assertEqual({self.read_blob, self.untouched_blob}, self.missing_objects())
        self.assertEqual("read me\n", self.read_file("files/read"))
        self.assertEqual({self.untouched_blob}, self.missing_objects())
