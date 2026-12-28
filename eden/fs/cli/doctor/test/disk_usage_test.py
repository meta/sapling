#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# pyre-strict


import os
import typing
from typing import List, Optional
from unittest.mock import MagicMock, patch

import eden.fs.cli.doctor as doctor
from eden.fs.cli.config import EdenInstance
from eden.fs.cli.doctor.problem import ProblemBase
from eden.fs.cli.doctor.test.lib.fake_eden_instance import FakeEdenInstance
from eden.fs.cli.doctor.test.lib.fake_fs_util import FakeFsUtil
from eden.fs.cli.doctor.test.lib.problem_collector import ProblemCollector
from eden.fs.cli.doctor.test.lib.testcase import DoctorTestBase


class DiskUsageTest(DoctorTestBase):
    # pyre-fixme[2]: Parameter must be annotated.
    def __init__(self, *args, **kw) -> None:
        super().__init__(*args, **kw)
        self.fs_util = FakeFsUtil()

    # pyre-fixme[2]: Parameter must be annotated.
    def _mock_disk_usage(self, blocks, avail, frsize: int = 1024) -> None:
        """Mock test for disk usage."""
        self.fs_util.total = blocks * frsize
        self.fs_util.free = avail * frsize
        self.fs_util.used = self.fs_util.total - self.fs_util.free

        mock_getmountpt_and_deviceid_patcher = patch(
            "eden.fs.cli.doctor.check_filesystems.get_mountpt"
        )
        mock_getmountpt_and_deviceid = mock_getmountpt_and_deviceid_patcher.start()
        self.addCleanup(mock_getmountpt_and_deviceid_patcher.stop)
        mock_getmountpt_and_deviceid.return_value = "/"

    def _check_disk_usage(
        self, instance: Optional[FakeEdenInstance] = None
    ) -> List[ProblemBase]:
        if instance is None:
            instance = FakeEdenInstance(self.make_temporary_directory())

        problem_collector = ProblemCollector(instance)

        doctor.check_filesystems.check_disk_usage(
            tracker=problem_collector,
            mount_paths=["/"],
            instance=typing.cast(EdenInstance, instance),
            fs_util=self.fs_util,
        )
        return problem_collector.problems

    def test_low_free_absolute_disk_is_major(self) -> None:
        self._mock_disk_usage(blocks=100000000, avail=500000)
        problems = self._check_disk_usage()

        self.assertRegex(
            problems[0].description(),
            r"/ has only 512000000 bytes available\. "
            "EdenFS lazily loads your files and needs enough disk "
            r"space to store these files when loaded.*",
        )
        self.assertEqual(problems[0].severity(), doctor.ProblemSeverity.ERROR)

    def test_low_percentage_free_but_high_absolute_free_disk_is_minor(self) -> None:
        self._mock_disk_usage(blocks=100000000, avail=2000000)
        problems = self._check_disk_usage()

        self.assertRegex(
            problems[0].description(),
            r"/ is 98\.00% full\. "
            "EdenFS lazily loads your files and needs enough disk "
            r"space to store these files when loaded.*",
        )
        self.assertEqual(problems[0].severity(), doctor.ProblemSeverity.ADVICE)

    def test_high_percentage_free_but_small_disk_is_major(self) -> None:
        self._mock_disk_usage(blocks=800000, avail=500000)
        problems = self._check_disk_usage()

        self.assertRegex(
            problems[0].description(),
            r"/ has only 512000000 bytes available\. EdenFS lazily loads your "
            r"files and needs enough disk space to store these files when loaded.*",
        )
        self.assertEqual(problems[0].severity(), doctor.ProblemSeverity.ERROR)

    def test_disk_usage_normal(self) -> None:
        self._mock_disk_usage(blocks=100000000, avail=50000000)
        problems = self._check_disk_usage()
        self.assertEqual(len(problems), 0)

    @patch.dict(os.environ, {"EDEN_HG_BINARY": "sl"})
    @patch(
        "eden.fs.cli.doctor.check_filesystems.read_shared_path",
        return_value="/backing-repo",
    )
    @patch("eden.fs.cli.doctor.check_filesystems.subprocess.run")
    def test_cache_path_lookup_uses_eden_hg_binary(
        self, mock_run: MagicMock, _mock_read_shared_path: MagicMock
    ) -> None:
        self._mock_disk_usage(blocks=100000000, avail=50000000)
        mock_run.return_value.stdout = b"/cache\n"
        self._check_disk_usage()
        self.assertEqual(
            ["sl", "config", "remotefilelog.cachepath"], mock_run.call_args.args[0]
        )

    def test_issue_includes_custom_message_from_config(self) -> None:
        self._mock_disk_usage(blocks=100000000, avail=500000)
        instance = FakeEdenInstance(
            self.make_temporary_directory(),
            config={
                "doctor.low-disk-space-message": "Ask your administrator for help."
            },
        )
        problems = self._check_disk_usage(instance=instance)
        self.assertRegex(
            problems[0].description(),
            r"/ has only 512000000 bytes available\. "
            "EdenFS lazily loads your files and needs enough disk "
            r"space to store these files when loaded.*Ask your administrator "
            r"for help.*",
        )

        self._mock_disk_usage(blocks=100000000, avail=2000000)
        instance = FakeEdenInstance(
            self.make_temporary_directory(),
            config={
                "doctor.low-disk-space-message": "Ask your administrator for help."
            },
        )
        problems = self._check_disk_usage(instance=instance)
        self.assertRegex(
            problems[0].description(),
            r"/ is 98\.00% full\. "
            "EdenFS lazily loads your files and needs enough disk "
            r"space to store these files when loaded.*Ask your administrator "
            r"for help.*",
        )
