# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

import os
import socket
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
        (self.etc / "edenfs_dynamic.rc").write_text(
            "[config]\nedenconfig-read-state-dir = true\nenable-config-manager = true\n"
            'config-manager-dry-run = false\n[test]\nsource = "etc"\n'
        )

    def write_state(self, state: Path, source: str) -> None:
        config = state / "config"
        config.mkdir(parents=True)
        (config / "edenfs_dynamic.rc").write_text(
            toml.dumps({"test": {"source": source}})
        )
        (state / "scm_use_cases").write_text('{"use_cases": {}}')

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

    def test_finds_serving_daemon_from_checkout_metadata(self) -> None:
        local = self.root
        if os.name != "nt":
            # This directory must be outside any checkout even when TMPDIR is mounted.
            local = Path(self.enterContext(tempfile.TemporaryDirectory(dir="/tmp")))
            self.home = local / "home"
            self.write_state(self.home / "local" / ".eden", "default")
        state = local / ".eden"
        self.write_state(state, "mount")
        checkout = local / "checkout"
        dot_eden = checkout / ".eden"
        dot_eden.mkdir(parents=True)
        if os.name == "nt":
            (dot_eden / "config").write_text(
                toml.dumps(
                    {
                        "Config": {
                            "root": str(checkout),
                            "client": str(state / "clients" / "checkout"),
                            "socket": str(state / "socket"),
                        }
                    }
                )
            )
        else:
            daemon = self.enterContext(socket.socket(socket.AF_UNIX))
            daemon.bind(str(state / "socket"))
            (dot_eden / "socket").symlink_to(state / "socket")
            self.assertEqual(self.config_source(local), "default")
        subdir = checkout / "src"
        subdir.mkdir()
        self.assertEqual(self.config_source(subdir), "mount")
