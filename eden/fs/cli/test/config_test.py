#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# pyre-strict

import argparse
import configparser
import contextlib
import errno
import io
import json
import os
import re
import shutil
import struct
import sys
import unittest
from collections import namedtuple
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any, Dict, Optional, Union
from unittest.mock import MagicMock, Mock, patch

import toml
import toml.decoder
from eden.fs.cli import configinterpolator
from eden.fs.cli.config import EdenInstance
from eden.fs.service.eden.thrift_types import MountInfo, MountState
from eden.test_support.testcase import EdenTestCaseBase

from .. import config as config_mod, configutil, main, util
from ..configinterpolator import EdenConfigInterpolator
from ..configutil import EdenConfigParser, UnexpectedType

FakeConfigValue = Union[str, bool]


class FakeFuseTransportInstance(config_mod.AbstractEdenInstance):
    def __init__(
        self,
        config: Dict[str, FakeConfigValue],
        mounts: Dict[Path, config_mod.ListMountInfo],
    ) -> None:
        self._config = config
        self._mounts = mounts

    def get_config_value(self, key: str, default: str) -> str:
        value = self._config.get(key, default)
        if isinstance(value, str):
            return value
        section, option = key.split(".", 1)
        raise configutil.UnexpectedType(
            section=section, option=option, value=value, expected_type=str
        )

    def get_config_bool(self, key: str, default: bool) -> bool:
        value = self._config.get(key, default)
        if isinstance(value, bool):
            return value
        section, option = key.split(".", 1)
        raise configutil.UnexpectedType(
            section=section, option=option, value=value, expected_type=bool
        )

    def get_mounts(self) -> Dict[Path, config_mod.ListMountInfo]:
        return self._mounts


def get_toml_test_file_invalid() -> str:
    cfg_file = """
[core thisIsNotAllowed]
"""
    return cfg_file


def get_toml_test_file_defaults() -> str:
    cfg_file = """
[core]
systemIgnoreFile = "/etc/eden/gitignore"
ignoreFile = "/home/${USER}/.gitignore"

[clone]
default-revision = "master"

[rage]
reporter = 'pastry --title "eden rage from $(hostname)"'
"""
    return cfg_file


def get_toml_test_file_user_rc() -> str:
    cfg_file = """
[core]
ignoreFile = "/home/${USER}/.gitignore-override"
edenDirectory = "/home/${USER}/.eden"

["telemetry"]
scribe-cat = "/usr/local/bin/scribe_cat"
"""
    return cfg_file


def get_toml_test_file_dynamic_rc() -> str:
    cfg_file = """
[core]
ignoreFile = "/bad/path/to/.gitignore-override"
"""
    return cfg_file


def get_toml_test_file_system_rc() -> str:
    cfg_file = """
["telemetry"]
scribe-cat = "/bad/path/to/scribe_cat"
"""
    return cfg_file


def get_toml_test_file_reader_switch(
    source: str,
    read_state_dir: Union[bool, str, None] = True,
    enable: Union[bool, str, None] = True,
    dry_run: Union[bool, str, None] = False,
) -> str:
    config = {
        "edenconfig-read-state-dir": read_state_dir,
        "enable-config-manager": enable,
        "config-manager-dry-run": dry_run,
    }
    return toml.dumps(
        {
            "config": {
                key: value for key, value in config.items() if value is not None
            },
            "test": {"source": source},
        }
    )


class CheckoutRepositoryPathTest(EdenTestCaseBase):
    def setUp(self) -> None:
        super().setUp()
        self.client_dir = self.tmp_dir / "client"
        self.client_dir.mkdir()
        self.instance = EdenInstance(
            self.tmp_dir / "state", self.tmp_dir / "etc", self.tmp_dir / "home"
        )
        self.cas_config = {
            "manifest-digest": "a" * 64 + ":20427",
            "use-case": "caf-testing",
            "manifest-type": "caf",
        }

    def test_cas_path_is_absent_and_stays_absent(self) -> None:
        for path in (None, ""):
            with self.subTest(path=path):
                repository = {"type": "cas"}
                if path is not None:
                    repository["path"] = path
                (self.client_dir / "config.toml").write_text(
                    toml.dumps(
                        {
                            "repository": repository,
                            config_mod.CAS_REPO_TYPE: self.cas_config,
                        }
                    )
                )
                checkout = config_mod.EdenCheckout(
                    self.instance, self.tmp_dir / "mount", self.client_dir
                )
                config = checkout.get_config()
                self.assertIsNone(config.backing_repo)
                checkout.save_config(config)
                saved = toml.loads((self.client_dir / "config.toml").read_text())
                self.assertNotIn("path", saved["repository"])
                info = self.instance._combine_mount_info([], [checkout])
                self.assertIsNone(info[checkout.path].backing_repo)
                with self.assertRaisesRegex(RuntimeError, "no backing repository"):
                    checkout.get_backing_repo_path()

    def test_other_repositories_require_path(self) -> None:
        (self.client_dir / "config.toml").write_text('[repository]\ntype = "hg"\n')
        checkout = config_mod.EdenCheckout(
            self.instance, self.tmp_dir / "mount", self.client_dir
        )
        with self.assertRaisesRegex(config_mod.CheckoutConfigCorruptedError, "path"):
            checkout.get_config()

    def test_cas_mount_is_not_treated_as_a_local_repository(self) -> None:
        (self.client_dir / "config.toml").write_text(
            toml.dumps(
                {
                    "repository": {"type": config_mod.CAS_REPO_TYPE},
                    config_mod.CAS_REPO_TYPE: self.cas_config,
                }
            )
        )
        checkout = config_mod.EdenCheckout(
            self.instance, self.tmp_dir / "mount", self.client_dir
        )
        with (
            patch.object(
                self.instance,
                "get_checkout_config_for_path",
                return_value=checkout.get_config(),
            ),
            self.assertRaisesRegex(util.RepoError, "no backing repository"),
        ):
            config_mod.get_repo_info(
                self.instance, str(checkout.path), None, False, True, "legacy"
            )

    def test_empty_daemon_backing_path_is_absent(self) -> None:
        mount = MountInfo(
            mountPoint=b"/mount",
            edenClientPath=b"/client",
            state=MountState.RUNNING,
            backingRepoPath=b"",
        )
        info = self.instance._combine_mount_info([mount], [])
        self.assertIsNone(info[Path("/mount")].backing_repo)


VALID_CAS_SETTINGS = {
    "manifest-digest": "a" * 64 + ":20427",
    "use-case": "caf-testing",
    "manifest-type": "caf",
}


class CasConfigTest(unittest.TestCase):
    def read_cas_config(self, section: str) -> config_mod.CheckoutConfig:
        with TemporaryDirectory() as temp:
            base = Path(temp)
            instance = config_mod.EdenInstance(
                base / "state", base / "etc", base / "home"
            )
            client = base / "client"
            client.mkdir()
            (client / "config.toml").write_text(
                f'{section}\n[repository]\ntype = "{config_mod.CAS_REPO_TYPE}"\n'
            )
            return config_mod.EdenCheckout(
                instance, base / "mount", client
            ).get_config()

    def test_missing_cas_section_is_rejected(self) -> None:
        for section in ("", "[cas]"):
            with (
                self.subTest(section=section),
                self.assertRaisesRegex(
                    config_mod.CheckoutConfigCorruptedError,
                    "manifest-digest: .*non-empty string expected",
                ),
            ):
                self.read_cas_config(section)

    def test_missing_or_empty_cas_settings_are_rejected(self) -> None:
        for field in VALID_CAS_SETTINGS:
            for value in (None, ""):
                settings = VALID_CAS_SETTINGS.copy()
                if value is None:
                    del settings[field]
                else:
                    settings[field] = value
                with (
                    self.subTest(field=field, value=value),
                    self.assertRaisesRegex(
                        config_mod.CheckoutConfigCorruptedError,
                        rf"\[cas\] for {field}: .*non-empty string expected",
                    ),
                ):
                    self.read_cas_config(
                        toml.dumps({config_mod.CAS_REPO_TYPE: settings})
                    )

    def test_invalid_cas_section_is_rejected(self) -> None:
        with self.assertRaisesRegex(
            config_mod.CheckoutConfigCorruptedError, r"invalid \[cas\] section"
        ):
            self.read_cas_config('cas = "invalid"')

    def test_non_string_cas_settings_are_rejected(self) -> None:
        for field, value in (
            ("manifest-digest", 42),
            ("use-case", True),
            ("manifest-type", []),
        ):
            settings: dict[str, object] = dict(VALID_CAS_SETTINGS)
            settings[field] = value
            with (
                self.subTest(field=field, value=value),
                self.assertRaisesRegex(
                    config_mod.CheckoutConfigCorruptedError,
                    rf"\[cas\] for {field}: .*string expected",
                ),
            ):
                self.read_cas_config(toml.dumps({config_mod.CAS_REPO_TYPE: settings}))

    def test_cas_settings_survive_checkout_round_trip(self) -> None:
        with TemporaryDirectory() as temp:
            base = Path(temp)
            instance = config_mod.EdenInstance(
                base / "state", base / "etc", base / "home"
            )
            digest = "a" * 64 + ":20427"
            checkout_config = config_mod.create_checkout_config(
                repo=util.CasRepo(digest),
                instance=instance,
                nfs=False,
                case_sensitive=True,
                overlay_type="legacy",
            )._replace(
                cas=config_mod.CasConfig(
                    manifest_digest=digest,
                    use_case="caf-testing",
                    manifest_type="caf",
                ),
            )
            client = base / "client"
            client.mkdir()
            checkout = config_mod.EdenCheckout(instance, base / "mount", client)
            checkout.save_config(checkout_config)
            reread = config_mod.EdenCheckout(
                instance, base / "mount", client
            ).get_config()
            self.assertEqual(reread.scm_type, config_mod.CAS_REPO_TYPE)
            self.assertEqual(reread.cas, checkout_config.cas)
            checkout.save_config(reread)
            self.assertEqual(
                toml.loads((client / "config.toml").read_text())[
                    config_mod.CAS_REPO_TYPE
                ],
                {
                    "manifest-digest": digest,
                    "use-case": "caf-testing",
                    "manifest-type": "caf",
                },
            )

    def test_clone_persists_native_directory_root(self) -> None:
        with TemporaryDirectory() as temp:
            base = Path(temp).resolve()
            instance = config_mod.EdenInstance(
                base / "state", base / "etc", base / "home"
            )
            digest = "a" * 64 + ":20427"
            checkout_config = config_mod.create_checkout_config(
                repo=util.CasRepo(digest),
                instance=instance,
                nfs=False,
                case_sensitive=True,
                overlay_type="legacy",
            )._replace(
                cas=config_mod.CasConfig(
                    manifest_digest=digest,
                    use_case="caf-testing",
                    manifest_type="caf",
                ),
            )
            with (
                patch.dict(
                    os.environ,
                    EDEN_CLIENT_CORRELATOR="caf-id",
                    EDEN_CLIENT_ENTRY_POINT="virtual_cas",
                ),
                patch.object(instance, "get_thrift_client") as client,
                patch.object(instance, "_post_clone_checkout_setup"),
            ):
                mount_rpc = client.return_value.__enter__.return_value.mount
                instance.clone(checkout_config, str(base / "mount"), digest)
                mount = mount_rpc.call_args.args[0]
                self.assertEqual(mount.cri.correlator, "caf-id")
                self.assertEqual(mount.cri.entry_point, "virtual_cas")

                os.environ["EDEN_CLIENT_CORRELATOR"] = "mount-id"
                instance.mount(base / "mount", read_only=False)
                self.assertEqual(mount_rpc.call_args.args[0].cri.correlator, "mount-id")

                del os.environ["EDEN_CLIENT_CORRELATOR"]
                instance.mount(base / "mount", read_only=False)
                self.assertIsNone(mount_rpc.call_args.args[0].cri)
            client_dir = Path(mount.edenClientPath.decode())
            root_bytes = b"\x20d:" + digest.encode() + b":/"
            self.assertEqual((client_dir / "SNAPSHOT").read_bytes()[12:], root_bytes)
            snapshot = config_mod.get_snapshot(
                client_dir / "SNAPSHOT", config_mod.CAS_REPO_TYPE
            )
            self.assertEqual(snapshot.working_copy_parent, "cas:" + root_bytes.hex())
            self.assertEqual(snapshot.last_checkout_hash, snapshot.working_copy_parent)

    def test_snapshot_renders_binary_root_metadata(self) -> None:
        root = b"\x60\x09\x08\xff\x00\x00\x00\x00\x00\x00\x00d:digest:/dir"
        rendered, filter_id = config_mod.parse_snapshot_component(
            root, config_mod.CAS_REPO_TYPE
        )
        self.assertEqual(
            rendered, "cas:600908ff00000000000000643a6469676573743a2f646972"
        )
        self.assertIsNone(filter_id)

    def test_source_requires_pinned_digest(self) -> None:
        for source in (
            "ads_dper3",
            "ads_dper3:611",
            "a" * 64 + ":-1",
            "a" * 64 + ":01",
            "a" * 64 + ":18446744073709551616",
            "a" * 64 + ":" + "9" * 100,
        ):
            with self.subTest(source=source), self.assertRaises(ValueError):
                util.create_caf_rootid(source)

    def test_source_accepts_uint64_size_limits(self) -> None:
        for size in ("0", "18446744073709551615"):
            source = "a" * 64 + ":" + size
            with self.subTest(size=size):
                self.assertEqual(
                    util.create_caf_rootid(source), b"\x20d:" + source.encode() + b":/"
                )

    def test_source_does_not_assume_a_hash_algorithm(self) -> None:
        for hash_size in (40, 64, 128):
            source = "a" * hash_size + ":20427"
            with self.subTest(hash_size=hash_size):
                self.assertEqual(
                    util.create_caf_rootid(source), b"\x20d:" + source.encode() + b":/"
                )


class CasCloneArgumentsTest(unittest.TestCase):
    @patch("eden.fs.cli.main.sys.platform", "linux")
    def test_cas_clone_passes_the_manifest_and_settings(self) -> None:
        with TemporaryDirectory() as temp:
            base = Path(temp)
            args = main.create_parser().parse_args(
                [
                    "clone",
                    VALID_CAS_SETTINGS["manifest-digest"],
                    str(base / "mount"),
                    "--backing-store",
                    config_mod.CAS_REPO_TYPE,
                    "--cas-use-case",
                    VALID_CAS_SETTINGS["use-case"],
                    "--cas-manifest-type",
                    VALID_CAS_SETTINGS["manifest-type"],
                ]
            )
            args.config_dir = base / "state"
            args.etc_eden_dir = base / "etc"
            args.home_dir = base / "home"
            with (
                patch.object(config_mod.EdenInstance, "check_health") as health,
                patch.object(config_mod.EdenInstance, "clone") as clone,
                patch.object(util, "get_hg_repo") as repo_lookup,
                contextlib.redirect_stdout(io.StringIO()),
            ):
                health.return_value.is_starting.return_value = False
                health.return_value.is_healthy.return_value = True
                result = main.CloneCmd(argparse.ArgumentParser()).run(args)
            self.assertEqual(result, 0)
            clone.assert_called_once()
            repo_lookup.assert_not_called()
            self.assertEqual(clone.call_args.args[2], args.repo)
            self.assertEqual(
                clone.call_args.args[0].cas,
                config_mod.CasConfig(
                    manifest_digest=args.repo,
                    use_case=args.cas_use_case,
                    manifest_type=args.cas_manifest_type,
                ),
            )

    def test_cas_rejects_unsupported_platforms_before_creating_checkout(self) -> None:
        for platform in ("darwin", "win32"):
            with (
                self.subTest(platform=platform),
                patch("eden.fs.cli.main.sys.platform", platform),
                TemporaryDirectory() as temp,
            ):
                base = Path(temp)
                args = main.create_parser().parse_args(
                    [
                        "clone",
                        "a" * 64 + ":20427",
                        str(base / "mount"),
                        "--backing-store=cas",
                        "--cas-use-case=caf-testing",
                        "--cas-manifest-type=caf",
                    ]
                )
                args.config_dir = base / "state"
                args.etc_eden_dir = base / "etc"
                args.home_dir = base / "home"
                stderr = io.StringIO()
                with (
                    patch("eden.fs.cli.main.get_eden_instance") as get_instance,
                    contextlib.redirect_stderr(stderr),
                ):
                    result = main.CloneCmd(argparse.ArgumentParser()).run(args)
                self.assertEqual(result, 1)
                self.assertIn(
                    "CAS backing store is only available on Linux", stderr.getvalue()
                )
                get_instance.assert_not_called()
                self.assertFalse(args.config_dir.exists())
                self.assertFalse((base / "mount").exists())

    @patch("eden.fs.cli.main.sys.platform", "linux")
    def test_cas_rejects_revision_argument(self) -> None:
        for revision in ("HEAD", "a" * 64 + ":20427"):
            with self.subTest(revision=revision):
                args = main.create_parser().parse_args(
                    [
                        "clone",
                        "a" * 64 + ":20427",
                        "mount",
                        "--backing-store",
                        "cas",
                        "--rev",
                        revision,
                    ]
                )
                stderr = io.StringIO()
                with contextlib.redirect_stderr(stderr):
                    result = main.CloneCmd(argparse.ArgumentParser()).run(args)
                self.assertEqual(result, 1)
                self.assertIn("--rev is not supported for CAS", stderr.getvalue())

    def test_cas_settings_are_rejected_for_other_backing_stores(self) -> None:
        for flag, value in (
            ("--cas-use-case", "caf-testing"),
            ("--cas-manifest-type", "caf"),
        ):
            with self.subTest(flag=flag):
                args = main.create_parser().parse_args(
                    ["clone", "repo", "mount", flag, value]
                )
                stderr = io.StringIO()
                with contextlib.redirect_stderr(stderr):
                    result = main.CloneCmd(argparse.ArgumentParser()).run(args)
                self.assertEqual(result, 1)
                self.assertIn(f"{flag} requires --backing-store=cas", stderr.getvalue())


class TomlConfigTest(EdenTestCaseBase):
    def setUp(self) -> None:
        super().setUp()
        self._user = "bob"
        self._state_dir = self.tmp_dir / ".eden"
        self._etc_eden_dir = self.tmp_dir / "etc/eden"
        self._config_d = self.tmp_dir / "etc/eden/config.d"
        self._home_dir = self.tmp_dir / "home" / self._user
        self._interpolate_dict = {
            "USER": self._user,
            "USER_ID": "42",
            "HOME": str(self._home_dir),
        }

        self._state_dir.mkdir()
        self._config_d.mkdir(exist_ok=True, parents=True)
        self._home_dir.mkdir(exist_ok=True, parents=True)

    def copy_config_files(self) -> None:
        path = self._config_d / "defaults.toml"
        path.write_text(get_toml_test_file_defaults())

        path = self._home_dir / ".edenrc"
        path.write_text(get_toml_test_file_user_rc())

        path = self._etc_eden_dir / "edenfs_dynamic.rc"
        path.write_text(get_toml_test_file_dynamic_rc())

        path = self._etc_eden_dir / "edenfs.rc"
        path.write_text(get_toml_test_file_system_rc())

    def assert_core_config(self, cfg: EdenInstance) -> None:
        self.assertEqual(
            cfg.get_config_value("rage.reporter", default=""),
            'pastry --title "eden rage from $(hostname)"',
        )
        self.assertEqual(
            cfg.get_config_value("core.ignoreFile", default=""),
            f"/home/{self._user}/.gitignore-override",
        )
        self.assertEqual(
            cfg.get_config_value("core.systemIgnoreFile", default=""),
            "/etc/eden/gitignore",
        )
        self.assertEqual(
            cfg.get_config_value("core.edenDirectory", default=""),
            f"/home/{self._user}/.eden",
        )

    def assert_config_precedence(self, cfg: EdenInstance) -> None:
        self.assertEqual(
            cfg.get_config_value("core.ignoreFile", default=""),
            f"/home/{self._user}/.gitignore-override",
        )
        self.assertEqual(
            cfg.get_config_value("telemetry.scribe-cat", default=""),
            "/usr/local/bin/scribe_cat",
        )

    def test_load_config(self) -> None:
        self.copy_config_files()
        cfg = self.get_config()

        # Check the various config sections
        self.assert_core_config(cfg)
        self.assert_config_precedence(cfg)

        # Check if test is for toml or cfg by cfg._user_toml_cfg
        exp_rc_files = [
            self._config_d / "defaults.toml",
            self._etc_eden_dir / "edenfs.rc",
            self._etc_eden_dir / "edenfs_dynamic.rc",
            self._home_dir / ".edenrc",
        ]
        self.assertEqual(cfg.get_rc_files(), exp_rc_files)

    def test_no_dot_edenrc(self) -> None:
        self.copy_config_files()

        (self._home_dir / ".edenrc").unlink()
        cfg = self.get_config()
        cfg._loadConfig()

        self.assertEqual(
            cfg.get_config_value("rage.reporter", default=""),
            'pastry --title "eden rage from $(hostname)"',
        )
        self.assertEqual(
            cfg.get_config_value("core.ignoreFile", default=""),
            "/bad/path/to/.gitignore-override",
        )
        self.assertEqual(
            cfg.get_config_value("core.systemIgnoreFile", default=""),
            "/etc/eden/gitignore",
        )

    def test_toml_error(self) -> None:
        self.copy_config_files()

        self.write_user_config(get_toml_test_file_invalid())

        cfg = self.get_config()
        with self.assertLogs() as logs_assertion:
            cfg._loadConfig()
        self.assertTrue(
            re.search(
                "toml config file .* not valid",
                "\n".join(logs_assertion.output),
            )
        )

    def test_get_config_value_returns_default_if_section_is_missing(self) -> None:
        self.assertEqual(
            self.get_config().get_config_value(
                "missing_section.test_option", default="test default"
            ),
            "test default",
        )

    def test_get_config_value_returns_default_if_option_is_missing(self) -> None:
        self.write_user_config(
            """[test_section]
other_option = "test value"
"""
        )
        self.assertEqual(
            self.get_config().get_config_value(
                "test_section.missing_option", default="test default"
            ),
            "test default",
        )

    def test_get_config_value_returns_value_for_string_option(self) -> None:
        self.write_user_config(
            """[test_section]
test_option = "test value"
"""
        )
        self.assertEqual(
            self.get_config().get_config_value(
                "test_section.test_option", default="test default"
            ),
            "test value",
        )

    def test_user_id_variable_is_set_to_process_uid(self) -> None:
        config = self.get_config_without_stub_variables()
        self.write_user_config(
            """
[testsection]
testoption = "My user ID is ${USER_ID}."
"""
        )

        uid = os.getuid() if sys.platform != "win32" else 0
        self.assertEqual(
            config.get_config_value("testsection.testoption", default=""),
            f"My user ID is {uid}.",
        )

    def test_printed_config_is_valid_toml(self) -> None:
        self.write_user_config(
            """
[clone]
default-revision = "master"
"""
        )

        printed_config = io.BytesIO()
        self.get_config().print_full_config(printed_config)
        parsed_config = printed_config.getvalue().decode("utf-8")
        parsed_toml = toml.loads(parsed_config)

        self.assertIn("clone", parsed_toml)
        self.assertEqual(parsed_toml["clone"].get("default-revision"), "master")

    def test_printed_config_expands_variables(self) -> None:
        self.write_user_config(
            """
["repository fbsource"]
type = "hg"
path = "/data/users/${USER}/fbsource"
"""
        )

        printed_config = io.BytesIO()
        self.get_config().print_full_config(printed_config)

        self.assertIn(b"/data/users/bob/fbsource", printed_config.getvalue())

    def test_printed_config_writes_booleans_as_booleans(self) -> None:
        self.write_user_config(
            """
[prefetch-profiles]
prefetching-enable = true
"""
        )

        printed_config = io.BytesIO()
        self.get_config().print_full_config(printed_config)
        parsed_config = printed_config.getvalue().decode("utf-8")

        self.assertRegex(parsed_config, r"prefetching-enable\s*=\s*true")

    def get_config(self) -> EdenInstance:
        return EdenInstance(
            self._state_dir, self._etc_eden_dir, self._home_dir, self._interpolate_dict
        )

    def get_config_without_stub_variables(self) -> EdenInstance:
        return EdenInstance(
            self._state_dir, self._etc_eden_dir, self._home_dir, interpolate_dict=None
        )

    def write_user_config(self, content: str) -> None:
        (self._home_dir / ".edenrc").write_text(content)

    def write_etc_dynamic_config(self, content: str) -> None:
        (self._etc_eden_dir / "edenfs_dynamic.rc").write_text(content)

    def get_config_without_config_dir(self) -> EdenInstance:
        return EdenInstance(
            None, self._etc_eden_dir, self._home_dir, self._interpolate_dict
        )

    def default_state_dir(self) -> Path:
        return (self._home_dir / "local" / ".eden").resolve()

    def test_dynamic_config_does_not_change_state_dir(self) -> None:
        dynamic_state_dir = str(self.tmp_dir / "dynamic-state")
        self.write_etc_dynamic_config(
            toml.dumps({"core": {"edenDirectory": dynamic_state_dir}})
        )

        cfg = self.get_config_without_config_dir()

        self.assertEqual(cfg.state_dir, self.default_state_dir())
        self.assertEqual(
            cfg.get_config_value("core.edenDirectory", default=""), dynamic_state_dir
        )

    def test_dynamic_config_does_not_override_system_config_state_dir(self) -> None:
        (self._etc_eden_dir / "edenfs.rc").write_text(
            toml.dumps({"core": {"edenDirectory": "${HOME}/system-eden"}})
        )
        self.write_etc_dynamic_config(
            toml.dumps({"core": {"edenDirectory": "${HOME}/dynamic-eden"}})
        )

        cfg = self.get_config_without_config_dir()

        self.assertEqual(cfg.state_dir, (self._home_dir / "system-eden").resolve())

    def test_system_config_sets_state_dir(self) -> None:
        (self._etc_eden_dir / "edenfs.rc").write_text(
            toml.dumps({"core": {"edenDirectory": "${HOME}/system-eden"}})
        )

        cfg = self.get_config_without_config_dir()

        self.assertEqual(cfg.state_dir, (self._home_dir / "system-eden").resolve())

    def test_config_d_file_sets_state_dir(self) -> None:
        (self._config_d / "state.toml").write_text(
            toml.dumps({"core": {"edenDirectory": "${HOME}/config-d-eden"}})
        )

        cfg = self.get_config_without_config_dir()

        self.assertEqual(cfg.state_dir, (self._home_dir / "config-d-eden").resolve())

    def test_user_config_sets_state_dir(self) -> None:
        self.write_user_config(
            toml.dumps({"core": {"edenDirectory": "${HOME}/custom-eden"}})
        )

        cfg = self.get_config_without_config_dir()

        self.assertEqual(cfg.state_dir, (self._home_dir / "custom-eden").resolve())

    def test_state_dir_is_the_default_when_no_config_sets_it(self) -> None:
        self.assertEqual(
            self.get_config_without_config_dir().state_dir, self.default_state_dir()
        )

    def test_state_dir_default_on_windows(self) -> None:
        with patch("sys.platform", "win32"):
            cfg = self.get_config_without_config_dir()

        self.assertEqual(cfg.state_dir, (self._home_dir / ".eden").resolve())

    def state_dir_dynamic_config_path(self) -> Path:
        return self._state_dir.resolve() / "config" / "edenfs_dynamic.rc"

    def write_state_dir_dynamic_config(
        self, content: str = get_toml_test_file_reader_switch("state-dir")
    ) -> None:
        path = self.state_dir_dynamic_config_path()
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)

    def write_etc_reader_switch(
        self,
        read_state_dir: Union[bool, str, None] = True,
        enable: Union[bool, str, None] = True,
        dry_run: Union[bool, str, None] = False,
    ) -> None:
        self.write_etc_dynamic_config(
            get_toml_test_file_reader_switch(
                "etc-eden", read_state_dir, enable, dry_run
            )
        )

    def assert_dynamic_source(self, expected: str) -> None:
        self.assertEqual(
            self.get_config().get_config_value("test.source", default=""), expected
        )

    def test_switch_off_reads_etc_eden_file(self) -> None:
        self.write_etc_reader_switch(read_state_dir=False)
        self.write_state_dir_dynamic_config()
        self.assert_dynamic_source("etc-eden")

    def test_switch_on_and_write_mode_reads_state_dir_file(self) -> None:
        self.write_etc_reader_switch()
        self.write_state_dir_dynamic_config()

        cfg = self.get_config()

        self.assertEqual(cfg.get_config_value("test.source", default=""), "state-dir")
        self.assertIn(self.state_dir_dynamic_config_path(), cfg.get_rc_files())
        self.assertNotIn(self._etc_eden_dir / "edenfs_dynamic.rc", cfg.get_rc_files())

    def test_switch_on_and_dry_run_reads_etc_eden_file(self) -> None:
        self.write_etc_reader_switch(dry_run=True)
        self.write_state_dir_dynamic_config()
        self.assert_dynamic_source("etc-eden")

    def test_config_manager_off_reads_etc_eden_file(self) -> None:
        self.write_etc_reader_switch(enable=False)
        self.write_state_dir_dynamic_config()
        self.assert_dynamic_source("etc-eden")

    def test_missing_key_has_its_default(self) -> None:
        self.write_state_dir_dynamic_config()
        for missing, content in (
            (
                "switch",
                get_toml_test_file_reader_switch("etc-eden", read_state_dir=None),
            ),
            ("enable", get_toml_test_file_reader_switch("etc-eden", enable=None)),
            ("dry-run", get_toml_test_file_reader_switch("etc-eden", dry_run=None)),
        ):
            with self.subTest(missing=missing):
                self.write_etc_dynamic_config(content)
                self.assert_dynamic_source("etc-eden")

    def test_switch_on_without_state_dir_file_reads_etc_eden_file(self) -> None:
        self.write_etc_reader_switch()
        self.assert_dynamic_source("etc-eden")

    def test_no_etc_eden_file_ignores_state_dir_file(self) -> None:
        self.write_state_dir_dynamic_config()
        self.assert_dynamic_source("")

    def test_user_config_turns_off_switch(self) -> None:
        self.write_etc_reader_switch()
        self.write_state_dir_dynamic_config()
        self.write_user_config(
            toml.dumps({"config": {"edenconfig-read-state-dir": False}})
        )
        self.assert_dynamic_source("etc-eden")

    def test_state_dir_file_cannot_turn_off_switch(self) -> None:
        self.write_etc_reader_switch()
        self.write_state_dir_dynamic_config(
            get_toml_test_file_reader_switch(
                "state-dir", read_state_dir=False, dry_run=True
            )
        )
        self.assert_dynamic_source("state-dir")

    def test_state_dir_file_that_does_not_parse_is_still_chosen(self) -> None:
        self.write_etc_reader_switch()
        self.write_state_dir_dynamic_config("[invalid\n")

        cfg = self.get_config()

        self.assertEqual(cfg.get_config_value("test.source", default=""), "")
        self.assertIn(self.state_dir_dynamic_config_path(), cfg.get_rc_files())

    def test_state_dir_file_that_cannot_be_checked_reads_etc_eden_file(self) -> None:
        self.write_etc_reader_switch()
        self.write_state_dir_dynamic_config()
        state_dir_path = self.state_dir_dynamic_config_path()
        original_stat = Path.stat

        def stat(path: Path, *, follow_symlinks: bool = True) -> os.stat_result:
            if path == state_dir_path:
                raise PermissionError(errno.EACCES, "Permission denied")
            return original_stat(path, follow_symlinks=follow_symlinks)

        with patch.object(Path, "stat", stat):
            with self.assertLogs(configutil.log, level="WARNING") as logs:
                self.assert_dynamic_source("etc-eden")

        self.assertIn(str(state_dir_path), "\n".join(logs.output))

    def test_string_values_read_state_dir_file(self) -> None:
        self.write_etc_reader_switch(
            read_state_dir="true", enable="true", dry_run="false"
        )
        self.write_state_dir_dynamic_config()
        self.assert_dynamic_source("state-dir")

    def test_string_dry_run_true_reads_etc_eden_file(self) -> None:
        self.write_etc_reader_switch(dry_run="true")
        self.write_state_dir_dynamic_config()
        self.assert_dynamic_source("etc-eden")

    def test_value_that_is_not_a_bool_has_its_default(self) -> None:
        self.write_etc_reader_switch(read_state_dir="yes")
        self.write_state_dir_dynamic_config()

        with self.assertLogs(configutil.log, level="WARNING") as logs:
            self.assert_dynamic_source("etc-eden")

        self.assertIn("config.edenconfig-read-state-dir", "\n".join(logs.output))

    def test_constructor_does_not_read_config_files(self) -> None:
        self.write_etc_dynamic_config("config = true\n")

        cfg = self.get_config()

        with self.assertRaisesRegex(Exception, "Malformed config"):
            cfg.get_config_value("test.source", default="")

    def test_load_eden_config_reads_etc_eden_file(self) -> None:
        self.write_etc_reader_switch()
        self.write_state_dir_dynamic_config()

        parser = configutil.load_eden_config(
            self._etc_eden_dir, self._home_dir, self._interpolate_dict
        )

        self.assertEqual(parser.get_str("test", "source", default=""), "etc-eden")

    def test_combine_mount_info_skips_missing_configured_checkout_state(self) -> None:
        cfg = self.get_config()
        checkout = config_mod.EdenCheckout(
            cfg,
            self.tmp_dir / "stale-mount",
            self._state_dir / "clients" / "stale-client",
        )

        mounts = config_mod.EdenInstance._combine_mount_info([], [checkout])

        self.assertEqual({}, mounts)

    def test_combine_mount_info_lists_types_the_daemon_no_longer_mounts(
        self,
    ) -> None:
        checkouts = []
        for scm_type in ("git", "recas"):
            client_dir = self._state_dir / "clients" / f"{scm_type}-client"
            client_dir.mkdir(parents=True)
            (client_dir / "config.toml").write_text(
                f"""
[repository]
path = "/backing-repo"
type = "{scm_type}"
"""
            )
            checkouts.append(
                config_mod.EdenCheckout(
                    self.get_config(), self.tmp_dir / f"{scm_type}-mount", client_dir
                )
            )

        mounts = config_mod.EdenInstance._combine_mount_info([], checkouts)

        self.assertEqual(
            {self.tmp_dir / "git-mount", self.tmp_dir / "recas-mount"},
            set(mounts.keys()),
        )

    def test_combine_mount_info_preserves_invalid_config_errors(self) -> None:
        cfg = self.get_config()
        client_dir = self._state_dir / "clients" / "broken-client"
        client_dir.mkdir(parents=True)
        (client_dir / "config.toml").write_text("not valid toml")
        checkout = config_mod.EdenCheckout(
            cfg,
            self.tmp_dir / "broken-mount",
            client_dir,
        )

        with self.assertRaises(config_mod.CheckoutConfigCorruptedError):
            config_mod.EdenInstance._combine_mount_info([], [checkout])

    def test_retry_removes_client_dir_after_failed_remove(self) -> None:
        client_dir = self._state_dir / "clients" / "half-removed"
        (client_dir / "local").mkdir(parents=True)
        (client_dir / "config.toml").write_text("")
        (client_dir / "SNAPSHOT").write_text("")

        with patch("shutil.rmtree", side_effect=OSError("interrupted")):
            with self.assertRaises(OSError):
                config_mod._remove_client_dir(client_dir)

        self.assertFalse((client_dir / "SNAPSHOT").exists())
        self.assertTrue((client_dir / "config.toml").exists())

        config_mod._remove_client_dir(client_dir)
        self.assertFalse(client_dir.exists())

    def test_interrupted_remove_keeps_the_intentional_unmount_marker(self) -> None:
        client_dir = self._state_dir / "clients" / "half-removed"
        (client_dir / "local").mkdir(parents=True)
        (client_dir / "SNAPSHOT").write_text("")
        (client_dir / util.INTENTIONALLY_UNMOUNTED).write_text("")
        # unlink() fails on a directory, so the removal stops at config.toml.
        (client_dir / "config.toml").mkdir()

        with self.assertRaises(OSError):
            config_mod._remove_client_dir(client_dir)

        self.assertFalse((client_dir / "local").exists())
        self.assertTrue((client_dir / util.INTENTIONALLY_UNMOUNTED).exists())

        (client_dir / "config.toml").rmdir()
        config_mod._remove_client_dir(client_dir)
        self.assertFalse(client_dir.exists())

    def test_remove_client_dir_removes_all_entries(self) -> None:
        client_dir = self._state_dir / "clients" / "removed"
        (client_dir / "local").mkdir(parents=True)
        (client_dir / "local" / "file").write_text("")
        (client_dir / "config.toml").write_text("")
        (client_dir / "SNAPSHOT").write_text("")

        config_mod._remove_client_dir(client_dir)

        self.assertFalse(client_dir.exists())

    def test_register_running_mount_accepts_only_an_unused_client_dir_of_this_instance(
        self,
    ) -> None:
        clients_dir = self._state_dir / "clients"
        orphan = clients_dir / "orphan"
        orphan.mkdir(parents=True)
        (orphan / "config.toml").write_text("")
        registered = clients_dir / "registered"
        registered.mkdir()
        (registered / "config.toml").write_text("")
        no_config = clients_dir / "no-config"
        no_config.mkdir()
        outside = self.tmp_dir / "outside"
        outside.mkdir()
        (outside / "config.toml").write_text("")
        registered_mount = self.tmp_dir / "mount"
        (self._state_dir / "config.json").write_text(
            json.dumps({str(registered_mount): "registered"})
        )
        cfg = self.get_config()
        mount = self.tmp_dir / "orphan-mount"

        self.assertFalse(cfg.can_register_running_mount(mount, registered))
        self.assertFalse(cfg.can_register_running_mount(mount, no_config))
        self.assertFalse(cfg.can_register_running_mount(mount, outside))
        self.assertFalse(cfg.can_register_running_mount(registered_mount, orphan))
        with self.assertRaises(ValueError):
            cfg.register_running_mount(mount, outside)

        self.assertTrue(cfg.can_register_running_mount(mount, orphan))
        cfg.register_running_mount(mount, orphan)
        self.assertEqual(
            {str(registered_mount): "registered", str(mount): "orphan"},
            json.loads((self._state_dir / "config.json").read_text()),
        )

    def test_remove_client_dir_already_removed(self) -> None:
        client_dir = self._state_dir / "clients" / "already-removed"

        config_mod._remove_client_dir(client_dir)

        self.assertFalse(client_dir.exists())

    def test_remove_client_dir_concurrently_removed_entry(self) -> None:
        client_dir = self._state_dir / "clients" / "racing"
        (client_dir / "local" / "ff").mkdir(parents=True)
        (client_dir / "config.toml").write_text("")
        real_rmtree = shutil.rmtree

        def concurrent_rmtree(path: Path, **kwargs: Any) -> None:
            # Another `eden rm` deletes the entry between iterdir() and rmtree().
            real_rmtree(path)
            real_rmtree(path, **kwargs)

        with patch("shutil.rmtree", side_effect=concurrent_rmtree):
            config_mod._remove_client_dir(client_dir)

        self.assertFalse(client_dir.exists())

    def test_checkout_without_protocol_defaults_to_nfs_on_macos(self) -> None:
        client_dir = self._state_dir / "clients" / "legacy-client"
        client_dir.mkdir(parents=True)
        (client_dir / "config.toml").write_text(
            """
[repository]
path = "/backing-repo"
type = "hg"
"""
        )

        with patch("sys.platform", "darwin"):
            checkout = config_mod.EdenCheckout(
                self.get_config(),
                self.tmp_dir / "legacy-mount",
                client_dir,
            )
            self.assertEqual("nfs", checkout.get_config().mount_protocol)

    def test_checkout_with_fskit_protocol_is_readable(self) -> None:
        client_dir = self._state_dir / "clients" / "fskit-client"
        client_dir.mkdir(parents=True)
        (client_dir / "config.toml").write_text(
            """
[repository]
path = "/backing-repo"
type = "hg"
protocol = "fskit"
"""
        )

        checkout = config_mod.EdenCheckout(
            self.get_config(),
            self.tmp_dir / "fskit-mount",
            client_dir,
        )
        self.assertEqual("fskit", checkout.get_config().mount_protocol)

    def test_checkout_with_unknown_catalog_type_is_readable(self) -> None:
        client_dir = self._state_dir / "clients" / "sqlite-client"
        client_dir.mkdir(parents=True)
        (client_dir / "config.toml").write_text(
            """
[repository]
path = "/backing-repo"
type = "hg"
inode-catalog-type = "Sqlite"
"""
        )

        checkout = config_mod.EdenCheckout(
            self.get_config(),
            self.tmp_dir / "sqlite-mount",
            client_dir,
        )
        self.assertEqual("sqlite", checkout.get_config().inode_catalog_type)


class SnapshotFileTest(EdenTestCaseBase):
    def write_in_progress_snapshot(
        self, from_component: bytes, to_component: bytes, pid: int
    ) -> Path:
        snapshot_path = self.tmp_dir / "SNAPSHOT"
        snapshot_path.write_bytes(
            util.SNAPSHOT_MAGIC_3
            + struct.pack(">L", pid)
            + struct.pack(">L", len(from_component))
            + from_component
            + struct.pack(">L", len(to_component))
            + to_component
        )
        return snapshot_path

    def test_in_progress_snapshot_with_equal_component_lengths(self) -> None:
        snapshot_path = self.write_in_progress_snapshot(
            util.create_filtered_rootid("a" * 40, b"null"),
            util.create_filtered_rootid("b" * 40, b"null"),
            4242,
        )
        with self.assertRaises(config_mod.InProgressCheckoutError) as context:
            config_mod.get_snapshot(snapshot_path, "filteredhg")
        self.assertEqual("a" * 40, context.exception.from_commit)
        self.assertEqual("b" * 40, context.exception.to_commit)
        self.assertEqual(4242, context.exception.pid)

    def test_in_progress_snapshot_with_different_component_lengths(self) -> None:
        snapshot_path = self.write_in_progress_snapshot(
            util.create_filtered_rootid("a" * 40, b"null"),
            util.create_filtered_rootid("b" * 40, b"V1:filter2"),
            4242,
        )
        with self.assertRaises(config_mod.InProgressCheckoutError) as context:
            config_mod.get_snapshot(snapshot_path, "filteredhg")
        self.assertEqual("a" * 40, context.exception.from_commit)
        self.assertEqual("b" * 40, context.exception.to_commit)
        self.assertEqual(4242, context.exception.pid)


class EdenConfigParserTest(unittest.TestCase):
    unsupported_value = {"dict of string to string": ""}

    def test_loading_config_with_unsupported_type_is_not_an_error(self) -> None:
        parser = EdenConfigParser()
        parser.read_dict({"test_section": {"test_option": self.unsupported_value}})

    def test_querying_bool_returns_bool(self) -> None:
        for value in [True, False]:
            with self.subTest(value=value):
                parser = EdenConfigParser()
                parser.read_dict({"test_section": {"test_option": value}})
                self.assertEqual(
                    parser.get_bool("test_section", "test_option", default=True), value
                )
                self.assertEqual(
                    parser.get_bool("test_section", "test_option", default=False), value
                )

    def test_querying_bool_with_non_boolean_value_fails(self) -> None:
        for value in ["not a boolean", "", "true", "True", 0]:
            with self.subTest(value=value):
                parser = EdenConfigParser()
                parser.read_dict({"test_section": {"test_option": value}})
                with self.assertRaises(UnexpectedType) as expectation:
                    parser.get_bool("test_section", "test_option", default=False)
                self.assertEqual(expectation.exception.section, "test_section")
                self.assertEqual(expectation.exception.option, "test_option")
                self.assertEqual(expectation.exception.value, value)
                self.assertEqual(expectation.exception.expected_type, bool)

    def test_querying_bool_with_value_of_unsupported_type_fails(self) -> None:
        parser = EdenConfigParser()
        parser.read_dict({"test_section": {"test_option": self.unsupported_value}})
        with self.assertRaises(UnexpectedType) as expectation:
            parser.get_bool("test_section", "test_option", default=False)
        self.assertEqual(expectation.exception.section, "test_section")
        self.assertEqual(expectation.exception.option, "test_option")
        self.assertEqual(expectation.exception.value, self.unsupported_value)
        self.assertEqual(expectation.exception.expected_type, bool)

    def test_querying_str_with_non_string_value_fails(self) -> None:
        parser = EdenConfigParser()
        parser.read_dict({"test_section": {"test_option": True}})
        with self.assertRaises(UnexpectedType) as expectation:
            parser.get_str("test_section", "test_option", default="")
        self.assertEqual(expectation.exception.section, "test_section")
        self.assertEqual(expectation.exception.option, "test_option")
        self.assertEqual(expectation.exception.value, True)
        self.assertEqual(expectation.exception.expected_type, str)

    def test_querying_section_str_to_str_returns_mapping(self) -> None:
        parser = EdenConfigParser()
        parser.read_dict({"test_section": {"a": "a value", "b": "b value"}})
        section = parser.get_section_str_to_str("test_section")
        self.assertCountEqual(section, {"a", "b"})
        self.assertEqual(section["a"], "a value")
        self.assertEqual(section["b"], "b value")

    def test_querying_section_str_to_any_fails_if_option_has_unsupported_type(
        self,
    ) -> None:
        parser = EdenConfigParser()
        parser.read_dict({"test_section": {"unsupported": self.unsupported_value}})
        with self.assertRaises(UnexpectedType) as expectation:
            parser.get_section_str_to_any("test_section")
        self.assertEqual(expectation.exception.section, "test_section")
        self.assertEqual(expectation.exception.option, "unsupported")
        self.assertEqual(expectation.exception.value, self.unsupported_value)
        self.assertIsNone(expectation.exception.expected_type)

    def test_querying_section_str_to_any_interpolates_options(self) -> None:
        parser = EdenConfigParser(
            interpolation=EdenConfigInterpolator({"USER": "alice"})
        )
        parser.read_dict({"test_section": {"test_option": "hello ${USER}"}})
        section = parser.get_section_str_to_any("test_section")
        self.assertEqual(section.get("test_option"), "hello alice")

    def test_querying_section_str_to_any_returns_any_supported_type(self) -> None:
        parser = EdenConfigParser()
        parser.read_dict(
            {
                "test_section": {
                    "bool_option": True,
                    "string_array_option": ["hello", "world"],
                    "string_option": "hello",
                }
            }
        )
        section = parser.get_section_str_to_any("test_section")
        self.assertEqual(section["bool_option"], True)
        self.assertEqual(list(section["string_array_option"]), ["hello", "world"])
        self.assertEqual(section["string_option"], "hello")

    def test_querying_section_str_to_str_with_non_string_value_fails(self) -> None:
        parser = EdenConfigParser()
        parser.read_dict({"test_section": {"a": False}})
        with self.assertRaises(UnexpectedType) as expectation:
            parser.get_section_str_to_str("test_section")
        self.assertEqual(expectation.exception.section, "test_section")
        self.assertEqual(expectation.exception.option, "a")
        self.assertEqual(expectation.exception.value, False)
        self.assertEqual(expectation.exception.expected_type, str)

    def test_querying_section_str_to_str_of_missing_section_fails(self) -> None:
        parser = EdenConfigParser()
        parser.read_dict({"test_section": {"a": "a value"}})
        with self.assertRaises(configparser.NoSectionError) as expectation:
            parser.get_section_str_to_str("not_test_section")
        section: str = expectation.exception.section
        self.assertEqual(section, "not_test_section")

    def test_querying_strs_with_empty_array_returns_empty_sequence(self) -> None:
        parser = EdenConfigParser()
        parser.read_dict({"test_section": {"test_option": []}})
        self.assertEqual(
            list(
                parser.get_strs(
                    "test_section", "test_option", default=["default value"]
                )
            ),
            [],
        )

    def test_querying_strs_with_array_of_strings_returns_strs(self) -> None:
        parser = EdenConfigParser()
        parser.read_dict({"test_section": {"test_option": ["first", "second", "3rd"]}})
        self.assertEqual(
            list(parser.get_strs("test_section", "test_option", default=[])),
            ["first", "second", "3rd"],
        )

    def test_querying_strs_with_array_of_non_strings_fails(self) -> None:
        parser = EdenConfigParser()
        parser.read_dict({"test_section": {"test_option": [123]}})
        with self.assertRaises(UnexpectedType) as expectation:
            parser.get_strs("test_section", "test_option", default=[])
        self.assertEqual(expectation.exception.section, "test_section")
        self.assertEqual(expectation.exception.option, "test_option")
        self.assertEqual(expectation.exception.value, [123])
        self.assertEqual(expectation.exception.expected_type, configutil.Strs)

    def test_querying_missing_value_as_strs_returns_default(self) -> None:
        parser = EdenConfigParser()
        parser.read_dict({"test_section": {"bogus_option": []}})
        self.assertEqual(
            list(
                parser.get_strs(
                    "test_section", "missing_option", default=["default value"]
                )
            ),
            ["default value"],
        )

    def test_str_sequences_are_interpolated(self) -> None:
        parser = EdenConfigParser(
            interpolation=EdenConfigInterpolator({"USER": "alice"})
        )
        parser.read_dict(
            {
                "test_section": {
                    "test_option": ["sudo", "-u", "${USER}", "echo", "Hello, ${USER}!"]
                }
            }
        )
        self.assertEqual(
            list(parser.get_strs("test_section", "test_option", default=[])),
            ["sudo", "-u", "alice", "echo", "Hello, alice!"],
        )

    def test_unexpected_type_error_messages_are_helpful(self) -> None:
        self.assertEqual(
            'Expected boolean for telemetry.enable-inodetracebus, but got string: "true"',
            str(
                UnexpectedType(
                    section="telemetry",
                    option="enable-inodetracebus",
                    value="true",
                    expected_type=bool,
                )
            ),
        )

        self.assertEqual(
            "Expected string for repository myrepo.path, but got boolean: true",
            str(
                UnexpectedType(
                    section="repository myrepo",
                    option="path",
                    value=True,
                    expected_type=str,
                )
            ),
        )

        self.assertRegex(
            str(
                UnexpectedType(
                    section="section", option="option", value={}, expected_type=None
                )
            ),
            r"^Unexpected dict for section.option: \{\s*\}$",
        )

        self.assertEqual(
            "Expected array of strings for service.command, but got array: [ 123,]",
            str(
                UnexpectedType(
                    section="service",
                    option="command",
                    value=[123],
                    expected_type=configutil.Strs,
                )
            ),
        )


class EdenInstanceConstructionTest(unittest.TestCase):
    def test_full_cmd_line(self) -> None:
        cmdline = [
            b"/usr/local/libexec/eden/edenfs",
            b"--edenfs",
            b"--edenDir",
            b"/data/users/testuser/.eden",
            b"--etcEdenDir",
            b"/etc/eden",
            b"--configPath",
            b"/home/testuser/.edenrc",
            b"--edenfsctlPath",
            b"/usr/local/bin/edenfsctl",
            b"--takeover",
            b"",
        ]
        instance = config_mod.eden_instance_from_cmdline(cmdline)
        self.assertEqual(instance.state_dir, Path("/data/users/testuser/.eden"))
        self.assertEqual(instance.etc_eden_dir, Path("/etc/eden"))
        self.assertEqual(instance.home_dir, Path("/home/testuser/"))

    @patch("eden.fs.cli.config.EdenInstance.read_configs")
    def test_sparse_cmd_line(self, config: Mock) -> None:
        # We need to mock out the config
        # Otherwise it will prioritize using the user's config on disk
        config.return_value = configutil.EdenConfigParser(
            interpolation=configinterpolator.EdenConfigInterpolator({})
        )
        cmdline = [
            b"/usr/local/libexec/eden/edenfs",
            b"--edenfs",
            b"--etcEdenDir",
            b"/etc/eden",
            b"--configPath",
            b"/home/testuser/.edenrc",
            b"--edenfsctlPath",
            b"/usr/local/bin/edenfsctl",
            b"--takeover",
            b"",
        ]
        instance = config_mod.eden_instance_from_cmdline(cmdline)

        self.assertEqual(
            instance.state_dir, Path("/home/testuser/local/.eden").resolve()
        )
        self.assertEqual(instance.etc_eden_dir, Path("/etc/eden"))
        self.assertEqual(instance.home_dir, Path("/home/testuser/"))

    @patch("eden.fs.cli.config.EdenInstance.read_configs")
    def test_malformed_cmd_line(self, config: Mock) -> None:
        config.return_value = configutil.EdenConfigParser(
            interpolation=configinterpolator.EdenConfigInterpolator({})
        )
        cmdline = [
            b"/usr/local/libexec/eden/edenfs",
            b"--configPath",
            b"/home/testuser/.edenrc",
        ]
        instance = config_mod.eden_instance_from_cmdline(cmdline)

        self.assertEqual(
            instance.state_dir, Path("/home/testuser/local/.eden").resolve()
        )
        self.assertEqual(instance.etc_eden_dir, Path("/etc/eden"))
        self.assertEqual(instance.home_dir, Path("/home/testuser/"))


class FuseTransportMismatchTest(unittest.TestCase):
    def make_instance(
        self,
        config: Dict[str, FakeConfigValue],
        transports: Dict[str, str],
    ) -> FakeFuseTransportInstance:
        mounts = {
            Path(path): config_mod.ListMountInfo(
                path=Path(path),
                data_dir=Path(f"/eden/client{path}"),
                state=None,
                configured=True,
                backing_repo=None,
                fs_channel_type="fuse",
                fuse_transport=transport,
            )
            for path, transport in transports.items()
        }
        return FakeFuseTransportInstance(config, mounts)

    @patch("os.uname")
    def test_detects_devfuse_to_iouring_mismatch(self, mock_uname: MagicMock) -> None:
        FakeUname = namedtuple("FakeUname", ["release"])
        mock_uname.return_value = FakeUname(release="6.13.2-0_fbk7")
        instance = self.make_instance(
            {
                "fuse.use-io-uring": True,
                "fuse.io-uring-kernel-release-regex": r"^6\.13\.",
            },
            {"/mnt/eden": "devfuse"},
        )

        with patch("sys.platform", "linux"):
            mismatches = config_mod.get_fuse_transport_mismatches(instance)

        self.assertEqual(
            [
                config_mod.FuseTransportMismatch(
                    mount=Path("/mnt/eden"),
                    active_transport="devfuse",
                    desired_transport="io_uring",
                )
            ],
            mismatches,
        )

    @patch("os.uname")
    def test_detects_iouring_to_devfuse_mismatch(self, mock_uname: MagicMock) -> None:
        FakeUname = namedtuple("FakeUname", ["release"])
        mock_uname.return_value = FakeUname(release="6.13.2-0_fbk7")
        instance = self.make_instance(
            {"fuse.use-io-uring": False},
            {"/mnt/eden": "io_uring"},
        )

        with patch("sys.platform", "linux"):
            mismatches = config_mod.get_fuse_transport_mismatches(instance)

        self.assertEqual(
            [
                config_mod.FuseTransportMismatch(
                    mount=Path("/mnt/eden"),
                    active_transport="io_uring",
                    desired_transport="devfuse",
                )
            ],
            mismatches,
        )

    def test_nfs_mounts_follow_use_uds(self) -> None:
        instance = self.make_instance(
            {"nfs.use-uds": True, "nfs.restart-on-transport-mismatch": True},
            {},
        )
        instance._mounts = {
            Path("/mnt/eden"): config_mod.ListMountInfo(
                path=Path("/mnt/eden"),
                data_dir=Path("/eden/client/mnt/eden"),
                state=None,
                configured=True,
                backing_repo=None,
                fs_channel_type="nfs3",
                nfs_transport="tcp",
            )
        }

        self.assertEqual(
            [
                config_mod.TransportMismatch(
                    mount=Path("/mnt/eden"),
                    active_transport="tcp",
                    desired_transport="unix",
                    channel="nfs",
                )
            ],
            config_mod.get_nfs_transport_mismatches(instance),
        )
        with patch("sys.platform", "darwin"):
            self.assertEqual(
                config_mod.get_nfs_transport_mismatches(instance),
                config_mod.get_transport_mismatches(instance),
            )

        instance._config["nfs.restart-on-transport-mismatch"] = False
        with patch("sys.platform", "darwin"):
            self.assertEqual([], config_mod.get_transport_mismatches(instance))

    @patch("os.uname")
    def test_disallowed_kernel_desires_devfuse(self, mock_uname: MagicMock) -> None:
        FakeUname = namedtuple("FakeUname", ["release"])
        mock_uname.return_value = FakeUname(release="6.16.1-0_fbk2")
        instance = self.make_instance(
            {
                "fuse.use-io-uring": True,
                "fuse.io-uring-kernel-release-regex": r"^6\.13\.",
            },
            {"/mnt/eden": "devfuse"},
        )

        with patch("sys.platform", "linux"):
            self.assertEqual("devfuse", config_mod.get_desired_fuse_transport(instance))
            self.assertEqual([], config_mod.get_fuse_transport_mismatches(instance))

    def test_non_linux_has_no_desired_fuse_transport(self) -> None:
        instance = self.make_instance(
            {
                "fuse.use-io-uring": True,
                "fuse.io-uring-kernel-release-regex": r"^6\.13\.",
            },
            {"/mnt/eden": "devfuse"},
        )

        with patch("sys.platform", "darwin"):
            self.assertIsNone(config_mod.get_desired_fuse_transport(instance))
            self.assertEqual([], config_mod.get_fuse_transport_mismatches(instance))
