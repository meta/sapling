#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# pyre-strict

import argparse
import contextlib
import errno
import io
import json
import os
import unittest
from pathlib import Path
from typing import Optional, Tuple
from unittest.mock import MagicMock, patch

import toml
from eden.fs.cli import (
    config as config_mod,
    main as main_mod,
    redirect as redirect_mod,
    telemetry,
    util,
)
from eden.fs.cli.config import (
    CheckoutConfig,
    DEFAULT_REVISION,
    EdenCheckout,
    EdenInstance,
)
from eden.fs.service.eden.thrift_types import MountInfo, MountState
from eden.test_support.temporary_directory import TemporaryDirectoryMixin
from fb303_core.thrift_types import fb303_status
from thrift.python.exceptions import TransportError, TransportErrorType

from .lib.output import TestOutput


class GlobalOptionEnvDefaultsTest(unittest.TestCase):
    def parse_args(self, *args: str) -> argparse.Namespace:
        return main_mod.create_parser().parse_args(list(args))

    def test_global_options_use_env_defaults(self) -> None:
        with patch.dict(
            os.environ,
            {
                "EDENFSCTL_CONFIG_DIR": "/env/config",
                "EDENFSCTL_ETC_EDEN_DIR": "/env/etc",
                "EDENFSCTL_HOME_DIR": "/env/home",
            },
        ):
            args = self.parse_args("--version")

        self.assertEqual(args.config_dir, "/env/config")
        self.assertEqual(args.etc_eden_dir, "/env/etc")
        self.assertEqual(args.home_dir, "/env/home")

    def test_explicit_global_options_override_env_defaults(self) -> None:
        with patch.dict(
            os.environ,
            {
                "EDENFSCTL_CONFIG_DIR": "/env/config",
                "EDENFSCTL_ETC_EDEN_DIR": "/env/etc",
                "EDENFSCTL_HOME_DIR": "/env/home",
            },
        ):
            args = self.parse_args(
                "--config-dir",
                "/flag/config",
                "--etc-eden-dir",
                "/flag/etc",
                "--home-dir",
                "/flag/home",
                "--version",
            )

        self.assertEqual(args.config_dir, "/flag/config")
        self.assertEqual(args.etc_eden_dir, "/flag/etc")
        self.assertEqual(args.home_dir, "/flag/home")

    def test_env_defaults_expand_vars_and_user(self) -> None:
        with patch.dict(
            os.environ,
            {
                "HOME": "/env/home-dir",
                "EDENFSCTL_TEST_ROOT": "/env/root",
                "EDENFSCTL_CONFIG_DIR": "$EDENFSCTL_TEST_ROOT/config",
                "EDENFSCTL_ETC_EDEN_DIR": "~/etc",
                "EDENFSCTL_HOME_DIR": "$EDENFSCTL_TEST_ROOT/home",
            },
        ):
            args = self.parse_args("--version")

        self.assertEqual(args.config_dir, "/env/root/config")
        self.assertEqual(args.etc_eden_dir, "/env/home-dir/etc")
        self.assertEqual(args.home_dir, "/env/root/home")

    def test_explicit_global_options_expand_like_env_defaults(self) -> None:
        with patch.dict(
            os.environ,
            {
                "HOME": "/flag/home-dir",
                "EDENFSCTL_TEST_ROOT": "/flag/root",
                "EDENFSCTL_CONFIG_DIR": "/env/config",
                "EDENFSCTL_ETC_EDEN_DIR": "/env/etc",
                "EDENFSCTL_HOME_DIR": "/env/home",
            },
        ):
            args = self.parse_args(
                "--config-dir",
                "$EDENFSCTL_TEST_ROOT/config",
                "--etc-eden-dir",
                "~/etc",
                "--home-dir",
                "$EDENFSCTL_TEST_ROOT/home",
                "--version",
            )

        self.assertEqual(args.config_dir, "/flag/root/config")
        self.assertEqual(args.etc_eden_dir, "/flag/home-dir/etc")
        self.assertEqual(args.home_dir, "/flag/root/home")

    def test_empty_env_defaults_are_ignored(self) -> None:
        with patch.dict(
            os.environ,
            {
                "EDENFSCTL_CONFIG_DIR": "",
                "EDENFSCTL_ETC_EDEN_DIR": "",
                "EDENFSCTL_HOME_DIR": "",
            },
        ):
            args = self.parse_args("--version")

        self.assertIsNone(args.config_dir)
        self.assertIsNone(args.etc_eden_dir)
        self.assertIsNone(args.home_dir)

    def test_env_default_paths_are_expanded(self) -> None:
        with patch.dict(
            os.environ,
            {
                "EDENFSCTL_CONFIG_DIR": "$EDEN_TEST_BASE/config",
                "EDEN_TEST_BASE": "/expanded/base",
                "HOME": "/home/test",
            },
        ):
            args = self.parse_args("--version")

        self.assertEqual(args.config_dir, "/expanded/base/config")

    def test_explicit_flag_paths_are_expanded(self) -> None:
        with patch.dict(
            os.environ,
            {"EDEN_TEST_BASE": "/expanded/base", "HOME": "/home/test"},
            clear=False,
        ):
            args = self.parse_args("--config-dir", "$EDEN_TEST_BASE/cfg", "--version")

        self.assertEqual(args.config_dir, "/expanded/base/cfg")


# pyrefly: ignore [inconsistent-inheritance]
class UnmountRedirectionsTest(unittest.TestCase, TemporaryDirectoryMixin):
    def test_uses_global_path_environment_defaults(self) -> None:
        for policy_path in ("home/.edenrc", "etc/edenfs.rc"):
            with self.subTest(policy_path=policy_path):
                root = Path(self.make_temporary_directory()).resolve()
                checkout = root / "checkout"
                client = root / "state" / "clients" / "checkout"
                client.mkdir(parents=True)
                (root / "home").mkdir()
                (root / "etc").mkdir()
                for name in ("remove", "keep"):
                    (checkout / name).mkdir(parents=True)
                    (checkout / name / "file").write_text("contents\n")
                (root / "state" / "config.json").write_text(
                    json.dumps({str(checkout): "checkout"})
                )
                (client / "config.toml").write_text(
                    toml.dumps(
                        {
                            "repository": {"path": str(root / "backing"), "type": "hg"},
                            "redirections": {"remove": "bind", "keep": "bind"},
                        }
                    )
                )
                for path, allowed in ((".edenrc", "keep"), (policy_path, "remove")):
                    (root / path).write_text(
                        toml.dumps(
                            {
                                "redirections": {
                                    "redirect-fixup-deletable-paths": [allowed]
                                }
                            }
                        )
                    )

                with patch.dict(
                    os.environ,
                    {
                        "HOME": str(root),
                        "EDENFSCTL_CONFIG_DIR": str(root / "state"),
                        "EDENFSCTL_ETC_EDEN_DIR": str(root / "etc"),
                        "EDENFSCTL_HOME_DIR": str(root / "home"),
                    },
                ):
                    main_mod.unmount_redirections_for_path(str(checkout), True)

                self.assertFalse((checkout / "remove").exists())
                self.assertEqual("contents\n", (checkout / "keep" / "file").read_text())


class CloneProtocolDefaultTest(unittest.TestCase):
    def test_platform_default(self) -> None:
        cases = (
            ("darwin", True, util.NFS_MOUNT_PROTOCOL_STRING),
            ("linux", False, util.FUSE_MOUNT_PROTOCOL_STRING),
            ("win32", False, util.PRJFS_MOUNT_PROTOCOL_STRING),
        )

        for platform, use_nfs, protocol in cases:
            with (
                self.subTest(platform=platform),
                patch.object(main_mod.sys, "platform", platform),
            ):
                args = main_mod.create_parser().parse_args(["clone", "repo", "path"])
                self.assertEqual(args.nfs, use_nfs)
                self.assertEqual(util.get_protocol(args.nfs), protocol)


class RestartTest(unittest.TestCase):
    def make_restart_cmd(self) -> main_mod.RestartCmd:
        restart_cmd = main_mod.RestartCmd(argparse.ArgumentParser())
        # pyrefly: ignore [missing-attribute]
        restart_cmd.args = argparse.Namespace(
            allow_root=False,
            daemon_binary=None,
            force_restart=False,
            migrate_to=None,
            only_if_idle=False,
            preserved_vars=None,
            prompt=False,
        )
        return restart_cmd

    def make_telemetry_logger(self) -> telemetry.TestTelemetryLogger:
        telemetry_logger = telemetry.TestTelemetryLogger()
        telemetry_logger.samples = []
        return telemetry_logger

    def test_graceful_restart_falls_back_on_transport_mismatch(self) -> None:
        restart_cmd = self.make_restart_cmd()
        telemetry_logger = self.make_telemetry_logger()
        instance = MagicMock()
        instance.state_dir = Path("/home/test/.eden")
        instance.get_telemetry_logger.return_value = telemetry_logger
        instance.check_health.return_value = MagicMock(pid=1234)
        mismatch = config_mod.FuseTransportMismatch(
            mount=Path("/mnt/eden"),
            active_transport="devfuse",
            desired_transport="io_uring",
        )

        with (
            patch.object(
                config_mod,
                "get_fuse_transport_mismatches",
                return_value=[mismatch],
            ),
            patch.object(
                config_mod,
                "is_fuse_transport_mismatch_restart_enabled",
                return_value=True,
            ),
            patch.object(main_mod, "remove_legacyephemeral_checkouts") as remove_legacy,
            patch.object(restart_cmd, "_full_restart", return_value=0) as full_restart,
        ):
            # pyrefly: ignore [missing-attribute]
            self.assertEqual(0, restart_cmd._graceful_restart(instance))

        remove_legacy.assert_not_called()
        full_restart.assert_called_once_with(
            instance,
            1234,
            None,
            False,
            False,
        )
        instance.log_sample.assert_called_once_with(
            "full_restart",
            success=True,
            triggered_by="fuse_transport_mismatch",
        )
        self.assertEqual(1, len(telemetry_logger.samples))
        telemetry_sample = telemetry_logger.samples[0]
        self.assertEqual("fuse_transport_mismatch", telemetry_sample.strings["reason"])
        self.assertEqual(
            "devfuse_to_io_uring",
            telemetry_sample.strings["transport_name"],
        )

    def test_graceful_restart_reports_a_refused_takeover(self) -> None:
        restart_cmd = self.make_restart_cmd()
        telemetry_logger = self.make_telemetry_logger()
        instance = MagicMock()
        instance.state_dir = Path("/home/test/.eden")
        instance.get_telemetry_logger.return_value = telemetry_logger
        instance.check_health.return_value = MagicMock(pid=1234)

        with (
            patch.object(config_mod, "get_transport_mismatches", return_value=[]),
            patch.object(main_mod, "remove_legacyephemeral_checkouts"),
            patch.object(
                main_mod.daemon, "gracefully_restart_edenfs_service", return_value=1
            ),
            patch.object(main_mod.daemon, "takeover_was_refused", return_value=True),
            patch.object(main_mod, "wait_for_instance_healthy"),
        ):
            self.assertEqual(
                main_mod.daemon.TAKEOVER_REFUSED_EXIT_CODE,
                # pyrefly: ignore [missing-attribute]
                restart_cmd._graceful_restart(instance),
            )

        self.assertEqual(1, len(telemetry_logger.samples))

    def test_graceful_restart_logs_the_old_daemon_error(self) -> None:
        restart_cmd = self.make_restart_cmd()
        telemetry_logger = self.make_telemetry_logger()
        instance = MagicMock()
        instance.state_dir = Path("/home/test/.eden")
        instance.get_telemetry_logger.return_value = telemetry_logger
        instance.check_health.return_value = MagicMock(pid=1234)
        # This refusal does not carry the refusal marker, so the restart is
        # reported as failed with the old daemon resumed.
        daemon_error = (
            "Installed SIGBUS retry handler with a process-wide budget of 5\n"
            "Requesting existing edenfs process to gracefully transfer its "
            "mount points...\n"
            "error starting EdenFS: std::runtime_error: std::runtime_error: "
            "can only perform graceful restart when all mount points are "
            "initialized"
        )

        with (
            patch.object(config_mod, "get_transport_mismatches", return_value=[]),
            patch.object(main_mod, "remove_legacyephemeral_checkouts"),
            patch.object(
                main_mod.daemon, "gracefully_restart_edenfs_service", return_value=1
            ),
            patch.object(main_mod.daemon, "_last_daemon_error", daemon_error),
            patch.object(main_mod, "wait_for_instance_healthy"),
        ):
            # pyrefly: ignore [missing-attribute]
            self.assertEqual(1, restart_cmd._graceful_restart(instance))

        self.assertEqual(1, len(telemetry_logger.samples))
        telemetry_sample = telemetry_logger.samples[0]
        self.assertEqual(
            "Graceful restart failed, and old EdenFS process resumed",
            telemetry_sample.strings["error"],
        )
        self.assertEqual(daemon_error, telemetry_sample.strings["error_reason"])

    def test_graceful_restart_falls_back_on_nfs_transport_mismatch(self) -> None:
        restart_cmd = self.make_restart_cmd()
        telemetry_logger = self.make_telemetry_logger()
        instance = MagicMock()
        instance.state_dir = Path("/home/test/.eden")
        instance.get_telemetry_logger.return_value = telemetry_logger
        instance.check_health.return_value = MagicMock(pid=1234)
        mismatch = config_mod.TransportMismatch(
            mount=Path("/mnt/eden"),
            active_transport="tcp",
            desired_transport="unix",
            channel="nfs",
        )

        with (
            patch.object(
                config_mod,
                "is_fuse_transport_mismatch_restart_enabled",
                return_value=False,
            ),
            patch.object(
                config_mod,
                "is_nfs_transport_mismatch_restart_enabled",
                return_value=True,
            ),
            patch.object(
                config_mod,
                "get_nfs_transport_mismatches",
                return_value=[mismatch],
            ),
            patch.object(restart_cmd, "_full_restart", return_value=0),
        ):
            # pyrefly: ignore [missing-attribute]
            self.assertEqual(0, restart_cmd._graceful_restart(instance))

        instance.log_sample.assert_called_once_with(
            "full_restart",
            success=True,
            triggered_by="nfs_transport_mismatch",
        )
        telemetry_sample = telemetry_logger.samples[0]
        self.assertEqual("nfs_transport_mismatch", telemetry_sample.strings["reason"])
        self.assertEqual("tcp_to_unix", telemetry_sample.strings["transport_name"])

    def test_graceful_restart_skips_transport_check_when_disabled(self) -> None:
        restart_cmd = self.make_restart_cmd()
        telemetry_logger = self.make_telemetry_logger()
        instance = MagicMock()
        instance.state_dir = Path("/home/test/.eden")
        instance.get_telemetry_logger.return_value = telemetry_logger

        with (
            patch.object(
                config_mod,
                "is_fuse_transport_mismatch_restart_enabled",
                return_value=False,
            ),
            patch.object(
                config_mod,
                "is_nfs_transport_mismatch_restart_enabled",
                return_value=False,
            ),
            patch.object(
                config_mod,
                "get_fuse_transport_mismatches",
                side_effect=AssertionError("transport mismatch check should be gated"),
            ) as get_mismatches,
            patch.object(main_mod, "remove_legacyephemeral_checkouts"),
            patch.object(
                main_mod.daemon,
                "gracefully_restart_edenfs_service",
                return_value=0,
            ),
        ):
            # pyrefly: ignore [missing-attribute]
            self.assertEqual(0, restart_cmd._graceful_restart(instance))

        get_mismatches.assert_not_called()
        self.assertEqual(1, len(telemetry_logger.samples))
        telemetry_sample = telemetry_logger.samples[0]
        self.assertNotIn("reason", telemetry_sample.strings)
        self.assertNotIn("transport_name", telemetry_sample.strings)

    def make_std_stream_mock(self, isatty: bool) -> MagicMock:
        stream = MagicMock()
        stream.isatty.return_value = isatty
        return stream

    def test_full_restart_skips_prompt_when_stdout_is_not_a_tty(self) -> None:
        restart_cmd = self.make_restart_cmd()
        instance = MagicMock()
        stdout_mock = self.make_std_stream_mock(False)

        with (
            patch.object(main_mod.sys, "stdin", self.make_std_stream_mock(True)),
            patch.object(main_mod.sys, "stdout", stdout_mock),
            patch.object(main_mod, "prompt_confirmation") as prompt_confirmation,
            patch.object(restart_cmd, "_do_stop") as do_stop,
            patch.object(
                restart_cmd, "_finish_restart", return_value=0
            ) as finish_restart,
        ):
            self.assertEqual(
                # pyrefly: ignore [missing-attribute]
                0,
                # pyrefly: ignore [missing-attribute]
                restart_cmd._full_restart(instance, 1234, None, True, False),
            )

        prompt_confirmation.assert_not_called()
        do_stop.assert_called_once_with(
            instance, 1234, timeout=main_mod.DEFAULT_STOP_TIMEOUT
        )
        finish_restart.assert_called_once_with(instance, allow_root=False)
        written = "".join(str(c.args[0]) for c in stdout_mock.write.call_args_list)
        self.assertIn("skipping confirmation", written)

    def test_full_restart_prompts_when_stdin_and_stdout_are_ttys(self) -> None:
        restart_cmd = self.make_restart_cmd()
        instance = MagicMock()

        with (
            patch.object(main_mod.sys, "stdin", self.make_std_stream_mock(True)),
            patch.object(main_mod.sys, "stdout", self.make_std_stream_mock(True)),
            patch.object(
                main_mod, "prompt_confirmation", return_value=False
            ) as prompt_confirmation,
            patch.object(restart_cmd, "_do_stop") as do_stop,
        ):
            self.assertEqual(
                # pyrefly: ignore [missing-attribute]
                1,
                # pyrefly: ignore [missing-attribute]
                restart_cmd._full_restart(instance, 1234, None, True, False),
            )

        prompt_confirmation.assert_called_once_with("Proceed?")
        do_stop.assert_not_called()


class StartWithUnresponsiveLockHolderTest(unittest.TestCase):
    """Tests `eden start` when a live edenfs process holds the lock but does not
    answer Thrift. `check_health()` reports this state as STOPPED."""

    def run_start_with_unresponsive_lock_holder(
        self,
        flags: Tuple[str, ...],
        wait_error: Optional[Exception] = None,
        health_after_wait: Optional[util.HealthStatus] = None,
        lock_held: bool = True,
    ) -> Tuple[int, MagicMock, str]:
        """Run `eden start` with `flags`.

        Returns the exit code, the mock of `start_edenfs_service`, and stderr.
        `wait_error` is the exception that the mock of `wait_for_instance_healthy`
        raises. When it is None, the mock returns an `ALIVE` status.
        `health_after_wait` is the result of the second `check_health()` call.
        When it is None, the second call also returns `STOPPED`.
        `lock_held` is the result of `is_lock_held()`.
        """
        parser = argparse.ArgumentParser()
        start_cmd = main_mod.StartCmd(parser)
        start_cmd.setup_parser(parser)
        args = parser.parse_args(list(flags))

        instance = MagicMock()
        instance.get_mount_paths.return_value = ["/data/users/test/fbsource"]
        stopped = util.HealthStatus(
            fb303_status.STOPPED, pid=1234, uptime=None, detail=""
        )
        instance.check_health.side_effect = [stopped, health_after_wait or stopped]
        healthy = util.HealthStatus(fb303_status.ALIVE, pid=1234, uptime=1.0, detail="")
        stderr = io.StringIO()
        with (
            patch.object(main_mod, "get_eden_instance", return_value=instance),
            patch.object(main_mod, "remove_legacyephemeral_checkouts"),
            patch.object(util, "is_lock_held", return_value=lock_held),
            patch.object(
                main_mod.daemon_util,
                "find_daemon_binary",
                return_value="/usr/local/libexec/eden/edenfs",
            ),
            patch.object(
                main_mod.daemon, "start_edenfs_service", return_value=1
            ) as start_service,
            patch.object(
                main_mod,
                "wait_for_instance_healthy",
                return_value=healthy,
                side_effect=wait_error,
            ),
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(stderr),
        ):
            exit_code = start_cmd.run(args)
        # pyrefly: ignore [bad-return]
        return exit_code, start_service, stderr.getvalue()

    def test_if_necessary_waits_for_an_unresponsive_lock_holder(self) -> None:
        exit_code, start_service, _ = self.run_start_with_unresponsive_lock_holder(
            ("--if-necessary",)
        )

        self.assertEqual((0, 0), (exit_code, start_service.call_count))

    def test_if_not_running_waits_for_an_unresponsive_lock_holder(self) -> None:
        exit_code, start_service, _ = self.run_start_with_unresponsive_lock_holder(
            ("--if-not-running",)
        )

        self.assertEqual((0, 0), (exit_code, start_service.call_count))

    def test_if_not_running_fails_when_the_lock_holder_stays_unresponsive(
        self,
    ) -> None:
        exit_code, start_service, _ = self.run_start_with_unresponsive_lock_holder(
            ("--if-not-running",),
            wait_error=util.EdenStartError(
                "timed out waiting for edenfs to become healthy"
            ),
        )

        self.assertEqual(
            (main_mod.EX_DAEMON_UNRESPONSIVE, 0),
            (exit_code, start_service.call_count),
        )

    def run_if_necessary_with_health_after_timeout(
        self, health_after_wait: util.HealthStatus
    ) -> Tuple[int, MagicMock, str]:
        return self.run_start_with_unresponsive_lock_holder(
            ("--if-necessary",),
            wait_error=util.EdenStartError(
                "timed out waiting for edenfs to become healthy"
            ),
            health_after_wait=health_after_wait,
        )

    def test_if_necessary_starts_a_daemon_when_the_lock_holder_exits(self) -> None:
        exit_code, start_service, stderr = (
            self.run_if_necessary_with_health_after_timeout(
                util.HealthStatus(fb303_status.DEAD, pid=None, uptime=None, detail="")
            )
        )

        self.assertEqual((1, 1), (exit_code, start_service.call_count))
        self.assertNotIn("holds the lock", stderr)

    def test_if_necessary_succeeds_when_the_daemon_is_starting(self) -> None:
        exit_code, start_service, stderr = (
            self.run_if_necessary_with_health_after_timeout(
                util.HealthStatus(
                    fb303_status.STARTING, pid=1234, uptime=1.0, detail=""
                )
            )
        )

        self.assertEqual((0, 0), (exit_code, start_service.call_count))
        self.assertEqual("", stderr)

    def test_if_necessary_succeeds_when_the_daemon_is_healthy_after_the_wait(
        self,
    ) -> None:
        exit_code, start_service, stderr = (
            self.run_if_necessary_with_health_after_timeout(
                util.HealthStatus(fb303_status.ALIVE, pid=1234, uptime=1.0, detail="")
            )
        )

        self.assertEqual((0, 0), (exit_code, start_service.call_count))
        self.assertEqual("", stderr)

    def test_start_does_not_launch_a_second_daemon(self) -> None:
        exit_code, start_service, _ = self.run_start_with_unresponsive_lock_holder(())

        self.assertEqual(
            (main_mod.EX_DAEMON_UNRESPONSIVE, 0),
            (exit_code, start_service.call_count),
        )

    def test_start_launches_a_daemon_when_no_process_holds_the_lock(self) -> None:
        exit_code, start_service, stderr = self.run_start_with_unresponsive_lock_holder(
            (), lock_held=False
        )

        self.assertEqual((1, 1), (exit_code, start_service.call_count))
        self.assertNotIn("holds the lock", stderr)

    def test_start_reports_the_unresponsive_lock_holder_error(self) -> None:
        with patch.object(main_mod.error_report, "record") as record:
            self.run_start_with_unresponsive_lock_holder(())

        record.assert_called_once()
        self.assertIn("pid 1234 holds the lock", record.call_args.args[0])

    def test_takeover_still_starts_a_daemon(self) -> None:
        exit_code, start_service, _ = self.run_start_with_unresponsive_lock_holder(
            ("--takeover",)
        )

        self.assertEqual((1, 1), (exit_code, start_service.call_count))

    def test_start_tells_how_to_restart_an_unresponsive_lock_holder(self) -> None:
        _, _, stderr = self.run_start_with_unresponsive_lock_holder(())

        self.assertIn("pid 1234 holds the lock", stderr)
        self.assertIn("eden restart --force", stderr)


class ListTest(unittest.TestCase):
    def test_no_mounts(self) -> None:
        out = TestOutput()
        mounts = EdenInstance._combine_mount_info([], [])
        # pyrefly: ignore [missing-attribute]
        main_mod.ListCmd.print_mounts(out, mounts)
        self.assertEqual(out.getvalue(), "")

    def test_list_mounts_no_backing_repos(self) -> None:
        self.maxDiff = None

        thrift_mounts = [
            MountInfo(
                mountPoint=b"/data/users/johndoe/mercurial",
                edenClientPath=b"/home/johndoe/.eden/clients/mercurial",
                state=MountState.RUNNING,
                visibleInDaemonNamespace=True,
            ),
            MountInfo(
                mountPoint=b"/data/users/johndoe/git",
                edenClientPath=b"/home/johndoe/.eden/clients/git",
                state=MountState.SHUTTING_DOWN,
            ),
            MountInfo(
                mountPoint=b"/data/users/johndoe/apache",
                edenClientPath=b"/home/johndoe/.eden/clients/apache",
                state=MountState.RUNNING,
                visibleInDaemonNamespace=False,
            ),
            MountInfo(
                mountPoint=b"/data/users/johndoe/configs",
                edenClientPath=b"/home/johndoe/.eden/clients/configs",
                state=MountState.INITIALIZING,
            ),
            MountInfo(
                mountPoint=b"/data/users/johndoe/repos/linux",
                edenClientPath=b"/home/johndoe/.eden/clients/linux",
                state=MountState.RUNNING,
            ),
            MountInfo(
                mountPoint=b"/data/users/johndoe/other_repos/linux",
                edenClientPath=b"/home/johndoe/.eden/clients/linux2",
                state=MountState.RUNNING,
            ),
        ]
        instance = EdenInstance(
            config_dir="/home/johndoe/.eden",
            etc_eden_dir="/etc/eden",
            home_dir="/home/johndoe",
        )

        checkout1 = EdenCheckout(
            instance,
            Path("/data/users/johndoe/mercurial"),
            Path("/home/johndoe/.eden/clients/mercurial"),
        )
        checkout1.set_config(
            CheckoutConfig(
                backing_repo=Path("/home/johndoe/.eden-backing-repos/mercurial"),
                scm_type="hg",
                guid="123",
                mount_protocol="fuse",
                case_sensitive=False,
                require_utf8_path=True,
                default_revision=DEFAULT_REVISION["hg"],
                redirections={},
                redirection_targets={},
                active_prefetch_profiles=[],
                use_write_back_cache=False,
                inode_catalog_type=None,
                off_mount_repo_dir=False,
            )
        )

        checkout2 = EdenCheckout(
            instance,
            Path("/data/users/johndoe/git"),
            Path("/home/johndoe/.eden/clients/git"),
        )
        checkout2.set_config(
            CheckoutConfig(
                backing_repo=Path("/home/johndoe/.eden-backing-repos/git"),
                scm_type="git",
                guid="456",
                mount_protocol="fuse",
                case_sensitive=False,
                require_utf8_path=True,
                default_revision=DEFAULT_REVISION["git"],
                redirections={},
                redirection_targets={},
                active_prefetch_profiles=[],
                use_write_back_cache=False,
                inode_catalog_type=None,
                off_mount_repo_dir=False,
            )
        )

        checkout3 = EdenCheckout(
            instance,
            Path("/data/users/johndoe/repos/linux"),
            Path("/home/johndoe/.eden/clients/linux"),
        )
        checkout3.set_config(
            CheckoutConfig(
                backing_repo=Path("/home/johndoe/.eden-backing-repos/linux"),
                scm_type="git",
                guid="789",
                mount_protocol="fuse",
                case_sensitive=False,
                require_utf8_path=True,
                default_revision=DEFAULT_REVISION["git"],
                redirections={},
                redirection_targets={},
                active_prefetch_profiles=[],
                use_write_back_cache=False,
                inode_catalog_type=None,
                off_mount_repo_dir=False,
            )
        )

        checkout4 = EdenCheckout(
            instance,
            Path("/data/users/johndoe/other_repos/linux"),
            Path("/home/johndoe/.eden/clients/linux2"),
        )
        checkout4.set_config(
            CheckoutConfig(
                backing_repo=Path("/home/johndoe/.eden-backing-repos/linux"),
                scm_type="git",
                guid="012",
                mount_protocol="fuse",
                case_sensitive=False,
                require_utf8_path=True,
                default_revision=DEFAULT_REVISION["git"],
                redirections={},
                redirection_targets={},
                active_prefetch_profiles=[],
                use_write_back_cache=False,
                inode_catalog_type=None,
                off_mount_repo_dir=False,
            )
        )

        checkout5 = EdenCheckout(
            instance,
            Path("/data/users/johndoe/www"),
            Path("/home/johndoe/.eden/clients/www"),
        )
        checkout5.set_config(
            CheckoutConfig(
                backing_repo=Path("/home/johndoe/.eden-backing-repos/www"),
                scm_type="hg",
                guid="345",
                mount_protocol="fuse",
                case_sensitive=False,
                require_utf8_path=True,
                default_revision=DEFAULT_REVISION["hg"],
                redirections={},
                redirection_targets={},
                active_prefetch_profiles=[],
                use_write_back_cache=False,
                inode_catalog_type=None,
                off_mount_repo_dir=False,
            )
        )

        config_checkouts = [
            checkout1,
            checkout2,
            checkout3,
            checkout4,
            checkout5,
        ]

        mounts = EdenInstance._combine_mount_info(thrift_mounts, config_checkouts)

        normal_out = TestOutput()
        # pyrefly: ignore [missing-attribute]
        main_mod.ListCmd.print_mounts(normal_out, mounts)
        self.assertEqual(
            """\
/data/users/johndoe/apache (not visible in daemon namespace) (unconfigured)
/data/users/johndoe/configs (INITIALIZING) (unconfigured)
/data/users/johndoe/git (SHUTTING_DOWN)
/data/users/johndoe/mercurial
/data/users/johndoe/other_repos/linux
/data/users/johndoe/repos/linux
/data/users/johndoe/www (not mounted)
""",
            normal_out.getvalue(),
        )

        json_out = TestOutput()
        # pyrefly: ignore [missing-attribute]
        main_mod.ListCmd.print_mounts_json(json_out, mounts)
        self.assertEqual(
            """\
{
  "/data/users/johndoe/apache": {
    "backing_repo": null,
    "configured": false,
    "data_dir": "/home/johndoe/.eden/clients/apache",
    "state": "RUNNING",
    "visible_in_daemon_namespace": false
  },
  "/data/users/johndoe/configs": {
    "backing_repo": null,
    "configured": false,
    "data_dir": "/home/johndoe/.eden/clients/configs",
    "state": "INITIALIZING"
  },
  "/data/users/johndoe/git": {
    "backing_repo": "/home/johndoe/.eden-backing-repos/git",
    "configured": true,
    "data_dir": "/home/johndoe/.eden/clients/git",
    "state": "SHUTTING_DOWN"
  },
  "/data/users/johndoe/mercurial": {
    "backing_repo": "/home/johndoe/.eden-backing-repos/mercurial",
    "configured": true,
    "data_dir": "/home/johndoe/.eden/clients/mercurial",
    "state": "RUNNING",
    "visible_in_daemon_namespace": true
  },
  "/data/users/johndoe/other_repos/linux": {
    "backing_repo": "/home/johndoe/.eden-backing-repos/linux",
    "configured": true,
    "data_dir": "/home/johndoe/.eden/clients/linux2",
    "state": "RUNNING"
  },
  "/data/users/johndoe/repos/linux": {
    "backing_repo": "/home/johndoe/.eden-backing-repos/linux",
    "configured": true,
    "data_dir": "/home/johndoe/.eden/clients/linux",
    "state": "RUNNING"
  },
  "/data/users/johndoe/www": {
    "backing_repo": "/home/johndoe/.eden-backing-repos/www",
    "configured": true,
    "data_dir": "/home/johndoe/.eden/clients/www",
    "state": "NOT_RUNNING"
  }
}
""",
            json_out.getvalue(),
        )

    def test_list_mounts_with_backing_repos(self) -> None:
        self.maxDiff = None

        thrift_mounts = [
            MountInfo(
                mountPoint=b"/data/users/johndoe/mercurial",
                edenClientPath=b"/home/johndoe/.eden/clients/mercurial",
                state=MountState.RUNNING,
                backingRepoPath=b"/home/johndoe/.eden-backing-repos/mercurial",
            ),
            MountInfo(
                mountPoint=b"/data/users/johndoe/git",
                edenClientPath=b"/home/johndoe/.eden/clients/git",
                state=MountState.SHUTTING_DOWN,
                backingRepoPath=None,
            ),
            MountInfo(
                mountPoint=b"/data/users/johndoe/apache",
                edenClientPath=b"/home/johndoe/.eden/clients/apache",
                state=MountState.RUNNING,
                backingRepoPath=b"/home/johndoe/.eden-backing-repos/apache",
            ),
            MountInfo(
                mountPoint=b"/data/users/johndoe/configs",
                edenClientPath=b"/home/johndoe/.eden/clients/configs",
                state=MountState.INITIALIZING,
            ),
        ]
        instance = EdenInstance(
            config_dir="/home/johndoe/.eden",
            etc_eden_dir="/etc/eden",
            home_dir="/home/johndoe",
        )

        checkout1 = EdenCheckout(
            instance,
            Path("/data/users/johndoe/mercurial"),
            Path("/home/johndoe/.eden/clients/mercurial"),
        )
        checkout1.set_config(
            CheckoutConfig(
                # note the backing repo is never expected to be different in the
                # daemon and client, but for the sake of testing that the
                # backing repo will be taken from the daemon we make them
                # different
                backing_repo=Path("/home/johndoe/.eden-backing-repos/mercurial1"),
                scm_type="hg",
                guid="123",
                mount_protocol="fuse",
                case_sensitive=False,
                require_utf8_path=True,
                default_revision=DEFAULT_REVISION["hg"],
                redirections={},
                redirection_targets={},
                active_prefetch_profiles=[],
                use_write_back_cache=False,
                inode_catalog_type=None,
                off_mount_repo_dir=False,
            )
        )

        checkout2 = EdenCheckout(
            instance,
            Path("/data/users/johndoe/git"),
            Path("/home/johndoe/.eden/clients/git"),
        )
        checkout2.set_config(
            CheckoutConfig(
                backing_repo=Path("/home/johndoe/.eden-backing-repos/git"),
                scm_type="git",
                guid="456",
                mount_protocol="fuse",
                case_sensitive=False,
                require_utf8_path=True,
                default_revision=DEFAULT_REVISION["git"],
                redirections={},
                redirection_targets={},
                active_prefetch_profiles=[],
                use_write_back_cache=False,
                inode_catalog_type=None,
                off_mount_repo_dir=False,
            )
        )

        config_checkouts = [
            checkout1,
            checkout2,
        ]

        mounts = EdenInstance._combine_mount_info(thrift_mounts, config_checkouts)

        normal_out = TestOutput()
        # pyrefly: ignore [missing-attribute]
        main_mod.ListCmd.print_mounts(normal_out, mounts)
        self.assertEqual(
            """\
/data/users/johndoe/apache (unconfigured)
/data/users/johndoe/configs (INITIALIZING) (unconfigured)
/data/users/johndoe/git (SHUTTING_DOWN)
/data/users/johndoe/mercurial
""",
            normal_out.getvalue(),
        )

        json_out = TestOutput()
        # pyrefly: ignore [missing-attribute]
        main_mod.ListCmd.print_mounts_json(json_out, mounts)
        self.assertEqual(
            """\
{
  "/data/users/johndoe/apache": {
    "backing_repo": "/home/johndoe/.eden-backing-repos/apache",
    "configured": false,
    "data_dir": "/home/johndoe/.eden/clients/apache",
    "state": "RUNNING"
  },
  "/data/users/johndoe/configs": {
    "backing_repo": null,
    "configured": false,
    "data_dir": "/home/johndoe/.eden/clients/configs",
    "state": "INITIALIZING"
  },
  "/data/users/johndoe/git": {
    "backing_repo": "/home/johndoe/.eden-backing-repos/git",
    "configured": true,
    "data_dir": "/home/johndoe/.eden/clients/git",
    "state": "SHUTTING_DOWN"
  },
  "/data/users/johndoe/mercurial": {
    "backing_repo": "/home/johndoe/.eden-backing-repos/mercurial",
    "configured": true,
    "data_dir": "/home/johndoe/.eden/clients/mercurial",
    "state": "RUNNING"
  }
}
""",
            json_out.getvalue(),
        )


# pyrefly: ignore [inconsistent-inheritance]
class LeftoverMountPointTest(unittest.TestCase, TemporaryDirectoryMixin):
    def test_only_edenfs_leftovers_count(self) -> None:
        tmp = Path(self.make_temporary_directory())
        empty = tmp / "empty"
        empty.mkdir()
        readme_only = tmp / "readme-only"
        readme_only.mkdir()
        (readme_only / "README_EDEN.txt").write_text("")
        with_content = tmp / "with-content"
        with_content.mkdir()
        (with_content / "README_EDEN.txt").write_text("")
        (with_content / "notes.txt").write_text("")

        self.assertTrue(main_mod._is_leftover_mount_point(str(empty)))
        self.assertTrue(main_mod._is_leftover_mount_point(str(readme_only)))
        self.assertFalse(main_mod._is_leftover_mount_point(str(with_content)))
        self.assertFalse(main_mod._is_leftover_mount_point(str(tmp / "missing")))

    def test_a_directory_inside_a_registered_checkout_is_not_a_leftover(self) -> None:
        mounts = ["/data/users/me/fbsource", "/data/users/me/www/"]
        self.assertTrue(
            main_mod._inside_registered_checkout("/data/users/me/fbsource/sub", mounts)
        )
        self.assertTrue(
            main_mod._inside_registered_checkout("/data/users/me/www/x", mounts)
        )
        self.assertFalse(
            main_mod._inside_registered_checkout("/data/users/me/fbsource", mounts)
        )
        self.assertFalse(
            main_mod._inside_registered_checkout("/data/users/me/fbsource2", mounts)
        )

    def test_cleanup_only_removal_never_deletes_other_content(self) -> None:
        """The leftover check and the removal are two steps; a file written in
        between fails the removal instead of being deleted with the directory."""
        tmp = Path(self.make_temporary_directory())
        leftover = tmp / "leftover"
        leftover.mkdir()
        (leftover / "README_EDEN.txt").write_text("")
        result = main_mod.remove_checkout_impl(
            MagicMock(),
            str(leftover),
            False,
            TestOutput(),
            skip_destroy=True,
            cleanup_only=True,
        )
        self.assertIsNone(result.cleanup_error)
        self.assertFalse(leftover.exists())

        raced = tmp / "raced"
        raced.mkdir()
        (raced / "README_EDEN.txt").write_text("")
        (raced / "notes.txt").write_text("written after the check")
        result = main_mod.remove_checkout_impl(
            MagicMock(),
            str(raced),
            False,
            TestOutput(),
            skip_destroy=True,
            cleanup_only=True,
        )
        self.assertIsInstance(result.cleanup_error, OSError)
        self.assertTrue((raced / "notes.txt").exists())


# pyrefly: ignore [inconsistent-inheritance]
class PathIsMissingTest(unittest.TestCase, TemporaryDirectoryMixin):
    def test_only_a_missing_path_is_missing(self) -> None:
        tmp = Path(self.make_temporary_directory())
        (tmp / "file").write_text("")
        self.assertTrue(main_mod._path_is_missing(str(tmp / "missing")))
        self.assertTrue(main_mod._path_is_missing(str(tmp / "file" / "subdir")))
        self.assertFalse(main_mod._path_is_missing(str(tmp)))
        self.assertFalse(main_mod._path_is_missing(str(tmp / "file")))
        with patch(
            "eden.fs.cli.main.os.stat", side_effect=OSError(errno.ENOTCONN, "stale")
        ):
            self.assertFalse(main_mod._path_is_missing(str(tmp / "stale-mount")))


# pyrefly: ignore [inconsistent-inheritance]
class RedirectionBackingLeftBehindTest(unittest.TestCase, TemporaryDirectoryMixin):
    def test_lists_backing_outside_the_checkout(self) -> None:
        tmp = Path(self.make_temporary_directory())
        checkout = MagicMock(path=tmp / "checkout")
        Redir = redirect_mod.Redirection
        RedirType = redirect_mod.RedirectionType
        redirs = {
            "out": Redir(Path("out"), RedirType.BIND, None, "repo"),
            "link": Redir(Path("link"), RedirType.SYMLINK, None, "user"),
            "apfs": Redir(Path("apfs"), RedirType.BIND, None, "user"),
            "odd": Redir(Path("odd"), RedirType.UNKNOWN, None, "user"),
        }
        targets = {
            Path("out"): tmp / "scratch" / "out",
            Path("link"): tmp / "scratch" / "link",
            # macOS APFS redirections store their data in the checkout itself.
            Path("apfs"): tmp / "checkout" / "apfs",
        }

        def expand(redir: redirect_mod.Redirection, _checkout: object) -> Path:
            return targets[redir.repo_path]

        with (
            patch.object(
                redirect_mod, "get_configured_redirections", return_value=redirs
            ),
            patch.object(Redir, "expand_target_abspath", autospec=True) as target,
        ):
            target.side_effect = expand
            self.assertEqual(
                [tmp / "scratch" / "out", tmp / "scratch" / "link"],
                main_mod._redirection_backing_dirs(checkout),
            )

    def test_measure_dir_counts_nested_files(self) -> None:
        tmp = Path(self.make_temporary_directory())
        (tmp / "sub").mkdir()
        (tmp / "sub" / "file").write_bytes(b"x" * 100_000)
        size, complete = main_mod._measure_dir(tmp, float("inf"))
        self.assertTrue(complete)
        self.assertGreaterEqual(size, 100_000)

    def test_measure_dir_stops_at_the_deadline(self) -> None:
        tmp = Path(self.make_temporary_directory())
        (tmp / "file").write_bytes(b"x")
        self.assertEqual((0, False), main_mod._measure_dir(tmp, 0.0))

    def test_describe_size_says_when_counting_stopped(self) -> None:
        self.assertEqual("2.0 MB", main_mod._describe_size(2_000_000, True))
        self.assertEqual("at least 2.0 MB", main_mod._describe_size(2_000_000, False))
        self.assertEqual("size not measured", main_mod._describe_size(0, False))

    def test_each_directory_gets_its_share_of_the_budget(self) -> None:
        tmp = Path(self.make_temporary_directory())
        dirs = [tmp / "a", tmp / "b"]
        for d in dirs:
            d.mkdir()
        budgets = []

        def measure(path: Path, deadline: float) -> tuple[int, bool]:
            budgets.append(deadline - main_mod.time.monotonic())
            return 1, True

        with (
            patch.object(main_mod, "_measure_dir", side_effect=measure),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            main_mod._print_redirection_backing_left_behind(dirs)
        share = main_mod.REDIRECTION_BACKING_SIZE_BUDGET_SECONDS / 2
        self.assertEqual(2, len(budgets))
        for budget in budgets:
            self.assertAlmostEqual(share, budget, delta=0.5)

    def test_prints_existing_backing_and_how_to_delete_it(self) -> None:
        tmp = Path(self.make_temporary_directory())
        backing = tmp / "edenfsZredirectionsZout"
        backing.mkdir()
        (backing / "file").write_bytes(b"x" * 100_000)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            main_mod._print_redirection_backing_left_behind([backing, tmp / "missing"])
        self.assertIn(f"  {backing} (", out.getvalue())
        self.assertNotIn("missing", out.getvalue())
        self.assertIn("eden du --clean-orphaned", out.getvalue())

    def test_prints_nothing_when_no_backing_is_left(self) -> None:
        tmp = Path(self.make_temporary_directory())
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            main_mod._print_redirection_backing_left_behind([tmp / "missing"])
        self.assertEqual("", out.getvalue())


# pyrefly: ignore [inconsistent-inheritance]
class RemoveCallerErrorTest(unittest.TestCase, TemporaryDirectoryMixin):
    """`eden rm` on something that is not a checkout exits EX_NOINPUT and
    records a `user_error` failure, so the DSU pipeline can tell it from an
    EdenFS failure."""

    def run_remove(self, path: str) -> tuple[int, telemetry.TestTelemetryLogger]:
        tmp = Path(self.make_temporary_directory())
        state_dir = tmp / ".eden"
        state_dir.mkdir()
        (state_dir / "config.json").write_text(json.dumps({}))
        instance = config_mod.EdenInstance(state_dir, tmp / "etc", tmp / "home")
        telemetry_logger = telemetry.TestTelemetryLogger()
        telemetry_logger.samples = []
        instance._telemetry_logger = telemetry_logger
        args = main_mod.create_parser().parse_args(["rm", "-y", path])
        with patch.object(main_mod, "get_eden_instance", return_value=instance):
            exit_code = main_mod.RemoveCmd(argparse.ArgumentParser()).run(args)
        # pyrefly: ignore [bad-return]
        return exit_code, telemetry_logger

    def test_missing_path(self) -> None:
        tmp = Path(self.make_temporary_directory())
        exit_code, telemetry_logger = self.run_remove(str(tmp / "missing"))

        self.assertEqual(main_mod.EX_NOINPUT, exit_code)
        self.assertEqual(1, len(telemetry_logger.samples))
        sample = telemetry_logger.samples[0]
        self.assertEqual(0, sample.ints["success"])
        self.assertEqual(main_mod.EX_NOINPUT, sample.ints["exit_code"])
        self.assertEqual(
            main_mod.FAILURE_KIND_USER_ERROR, sample.strings["failure_kind"]
        )
        self.assertIn("neither an EdenFS mount", sample.strings["error"])

    def test_directory_with_content(self) -> None:
        tmp = Path(self.make_temporary_directory())
        (tmp / "notes.txt").write_text("keep me")
        exit_code, telemetry_logger = self.run_remove(str(tmp))

        self.assertEqual(main_mod.EX_NOINPUT, exit_code)
        self.assertTrue((tmp / "notes.txt").exists())
        sample = telemetry_logger.samples[0]
        self.assertEqual(0, sample.ints["success"])
        self.assertEqual(main_mod.EX_NOINPUT, sample.ints["exit_code"])
        self.assertEqual(
            main_mod.FAILURE_KIND_USER_ERROR, sample.strings["failure_kind"]
        )

    def test_plain_file(self) -> None:
        tmp = Path(self.make_temporary_directory())
        (tmp / "file").write_text("")
        exit_code, telemetry_logger = self.run_remove(str(tmp / "file"))

        self.assertEqual(main_mod.EX_NOINPUT, exit_code)
        self.assertTrue((tmp / "file").exists())
        self.assertEqual(
            main_mod.FAILURE_KIND_USER_ERROR,
            telemetry_logger.samples[0].strings["failure_kind"],
        )

    def test_path_under_a_plain_file(self) -> None:
        tmp = Path(self.make_temporary_directory())
        (tmp / "file").write_text("")
        exit_code, telemetry_logger = self.run_remove(str(tmp / "file" / "subdir"))

        self.assertEqual(main_mod.EX_NOINPUT, exit_code)
        self.assertTrue((tmp / "file").exists())
        sample = telemetry_logger.samples[0]
        self.assertEqual(
            main_mod.FAILURE_KIND_USER_ERROR, sample.strings["failure_kind"]
        )
        self.assertIn("neither an EdenFS mount", sample.strings["error"])


# pyrefly: ignore [inconsistent-inheritance]
class ClonePrecheckTest(unittest.TestCase, TemporaryDirectoryMixin):
    def test_clone_into_configured_mount_path(self) -> None:
        tmp_dir = Path(self.make_temporary_directory())
        instance = config_mod.EdenInstance(
            config_dir=tmp_dir / "state",
            etc_eden_dir=tmp_dir / "etc",
            home_dir=tmp_dir / "home",
        )
        mount_path = str(tmp_dir / "mounts" / "repo")
        with patch.object(
            instance,
            "_get_directory_map",
            return_value={Path(mount_path): "repo"},
        ):
            with patch.object(
                instance,
                "_create_mount_point_dir",
                side_effect=RuntimeError("mount point created"),
            ):
                with self.assertRaisesRegex(Exception, "already configured"):
                    instance.clone(MagicMock(), mount_path, "0" * 40)


# pyrefly: ignore [inconsistent-inheritance]
class CloneRegistrationTest(unittest.TestCase, TemporaryDirectoryMixin):
    """`clone` registers the checkout in config.json before the mount, so a
    clone that stops after the mount never leaves an unregistered mount, and a
    failed mount leaves no entry behind."""

    def make_instance(self) -> tuple[config_mod.EdenInstance, str]:
        tmp_dir = Path(self.make_temporary_directory())
        state_dir = tmp_dir / "state"
        state_dir.mkdir()
        (state_dir / "config.json").write_text(json.dumps({}))
        instance = config_mod.EdenInstance(
            config_dir=state_dir,
            etc_eden_dir=tmp_dir / "etc",
            home_dir=tmp_dir / "home",
        )
        return instance, str(tmp_dir / "mounts" / "repo")

    def markers(self, instance: config_mod.EdenInstance) -> list[Path]:
        """The intentionally-unmounted markers in the instance's client
        directories."""
        clients_dir = instance._get_clients_dir()
        return sorted(clients_dir.glob(f"*/{util.INTENTIONALLY_UNMOUNTED}"))

    def checkout_config(self) -> config_mod.CheckoutConfig:
        return config_mod.CheckoutConfig(
            backing_repo=Path("/repo"),
            scm_type="hg",
            guid="guid",
            mount_protocol="fuse",
            case_sensitive=True,
            require_utf8_path=True,
            default_revision="master",
            redirections={},
            redirection_targets={},
            active_prefetch_profiles=[],
            use_write_back_cache=False,
            inode_catalog_type=None,
            off_mount_repo_dir=False,
        )

    @contextlib.contextmanager
    def thrift_client(
        self,
        mount_error: Exception | None,
        list_mounts: list[MountInfo] | Exception | None = None,
    ):
        client = MagicMock()
        if mount_error is not None:
            client.mount.side_effect = mount_error
        if isinstance(list_mounts, Exception):
            client.listMounts.side_effect = list_mounts
        else:
            client.listMounts.return_value = list_mounts or []
        yield client

    def test_interrupted_post_clone_setup_leaves_a_registered_checkout(self) -> None:
        instance, mount_path = self.make_instance()
        with patch.object(
            instance, "get_thrift_client", lambda timeout=None: self.thrift_client(None)
        ):
            with patch.object(
                instance,
                "_post_clone_checkout_setup",
                side_effect=RuntimeError("killed after the mount"),
            ):
                with self.assertRaisesRegex(RuntimeError, "killed after the mount"):
                    instance.clone(self.checkout_config(), mount_path, "0" * 40)

        self.assertEqual([mount_path], instance.get_mount_paths())

    def test_clone_marks_the_checkout_intentionally_unmounted_until_the_mount(
        self,
    ) -> None:
        """The marker keeps unmount recovery from mounting the fresh entry
        before the daemon's own mount; the daemon clears it when it mounts."""
        instance, mount_path = self.make_instance()
        markers: list[bool] = []

        @contextlib.contextmanager
        def thrift_client(timeout=None):
            client = MagicMock()

            def mount(mount_info) -> None:
                client_dir = Path(os.fsdecode(mount_info.edenClientPath))
                markers.append((client_dir / util.INTENTIONALLY_UNMOUNTED).exists())

            client.mount.side_effect = mount
            yield client

        with patch.object(instance, "get_thrift_client", thrift_client):
            with patch.object(instance, "_post_clone_checkout_setup"):
                instance.clone(self.checkout_config(), mount_path, "0" * 40)

        self.assertEqual([True], markers)
        self.assertEqual([mount_path], instance.get_mount_paths())

    def test_failed_mount_leaves_no_registration(self) -> None:
        instance, mount_path = self.make_instance()
        with patch.object(
            instance,
            "get_thrift_client",
            lambda timeout=None: self.thrift_client(RuntimeError("mount failed")),
        ):
            with self.assertRaisesRegex(RuntimeError, "mount failed"):
                instance.clone(self.checkout_config(), mount_path, "0" * 40)

        self.assertEqual([], instance.get_mount_paths())
        self.assertEqual([], self.markers(instance))

    def test_failed_cleanup_does_not_hide_the_mount_error(self) -> None:
        instance, mount_path = self.make_instance()
        with patch.object(
            instance,
            "get_thrift_client",
            lambda timeout=None: self.thrift_client(RuntimeError("mount failed")),
        ):
            with patch.object(
                instance,
                "_remove_path_from_directory_map",
                side_effect=OSError("config.json is read-only"),
            ):
                with self.assertRaisesRegex(RuntimeError, "mount failed"):
                    instance.clone(self.checkout_config(), mount_path, "0" * 40)

    def test_failed_registration_leaves_no_marker(self) -> None:
        instance, mount_path = self.make_instance()
        with patch.object(
            instance,
            "_add_path_to_directory_map",
            side_effect=OSError("config.json is read-only"),
        ):
            with self.assertRaisesRegex(OSError, "read-only"):
                instance.clone(self.checkout_config(), mount_path, "0" * 40)

        self.assertEqual([], instance.get_mount_paths())
        self.assertEqual([], self.markers(instance))

    def test_mount_call_failure_with_a_served_mount_keeps_the_registration(
        self,
    ) -> None:
        """A client-side timeout or a lost reply does not mean the daemon did
        not mount; the entry stays when the daemon serves the path."""
        instance, mount_path = self.make_instance()
        with patch.object(
            instance,
            "get_thrift_client",
            lambda timeout=None: self.thrift_client(TimeoutError("timed out")),
        ):
            with patch.object(instance, "_daemon_serves", return_value=True):
                with self.assertRaises(TimeoutError):
                    instance.clone(self.checkout_config(), mount_path, "0" * 40)

        self.assertEqual([mount_path], instance.get_mount_paths())

    def test_mount_call_failure_with_an_unanswered_check_keeps_the_registration(
        self,
    ) -> None:
        """When the daemon cannot say whether it mounted, the entry stays: a
        registered checkout that is not mounted is the ordinary unmounted
        state, while an unregistered mount is the state this diff prevents."""
        instance, mount_path = self.make_instance()
        with patch.object(
            instance,
            "get_thrift_client",
            lambda timeout=None: self.thrift_client(
                TimeoutError("timed out"), TimeoutError("timed out again")
            ),
        ):
            with self.assertRaisesRegex(TimeoutError, "^timed out$"):
                instance.clone(self.checkout_config(), mount_path, "0" * 40)

        self.assertEqual([mount_path], instance.get_mount_paths())
        # Without the marker, the checkout is recovered or mounted like any other.
        self.assertEqual([], self.markers(instance))

    def test_daemon_serves_is_unknown_when_the_daemon_does_not_answer(self) -> None:
        instance, mount_path = self.make_instance()
        served = [
            MountInfo(
                mountPoint=os.fsencode(mount_path),
                edenClientPath=b"/clients/repo",
                state=MountState.INITIALIZING,
            )
        ]
        # The daemon reports the resolved path; a link to the mount still matches.
        link = Path(mount_path).parent / "link"
        link.parent.mkdir(parents=True, exist_ok=True)
        Path(mount_path).mkdir(exist_ok=True)
        link.symlink_to(mount_path)
        cases: list[tuple[list[MountInfo] | Exception, bool | None]] = [
            (served, True),
            ([], False),
            (TimeoutError("timed out"), None),
        ]
        with patch.object(
            instance,
            "get_thrift_client",
            lambda timeout=None: self.thrift_client(None, served),
        ):
            self.assertIs(True, instance._daemon_serves(link))
        for list_mounts, expected in cases:
            with patch.object(
                instance,
                "get_thrift_client",
                lambda timeout=None, mounts=list_mounts: self.thrift_client(
                    None, mounts
                ),
            ):
                self.assertIs(expected, instance._daemon_serves(Path(mount_path)))


# pyrefly: ignore [inconsistent-inheritance]
class UnregisterCheckoutTest(unittest.TestCase, TemporaryDirectoryMixin):
    """`unregister_checkout` removes a config.json entry only while it still
    names the missing state directory, so a replacement clone registered at
    the same path in the meantime keeps its entry."""

    def make_instance(self) -> tuple[config_mod.EdenInstance, Path]:
        tmp_dir = Path(self.make_temporary_directory())
        state_dir = tmp_dir / "state"
        (state_dir / "clients").mkdir(parents=True)
        instance = config_mod.EdenInstance(
            config_dir=state_dir,
            etc_eden_dir=tmp_dir / "etc",
            home_dir=tmp_dir / "home",
        )
        mount_path = tmp_dir / "mounts" / "repo"
        instance._add_path_to_directory_map(mount_path, "repo")
        return instance, mount_path

    def test_entry_of_a_missing_state_dir_is_removed(self) -> None:
        instance, mount_path = self.make_instance()
        gone = instance._get_clients_dir() / "repo"
        self.assertTrue(instance.unregister_checkout(mount_path, gone))
        self.assertEqual([], instance.get_mount_paths())

    def test_replacement_registered_since_the_check_is_kept(self) -> None:
        instance, mount_path = self.make_instance()
        client_dir = instance._get_clients_dir() / "repo"
        # The replacement clone recreated the state directory under the same name.
        client_dir.mkdir()
        self.assertFalse(instance.unregister_checkout(mount_path, client_dir))
        # Or registered the path with another state directory.
        self.assertFalse(
            instance.unregister_checkout(
                mount_path, instance._get_clients_dir() / "repo-1"
            )
        )
        self.assertEqual([str(mount_path)], instance.get_mount_paths())

    def test_a_state_dir_that_cannot_be_reached_is_kept(self) -> None:
        """Only `FileNotFoundError` means gone: a directory that cannot be
        reached right now may still hold the checkout's state."""
        instance, mount_path = self.make_instance()
        client_dir = instance._get_clients_dir() / "repo"
        real_lstat = os.lstat

        def lstat(path, *args, **kwargs):
            if Path(path) == client_dir:
                raise PermissionError("not now")
            return real_lstat(path, *args, **kwargs)

        with patch.object(config_mod.os, "lstat", lstat):
            self.assertFalse(instance.unregister_checkout(mount_path, client_dir))
        self.assertEqual([str(mount_path)], instance.get_mount_paths())

    def test_a_dangling_link_is_kept(self) -> None:
        """A state directory that is a link to a missing target is still
        something: doctor reports it instead of unregistering it."""
        instance, mount_path = self.make_instance()
        client_dir = instance._get_clients_dir() / "repo"
        client_dir.symlink_to(instance._get_clients_dir() / "moved-away")
        self.assertFalse(instance.unregister_checkout(mount_path, client_dir))
        self.assertEqual([str(mount_path)], instance.get_mount_paths())


class FsckThreadCountTest(unittest.TestCase):
    def test_error_discovery_threads_from_config(self) -> None:
        cmd = main_mod.FsckCmd(argparse.ArgumentParser())
        args = argparse.Namespace(
            num_error_discovery_threads=4, check_only=True, force=False
        )
        instance = MagicMock()
        instance.get_config_int.return_value = 16
        with patch.object(main_mod, "get_fsck_command", return_value="eden_fsck"):
            with patch.object(main_mod.subprocess, "call", return_value=0) as call:
                # pyrefly: ignore [missing-attribute]
                cmd.check_one(args, instance, Path("/checkout"), Path("/state"))
        argv = call.call_args[0][0]
        instance.get_config_int.assert_called_once_with(
            "fsck.num-error-discovery-threads", 4
        )
        self.assertIn("--num_error_discovery_threads=16", argv)


class StartTest(unittest.TestCase):
    def test_start_logs_a_failed_health_check(self) -> None:
        start_cmd = main_mod.StartCmd(argparse.ArgumentParser())
        args = argparse.Namespace(
            daemon_binary=None,
            daemon_log_level=None,
            edenfs_args=[],
            foreground=False,
            gdb=False,
            if_necessary=True,
            if_not_running=False,
            preserved_vars=[],
            strace=None,
            takeover=False,
        )
        telemetry_logger = telemetry.TestTelemetryLogger()
        telemetry_logger.samples = []
        instance = MagicMock()
        instance.get_telemetry_logger.return_value = telemetry_logger
        instance.get_mount_paths.return_value = ["/home/test/repo"]
        instance.check_health.return_value = util.HealthStatus(
            main_mod.fb303_status.STOPPED,
            1234,
            None,
            "EdenFS's Thrift server does not appear to be running",
            error=TransportError(TransportErrorType.TIMED_OUT, "Timed Out", 0, 0),
        )

        with (
            patch.object(main_mod, "get_eden_instance", return_value=instance),
            patch.object(main_mod, "remove_legacyephemeral_checkouts"),
            patch.object(main_mod.daemon_util, "find_daemon_binary"),
            patch.object(
                main_mod.daemon, "start_edenfs_service", return_value=1
            ) as start_service,
        ):
            self.assertEqual(1, start_cmd.run(args))

        start_service.assert_called_once()
        self.assertEqual(1, len(telemetry_logger.samples))
        sample = telemetry_logger.samples[0]
        self.assertEqual("start_health_check", sample.strings["type"])
        self.assertEqual("STOPPED", sample.strings["reason"])
        self.assertEqual("TransportError:TIMED_OUT", sample.strings["error_reason"])
        self.assertEqual(1234, sample.ints["pid"])
        self.assertEqual("if_necessary", sample.strings["mode"])
        self.assertEqual(0, sample.ints["is_takeover"])
        self.assertIn("duration", sample.doubles)
