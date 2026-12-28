#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

import errno
import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Callable

from eden.integration.lib import hgrepo, testcase


def git(*args: str) -> str:
    git_bin = shutil.which("git.real") or "git"
    return subprocess.run(
        [git_bin, *args], check=True, capture_output=True, text=True
    ).stdout.strip()


@testcase.eden_test
class UnfetchableFileTest(testcase.EdenTestCase):
    """A blobless git backing repo whose server goes away, so EdenFS can't
    fetch the contents of files that haven't been read yet."""

    server_path: str

    def setup_eden_test(self) -> None:
        if sys.platform != "linux" or self.use_nfs():
            self.skipTest("NFS fails the lookup, so the file can't be removed")
        self.unsetenv("GIT_DIR")
        self.unsetenv("GIT_WORK_TREE")
        self.unsetenv("GIT_INDEX_FILE")
        super().setup_eden_test()

        server = Path(self.repos_dir) / "server"
        server.mkdir()
        (server / "read").write_text("read me\n")
        (server / "removed").write_text("remove me\n")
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
        self.server_path = str(server)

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
        self.eden.run_cmd("clone", "--rev", commit, str(backing), self.mount)

    def assert_eio(self, fn: Callable[[], object]) -> None:
        with self.assertRaises(OSError) as cm:
            fn()
        self.assertEqual(errno.EIO, cm.exception.errno)

    def test_unfetchable_file_errors_until_the_server_is_back(self) -> None:
        offline_path = self.server_path + ".offline"
        os.rename(self.server_path, offline_path)

        self.assert_eio(lambda: os.stat(self.get_path("read")))
        self.assert_eio(lambda: self.read_file("read"))
        os.unlink(self.get_path("removed"))
        with self.assertRaises(FileNotFoundError):
            os.lstat(self.get_path("removed"))

        os.rename(offline_path, self.server_path)
        self.assertEqual(8, os.stat(self.get_path("read")).st_size)
        self.assertEqual("read me\n", self.read_file("read"))
