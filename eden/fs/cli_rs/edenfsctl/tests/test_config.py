# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

import toml


class ConfigTest(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.etc = self.root / "etc"
        self.home = self.root / "home"
        self.etc.mkdir()
        self.home.mkdir()
        (self.root / "scm_use_cases").write_text('{"use_cases": {}}')

    def config_source(self, cwd: Path, *options: str | Path) -> str:
        binary = Path(os.environ["EDENFSCTL"]).resolve()
        output = subprocess.check_output(
            [binary, "--etc-eden-dir", self.etc, *options, "config"],
            cwd=cwd,
            env=dict(
                os.environ,
                EDENFSCTL_CONFIG_DIR="",
                EDENFSCTL_HOME_DIR="",
                EDENFSCTL_ONLY_RUST="1",
                EDENFS_NO_TELEMETRY="1",
                HOME=str(self.root if os.name == "nt" else self.home),
                USERPROFILE=str(self.home),
            ),
            text=True,
        )
        return toml.loads(output)["test"]["source"]

    def test_home_dir_overrides_environment_home(self) -> None:
        outside = Path(self.root.anchor)
        options = ("--config-dir", self.root)
        (self.home / ".edenrc").write_text('[test]\nsource = "user-config"\n')
        self.assertEqual(self.config_source(outside, *options), "user-config")

        override = self.root / "explicit-home"
        override.mkdir()
        (override / ".edenrc").write_text('[test]\nsource = "explicit"\n')
        self.assertEqual(
            self.config_source(outside, *options, "--home-dir", override), "explicit"
        )
