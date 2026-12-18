#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# pyre-strict

import concurrent.futures
import os
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Callable, Dict, List, Optional, Tuple
from unittest.mock import MagicMock, patch

from eden.fs.cli import configutil, daemon, daemon_util, util
from eden.fs.cli.config import EdenInstance

# (binary, cmd, env, privhelper) -> (cmd, env), matching
# prepare_edenfs_privileges.
PreparePrivileges = Callable[
    [str, List[str], Dict[str, str], Optional[str]],
    Tuple[List[str], Dict[str, str]],
]


def _leave_privileges_alone(
    _binary: str, cmd: List[str], env: Dict[str, str], _privhelper: Optional[str]
) -> Tuple[List[str], Dict[str, str]]:
    return cmd, env


# The stderr of `systemctl` when the user manager closes the D-Bus connection
# before the job ends.
_BUS_DISCONNECT_STDERR = (
    "D-Bus connection terminated while waiting for jobs.\n"
    "Failed to wait for response: Connection reset by peer\n"
)

# The stderr of `systemctl --user` when the user manager does not accept
# connections on its private socket.
_CONNECT_FAILURE_STDERR = (
    "Failed to connect to user scope bus via local transport: Connection refused\n"
)


def _write_stale_args_file(state_dir: Path) -> Path:
    args_file = state_dir / daemon.daemon_util.DAEMON_ARGS_FILENAME
    args_file.write_text('{"cmd": ["/previous/edenfs"], "env": {}}')
    return args_file


class EdenFSEnvironmentTest(unittest.TestCase):
    def setUp(self) -> None:
        self.instance: MagicMock = MagicMock(spec=EdenInstance)

    def test_unconfigured_environment_preserves_existing_behavior(self) -> None:
        self.instance.get_config_strs.side_effect = lambda _key, default: default

        with patch.dict(
            os.environ,
            {"HOME": "/home/test", "UNRELATED_VARIABLE": "not preserved"},
            clear=True,
        ):
            environment = daemon.get_edenfs_environment(self.instance, None)

        self.assertEqual(environment["HOME"], "/home/test")
        self.assertNotIn("UNRELATED_VARIABLE", environment)
        self.assertNotIn("MALLOC_CONF", environment)
        self.assertNotIn("JE_MALLOC_CONF", environment)

    def test_smc_tiers_is_preserved(self) -> None:
        self.instance.get_config_strs.side_effect = lambda _key, default: default

        with patch.dict(os.environ, {"SMC_TIERS": "tier1,tier2"}, clear=True):
            environment = daemon.get_edenfs_environment(self.instance, None)

        self.assertEqual(environment["SMC_TIERS"], "tier1,tier2")

    def test_configured_environment_is_applied(self) -> None:
        self.instance.get_config_strs.return_value = configutil.Strs(
            [
                "EMPTY=",
                "MALLOC_CONF=narenas:16,dirty_decay_ms:1000",
                "PATH=/configured/path",
                "VALUE_WITH_EQUALS=left=right",
            ]
        )

        with patch.dict(os.environ, {"PATH": "/inherited/path"}, clear=True):
            environment = daemon.get_edenfs_environment(self.instance, None)

        self.assertEqual(environment["EMPTY"], "")
        self.assertEqual(environment["MALLOC_CONF"], "narenas:16,dirty_decay_ms:1000")
        self.assertEqual(environment["PATH"], "/configured/path")
        self.assertEqual(environment["VALUE_WITH_EQUALS"], "left=right")
        self.instance.get_config_strs.assert_called_once_with(
            "daemon.environment", default=configutil.Strs([])
        )

    def test_later_configured_environment_entry_wins(self) -> None:
        self.instance.get_config_strs.return_value = configutil.Strs(
            ["MALLOC_CONF=narenas:16", "MALLOC_CONF=narenas:4"]
        )

        with patch.dict(os.environ, {}, clear=True):
            environment = daemon.get_edenfs_environment(self.instance, None)

        self.assertEqual(environment["MALLOC_CONF"], "narenas:4")

    def test_explicitly_preserved_environment_overrides_config(self) -> None:
        self.instance.get_config_strs.return_value = configutil.Strs(
            ["MALLOC_CONF=narenas:16"]
        )

        with patch.dict(os.environ, {"MALLOC_CONF": "narenas:4"}, clear=True):
            environment = daemon.get_edenfs_environment(self.instance, ["MALLOC_CONF"])

        self.assertEqual(environment["MALLOC_CONF"], "narenas:4")

    def test_invalid_configured_environment_is_skipped(self) -> None:
        invalid_entries = [
            ("MISSING_SEPARATOR", "expected NAME=value with a non-empty name"),
            ("=missing_name", "expected NAME=value with a non-empty name"),
            ("NULL_IN_NAME\0=value", "names and values must not contain NUL"),
            ("NULL_IN_VALUE=bad\0value", "names and values must not contain NUL"),
            ("-u=root", "name must contain only ASCII letters"),
            ("HAS-DASH=value", "name must contain only ASCII letters"),
            ("1STARTS_WITH_DIGIT=value", "name must contain only ASCII letters"),
        ]

        for entry, expected_error in invalid_entries:
            with self.subTest(entry=entry):
                self.instance.get_config_strs.return_value = configutil.Strs(
                    [entry, "VALID=value"]
                )
                with (
                    patch.dict(os.environ, {}, clear=True),
                    patch.object(daemon, "print_stderr") as print_stderr,
                ):
                    environment = daemon.get_edenfs_environment(self.instance, None)

                self.assertEqual(environment["VALID"], "value")
                print_stderr.assert_called_once()
                self.assertIn(expected_error, print_stderr.call_args.args[0])


# The code under test only runs on macOS, but nothing here needs a real one,
# and gating the class on darwin would leave it unexercised by CI. fcntl is
# what keeps it off Windows.
@unittest.skipIf(sys.platform == "win32", "restart sentinel needs fcntl")
class SigkillRestartSentinelTest(unittest.TestCase):
    def setUp(self) -> None:
        darwin = patch.object(daemon.sys, "platform", "darwin")
        darwin.start()
        self.addCleanup(darwin.stop)
        temp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(temp_dir.cleanup)
        self.config_dir = Path(temp_dir.name)
        # Named as EdenStateDir::getRestartSentinelPath() builds it, rather
        # than from the prefix the code under test uses, so that the two
        # drifting apart fails here.
        self.sentinel: Path = (
            self.config_dir / ".edenfs_restart_armed.1234.000000000badf00d"
        )

    def _sentinel_for(self, pid: int, token: str) -> Path:
        return self.config_dir / f".edenfs_restart_armed.{pid}.{token}"

    def _sigkill(self, pid: int, lock_contents: str | None) -> None:
        if lock_contents is not None:
            (self.config_dir / util.LOCK_FILE).write_text(lock_contents)
        with patch.object(daemon, "_send_sigkill"):
            daemon.sigkill_process(pid=pid, config_dir=self.config_dir, timeout=0)

    def test_sigkill_removes_the_restart_sentinel(self) -> None:
        self.sentinel.touch()

        self._sigkill(pid=1234, lock_contents="1234\n")

        self.assertFalse(self.sentinel.exists())

    def test_sigkill_removes_a_sentinel_no_daemon_owns(self) -> None:
        self.sentinel.touch()

        self._sigkill(pid=1234, lock_contents=None)

        self.assertFalse(self.sentinel.exists())

    def test_sigkill_keeps_a_sentinel_owned_by_another_daemon(self) -> None:
        self.sentinel.touch()

        self._sigkill(pid=1234, lock_contents="5678\n")

        self.assertTrue(self.sentinel.exists())

    def test_sigkill_keeps_a_sentinel_behind_an_unparseable_lock(self) -> None:
        self.sentinel.touch()

        self._sigkill(pid=1234, lock_contents="not a pid\n")

        self.assertTrue(self.sentinel.exists())

    def test_sigkill_tolerates_a_missing_sentinel(self) -> None:
        self._sigkill(pid=1234, lock_contents="1234\n")

        self.assertFalse(self.sentinel.exists())

    def test_sigkill_removes_every_sentinel_the_pid_armed(self) -> None:
        # A daemon that re-arms after a failed takeover keeps its pid and
        # draws a fresh token, so one generation can leave several behind.
        first = self._sentinel_for(1234, "0000000000000001")
        second = self._sentinel_for(1234, "0000000000000002")
        first.touch()
        second.touch()

        self._sigkill(pid=1234, lock_contents="1234\n")

        self.assertFalse(first.exists())
        self.assertFalse(second.exists())

    def test_sigkill_keeps_another_pids_sentinel(self) -> None:
        # 1234 must not match 12345: the pid is terminated by a separator.
        neighbour = self._sentinel_for(12345, "000000000badf00d")
        neighbour.touch()
        self.sentinel.touch()

        self._sigkill(pid=1234, lock_contents="1234\n")

        self.assertFalse(self.sentinel.exists())
        self.assertTrue(neighbour.exists())

    def test_sigkill_rechecks_owner_after_restart_lock_contention(self) -> None:
        self.sentinel.touch()
        owner_path = self.config_dir / util.LOCK_FILE
        owner_path.write_text("1234\n")
        restart_lock_path = self.config_dir / daemon_util.RESTART_SENTINEL_LOCK_NAME
        lock_attempted = threading.Event()
        real_flock = daemon.fcntl.flock

        def observe_flock(fd: int, operation: int) -> None:
            if operation & daemon.fcntl.LOCK_EX:
                lock_attempted.set()
            real_flock(fd, operation)

        with restart_lock_path.open("a") as held_lock:
            real_flock(held_lock.fileno(), daemon.fcntl.LOCK_EX)
            with (
                concurrent.futures.ThreadPoolExecutor(max_workers=1) as executor,
                patch.object(daemon.fcntl, "flock", side_effect=observe_flock),
                patch.object(daemon, "_send_sigkill") as send_sigkill,
            ):
                future = executor.submit(
                    daemon.sigkill_process,
                    1234,
                    self.config_dir,
                    0,
                )
                attempted = lock_attempted.wait(timeout=5)
                sentinel_existed_while_blocked = self.sentinel.exists()
                kill_was_blocked = not send_sigkill.called
                owner_path.write_text("5678\n")
                real_flock(held_lock.fileno(), daemon.fcntl.LOCK_UN)
                future.result(timeout=5)

        self.assertTrue(attempted)
        self.assertTrue(sentinel_existed_while_blocked)
        self.assertTrue(kill_was_blocked)
        self.assertTrue(self.sentinel.exists())
        send_sigkill.assert_called_once_with(1234, None)

    def test_sigkill_holds_restart_lock_through_kill(self) -> None:
        self.sentinel.touch()
        (self.config_dir / util.LOCK_FILE).write_text("1234\n")
        restart_lock_path = self.config_dir / daemon_util.RESTART_SENTINEL_LOCK_NAME

        def check_lock(pid: int, instance: Optional[EdenInstance]) -> None:
            self.assertEqual(1234, pid)
            self.assertIsNone(instance)
            self.assertFalse(self.sentinel.exists())
            with restart_lock_path.open("a") as contender:
                with self.assertRaises(BlockingIOError):
                    daemon.fcntl.flock(
                        contender.fileno(), daemon.fcntl.LOCK_EX | daemon.fcntl.LOCK_NB
                    )

        with patch.object(daemon, "_send_sigkill", side_effect=check_lock):
            daemon.sigkill_process(pid=1234, config_dir=self.config_dir, timeout=0)

        with restart_lock_path.open("a") as contender:
            daemon.fcntl.flock(
                contender.fileno(), daemon.fcntl.LOCK_EX | daemon.fcntl.LOCK_NB
            )

    def test_sigkill_aborts_when_restart_lock_fails(self) -> None:
        self.sentinel.touch()
        (self.config_dir / util.LOCK_FILE).write_text("1234\n")

        with (
            patch.object(daemon.fcntl, "flock", side_effect=OSError("cannot lock")),
            patch.object(daemon, "_send_sigkill") as send_sigkill,
            self.assertRaisesRegex(daemon.ShutdownError, "Failed to acquire"),
        ):
            daemon.sigkill_process(pid=1234, config_dir=self.config_dir, timeout=0)

        self.assertTrue(self.sentinel.exists())
        send_sigkill.assert_not_called()


class EdenFSSystemdEnvironmentTest(unittest.TestCase):
    def test_systemd_run_sets_daemon_environment_explicitly(self) -> None:
        with patch.object(
            daemon, "_sanitize_unit_name", return_value="edenfs_test.scope"
        ):
            command = daemon._build_systemd_run_cmd(
                ["/usr/local/bin/edenfs", "--foreground"],
                "/tmp/eden-test",
                {"EMPTY": "", "VALUE": "left=right"},
            )

        self.assertEqual(
            command,
            [
                "systemd-run",
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--property=Delegate=yes",
                "--slice=edenfs",
                "--unit=edenfs_test.scope",
                "-E",
                "EMPTY=",
                "-E",
                "VALUE=left=right",
                "--",
                "/usr/local/bin/edenfs",
                "--foreground",
            ],
        )

    def test_systemd_run_uses_control_environment(self) -> None:
        instance: MagicMock = MagicMock(spec=EdenInstance)
        instance.get_config_bool.return_value = True
        daemon_environment = {"PATH": "/daemon/bin", "LD_PRELOAD": "/daemon/lib.so"}
        control_environment = {"PATH": "/control/bin", "CONTROL_ONLY": "1"}
        state_dir = tempfile.TemporaryDirectory()
        self.addCleanup(state_dir.cleanup)
        instance.state_dir = Path(state_dir.name)

        with (
            patch.object(daemon.sys, "platform", "linux"),
            patch.dict(os.environ, control_environment, clear=True),
            patch.object(
                daemon.daemon_util,
                "find_daemon_binary",
                return_value="/usr/local/bin/edenfs",
            ),
            patch.object(
                daemon,
                "get_edenfs_cmd",
                return_value=(["/usr/local/bin/edenfs"], "/usr/local/bin/privhelper"),
            ),
            patch.object(
                daemon,
                "get_edenfs_environment",
                return_value=daemon_environment,
            ),
            patch.object(
                daemon,
                "prepare_edenfs_privileges",
                return_value=(["/usr/local/bin/edenfs"], daemon_environment),
            ),
            patch.object(
                daemon, "should_use_systemd_lifecycle_management", return_value=False
            ),
            patch.object(daemon, "_try_setup_systemd_env", return_value=True),
            patch.object(
                daemon, "_sanitize_unit_name", return_value="edenfs_test.scope"
            ),
            patch.object(daemon, "maybe_edensparse_migration"),
            patch.object(daemon.subprocess, "call", return_value=0) as call,
        ):
            self.assertEqual(daemon._start_edenfs_service(instance), 0)

        command = call.call_args.args[0]
        launch_environment = call.call_args.kwargs["env"]
        self.assertEqual(launch_environment, control_environment)
        self.assertNotIn("LD_PRELOAD", launch_environment)
        self.assertIn("LD_PRELOAD=/daemon/lib.so", command)

    def test_systemctl_uses_control_environment(self) -> None:
        instance: MagicMock = MagicMock(spec=EdenInstance)
        control_environment = {"DBUS_SESSION_BUS_ADDRESS": "unix:path=/test/bus"}
        completed = MagicMock(returncode=0, stderr="")

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            with (
                patch.object(daemon, "_get_systemd_unit", return_value="edenfs@test"),
                patch.object(daemon.subprocess, "run", return_value=completed) as run,
            ):
                self.assertEqual(
                    daemon._systemctl_start_or_reload(
                        instance, control_environment, False
                    ),
                    0,
                )

        run.assert_called_once_with(
            ["systemctl", "--user", "start", "edenfs@test"],
            capture_output=True,
            text=True,
            env=control_environment,
        )

    def test_systemctl_start_waits_again_after_bus_disconnect(self) -> None:
        disconnected = MagicMock(returncode=1, stderr=_BUS_DISCONNECT_STDERR)
        started = MagicMock(returncode=0, stderr="")

        rc, run, _, instance = self._systemctl_start_or_reload([disconnected, started])

        self.assertEqual(rc, 0)
        self.assertEqual(run.call_count, 2)
        for call in run.call_args_list:
            self.assertEqual(
                call.args[0], ["systemctl", "--user", "start", "edenfs@test"]
            )
        self.assertEqual(instance.log_sample.call_args.kwargs["retry"], 1)

    def test_systemctl_start_does_not_run_again_after_job_failure(self) -> None:
        failed = MagicMock(returncode=1, stderr="Job for edenfs@test failed.\n")

        rc, run, sleep, instance = self._systemctl_start_or_reload([failed])

        self.assertEqual(rc, 1)
        run.assert_called_once()
        sleep.assert_not_called()
        self.assertEqual(instance.log_sample.call_args.kwargs["retry"], 0)

    def test_systemctl_start_does_not_wait_after_first_connect_failure(self) -> None:
        not_connected = MagicMock(returncode=1, stderr=_CONNECT_FAILURE_STDERR)

        rc, run, sleep, instance = self._systemctl_start_or_reload([not_connected])

        self.assertEqual(rc, 1)
        run.assert_called_once()
        sleep.assert_not_called()
        self.assertEqual(instance.log_sample.call_args.kwargs["retry"], 0)

    def test_systemctl_start_stops_after_two_retries(self) -> None:
        disconnected = MagicMock(returncode=1, stderr=_BUS_DISCONNECT_STDERR)

        rc, run, sleep, instance = self._systemctl_start_or_reload([disconnected] * 3)

        self.assertEqual(rc, 1)
        self.assertEqual(run.call_count, 3)
        sleep.assert_not_called()
        self.assertEqual(instance.log_sample.call_args.kwargs["retry"], 2)

    def test_systemctl_reload_does_not_run_again_after_bus_disconnect(self) -> None:
        disconnected = MagicMock(returncode=1, stderr=_BUS_DISCONNECT_STDERR)

        rc, run, _, instance = self._systemctl_start_or_reload(
            [disconnected], takeover=True
        )

        self.assertEqual(rc, 1)
        run.assert_called_once()
        self.assertEqual(
            run.call_args.args[0], ["systemctl", "--user", "reload", "edenfs@test"]
        )
        self.assertNotIn("retry", instance.log_sample.call_args.kwargs)

    def test_systemctl_start_waits_for_manager_after_bus_disconnect(self) -> None:
        disconnected = MagicMock(returncode=1, stderr=_BUS_DISCONNECT_STDERR)
        not_connected = MagicMock(returncode=1, stderr=_CONNECT_FAILURE_STDERR)
        started = MagicMock(returncode=0, stderr="")

        rc, run, sleep, instance = self._systemctl_start_or_reload(
            [disconnected, not_connected, started]
        )

        self.assertEqual(rc, 0)
        self.assertEqual(run.call_count, 3)
        sleep.assert_called_once_with(1.0)
        self.assertEqual(instance.log_sample.call_args.kwargs["retry"], 1)

    def test_systemctl_start_waits_for_manager_after_second_bus_disconnect(
        self,
    ) -> None:
        disconnected = MagicMock(returncode=1, stderr=_BUS_DISCONNECT_STDERR)
        not_connected = MagicMock(returncode=1, stderr=_CONNECT_FAILURE_STDERR)
        started = MagicMock(returncode=0, stderr="")

        rc, run, sleep, instance = self._systemctl_start_or_reload(
            [disconnected, disconnected, not_connected, started],
            run_seconds=[0.0, 60.0],
        )

        self.assertEqual(rc, 0)
        self.assertEqual(run.call_count, 4)
        sleep.assert_called_once_with(1.0)
        self.assertEqual(instance.log_sample.call_args.kwargs["retry"], 2)

    def test_systemctl_start_stops_waiting_for_manager_at_deadline(self) -> None:
        disconnected = MagicMock(returncode=1, stderr=_BUS_DISCONNECT_STDERR)
        not_connected = MagicMock(returncode=1, stderr=_CONNECT_FAILURE_STDERR)
        started = MagicMock(returncode=0, stderr="")

        rc, run, sleep, instance = self._systemctl_start_or_reload(
            [disconnected] + [not_connected] * 31 + [started],
            run_seconds=[60.0],
        )

        self.assertEqual(rc, 1)
        self.assertEqual(run.call_count, 32)
        self.assertEqual(sleep.call_count, 30)
        self.assertEqual(instance.log_sample.call_args.kwargs["retry"], 1)

    def test_systemctl_sample_records_whether_the_user_has_linger(self) -> None:
        canceled = MagicMock(returncode=1, stderr="Job for edenfs@test canceled.\n")
        user = daemon.pwd.getpwuid(os.getuid()).pw_name

        for has_linger in (True, False):
            with self.subTest(has_linger=has_linger):
                with tempfile.TemporaryDirectory() as linger_dir:
                    if has_linger:
                        (Path(linger_dir) / user).touch()
                    with patch.object(daemon, "_SYSTEMD_LINGER_DIR", Path(linger_dir)):
                        _, _, _, instance = self._systemctl_start_or_reload([canceled])

                self.assertIs(
                    instance.log_sample.call_args.kwargs["has_linger"], has_linger
                )

    def test_systemctl_sample_omits_linger_when_the_check_fails(self) -> None:
        started = MagicMock(returncode=0, stderr="")

        with tempfile.TemporaryDirectory() as temp_dir:
            # A symlink to itself makes the stat fail with ELOOP, which is not
            # a missing file.
            loop = Path(temp_dir) / "linger"
            loop.symlink_to(loop)
            with patch.object(daemon, "_SYSTEMD_LINGER_DIR", loop):
                rc, _, _, instance = self._systemctl_start_or_reload([started])

        self.assertEqual(rc, 0)
        self.assertNotIn("has_linger", instance.log_sample.call_args.kwargs)

    def test_systemctl_sample_omits_linger_for_an_unknown_user(self) -> None:
        started = MagicMock(returncode=0, stderr="")

        with patch.object(daemon.pwd, "getpwuid", side_effect=KeyError("uid")):
            _, _, _, instance = self._systemctl_start_or_reload([started])

        self.assertNotIn("has_linger", instance.log_sample.call_args.kwargs)

    def _systemctl_start_or_reload(
        self,
        results: List[MagicMock],
        run_seconds: Optional[List[float]] = None,
        takeover: bool = False,
    ) -> Tuple[int, MagicMock, MagicMock, MagicMock]:
        """Run `_systemctl_start_or_reload` with `results` as the outputs of
        `systemctl`. Each `time.sleep` call moves a fake `time.monotonic`
        clock forward. Each `systemctl` call moves the clock forward by its
        item in `run_seconds`, or by 0 s when it has no item. Return the exit
        code, the mocks of `subprocess.run` and `time.sleep`, and the mock
        instance."""
        instance: MagicMock = MagicMock(spec=EdenInstance)
        clock = [0.0]
        remaining_results = iter(results)
        remaining_seconds = iter(run_seconds or [])

        def fake_run(*args: object, **kwargs: object) -> MagicMock:
            clock[0] += next(remaining_seconds, 0.0)
            return next(remaining_results)

        def fake_sleep(seconds: float) -> None:
            clock[0] += seconds

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            with (
                patch.object(daemon, "_get_systemd_unit", return_value="edenfs@test"),
                patch.object(daemon, "_is_systemd_unit_active", return_value=True),
                patch.object(daemon.subprocess, "run", side_effect=fake_run) as run,
                patch.object(daemon.time, "sleep", side_effect=fake_sleep) as sleep,
                patch.object(daemon.time, "monotonic", side_effect=lambda: clock[0]),
            ):
                rc = daemon._systemctl_start_or_reload(instance, {}, takeover)
        return rc, run, sleep, instance

    def _start_edenfs_service(
        self,
        instance: MagicMock,
        prepare_privileges: PreparePrivileges = _leave_privileges_alone,
        platform: str = "darwin",
        write_args_error: Optional[OSError] = None,
        systemd: bool = False,
        privhelper_restart: bool = True,
        force_takeover: bool = False,
        only_if_idle: bool = False,
        write_args: Optional[MagicMock] = None,
        reload_error: Optional[Exception] = None,
        writes_before_reload: Optional[List[int]] = None,
    ) -> Tuple[int, MagicMock, MagicMock]:
        """Run _start_edenfs_service with its collaborators stubbed out.

        Returns its exit code, the `write_daemon_args_file` mock and the
        `subprocess.call` mock. `writes_before_reload` receives the number of
        args file writes that preceded the systemd reload.
        """
        instance.get_config_bool.side_effect = (
            lambda key, default: privhelper_restart
            if key == "privhelper.restart-edenfs-on-crash"
            else default
        )
        if write_args is None:
            write_args = MagicMock(side_effect=write_args_error)

        def reload(*args: object, **kwargs: object) -> int:
            if writes_before_reload is not None:
                writes_before_reload.append(write_args.call_count)
            if reload_error is not None:
                raise reload_error
            return 0

        with (
            patch.object(daemon.sys, "platform", platform),
            patch.object(
                daemon.daemon_util,
                "find_daemon_binary",
                return_value="/usr/local/bin/edenfs",
            ),
            patch.object(
                daemon,
                "get_edenfs_cmd",
                return_value=(
                    ["/usr/local/bin/edenfs", "--edenfs"],
                    "/usr/local/libexec/eden/edenfs_privhelper",
                ),
            ),
            patch.object(
                daemon,
                "get_edenfs_environment",
                return_value={"MALLOC_CONF": "narenas:16"},
            ),
            patch.object(
                daemon, "prepare_edenfs_privileges", side_effect=prepare_privileges
            ),
            patch.object(
                daemon,
                "should_use_systemd_lifecycle_management",
                return_value=systemd,
            ),
            patch.object(daemon, "_try_setup_systemd_env", return_value=systemd),
            patch.object(daemon, "_systemctl_start_or_reload", side_effect=reload),
            patch.object(daemon, "maybe_edensparse_migration"),
            patch.object(daemon.subprocess, "call", return_value=0) as call,
            patch.object(daemon.daemon_util, "write_daemon_args_file", new=write_args),
        ):
            exit_code = daemon._start_edenfs_service(
                instance,
                takeover=True,
                force_takeover=force_takeover,
                only_if_idle=only_if_idle,
            )
        return exit_code, write_args, call

    def test_start_writes_the_args_file_without_systemd(self) -> None:
        # The daemon reads the args file back to arm the privhelper.
        instance: MagicMock = MagicMock(spec=EdenInstance)

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            exit_code, write_args, _call = self._start_edenfs_service(instance)

        self.assertEqual(exit_code, 0)
        write_args.assert_called_once_with(
            instance.state_dir,
            ["/usr/local/bin/edenfs", "--edenfs", "--takeover"],
            {"MALLOC_CONF": "narenas:16"},
            ["/usr/local/bin/edenfs", "--edenfs"],
        )

    def test_start_records_a_restart_command_without_sudo_or_takeover(self) -> None:
        instance: MagicMock = MagicMock(spec=EdenInstance)

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            _exit_code, write_args, _call = self._start_edenfs_service(
                instance,
                prepare_privileges=lambda _binary, cmd, env, _privhelper: (
                    ["/usr/bin/sudo", "MALLOC_CONF=narenas:16"] + cmd,
                    env,
                ),
            )

        # The restart command was snapshotted before sudo and --takeover were
        # added, because the privhelper replays it after dropping privileges.
        launch_cmd = write_args.call_args.args[1]
        self.assertEqual(launch_cmd[0], "/usr/bin/sudo")
        self.assertIn("--takeover", launch_cmd)
        self.assertEqual(
            write_args.call_args.args[3], ["/usr/local/bin/edenfs", "--edenfs"]
        )

    def test_start_skips_the_args_file_on_windows(self) -> None:
        instance: MagicMock = MagicMock(spec=EdenInstance)

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            _exit_code, write_args, _call = self._start_edenfs_service(
                instance, platform="win32"
            )

        write_args.assert_not_called()

    def test_start_survives_an_unwritable_args_file(self) -> None:
        instance: MagicMock = MagicMock(spec=EdenInstance)

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            with patch.object(daemon, "print_stderr") as print_stderr:
                exit_code, _write_args, call = self._start_edenfs_service(
                    instance, write_args_error=OSError("read-only file system")
                )

        self.assertEqual(exit_code, 0)
        call.assert_called_once()
        self.assertIn("read-only file system", print_stderr.call_args_list[0].args[0])

    def test_start_under_systemd_fails_on_an_unwritable_args_file(self) -> None:
        instance: MagicMock = MagicMock(spec=EdenInstance)

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            with patch.object(daemon, "print_stderr") as print_stderr:
                exit_code, _write_args, _call = self._start_edenfs_service(
                    instance,
                    platform="linux",
                    systemd=True,
                    write_args_error=OSError("read-only file system"),
                )

        self.assertEqual(exit_code, 1)
        self.assertIn("read-only file system", print_stderr.call_args.args[0])

    def test_forced_takeover_under_systemd_drops_the_force_flag_after_reload(
        self,
    ) -> None:
        # systemd replays the args file on every reload, so the flag must not
        # outlive the one takeover that asked for it.
        instance: MagicMock = MagicMock(spec=EdenInstance)

        writes_before_reload: List[int] = []
        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            exit_code, write_args, _call = self._start_edenfs_service(
                instance,
                platform="linux",
                systemd=True,
                force_takeover=True,
                only_if_idle=True,
                writes_before_reload=writes_before_reload,
            )

        self.assertEqual(exit_code, 0)
        self.assertEqual(write_args.call_count, 2)
        # The reload replays the first write; the second comes after it.
        self.assertEqual(writes_before_reload, [1])
        armed_cmd = write_args.call_args_list[0].args[1]
        self.assertIn("--takeover", armed_cmd)
        self.assertIn("--forceTakeover", armed_cmd)
        self.assertIn("--takeoverOnlyIfIdle", armed_cmd)
        self.assertIn("--undefok=forceTakeover,takeoverOnlyIfIdle", armed_cmd)
        disarmed_cmd = write_args.call_args_list[1].args[1]
        self.assertIn("--takeover", disarmed_cmd)
        self.assertNotIn("--forceTakeover", disarmed_cmd)
        self.assertNotIn("--takeoverOnlyIfIdle", disarmed_cmd)
        self.assertNotIn("--undefok=forceTakeover,takeoverOnlyIfIdle", disarmed_cmd)

    def test_takeover_flags_are_dropped_even_when_the_reload_raises(self) -> None:
        instance: MagicMock = MagicMock(spec=EdenInstance)
        write_args = MagicMock()

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            with self.assertRaises(RuntimeError):
                self._start_edenfs_service(
                    instance,
                    platform="linux",
                    systemd=True,
                    force_takeover=True,
                    write_args=write_args,
                    reload_error=RuntimeError("systemd-escape is missing"),
                )

        self.assertEqual(write_args.call_count, 2)
        self.assertNotIn("--forceTakeover", write_args.call_args_list[1].args[1])

    def test_a_failed_disarming_write_leaves_the_args_file_alone(self) -> None:
        instance: MagicMock = MagicMock(spec=EdenInstance)
        # The armed write succeeds, the disarming one fails.
        write_args = MagicMock(side_effect=[None, OSError("read-only file system")])

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            with patch.object(daemon, "print_stderr") as print_stderr:
                exit_code, _write_args, _call = self._start_edenfs_service(
                    instance,
                    platform="linux",
                    systemd=True,
                    force_takeover=True,
                    write_args=write_args,
                )

        self.assertEqual(exit_code, 0)
        self.assertEqual(write_args.call_count, 2)
        self.assertIn("read-only file system", print_stderr.call_args.args[0])
        self.assertIn("would replay", print_stderr.call_args.args[0])

    def test_start_removes_a_stale_args_file_when_the_write_fails(self) -> None:
        instance: MagicMock = MagicMock(spec=EdenInstance)

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            stale = _write_stale_args_file(instance.state_dir)
            with patch.object(daemon, "print_stderr") as print_stderr:
                self._start_edenfs_service(
                    instance, write_args_error=OSError("read-only file system")
                )
            self.assertFalse(stale.exists())

        self.assertIn(
            "will not be auto-restarted", print_stderr.call_args_list[0].args[0]
        )

    def test_start_warns_when_a_stale_args_file_survives(self) -> None:
        instance: MagicMock = MagicMock(spec=EdenInstance)
        surviving: MagicMock = MagicMock(spec=Path)
        surviving.unlink.side_effect = OSError("read-only file system")
        surviving.exists.return_value = True

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            with (
                patch.object(daemon, "_daemon_args_file", return_value=surviving),
                patch.object(daemon, "print_stderr") as print_stderr,
            ):
                exit_code, _write_args, _call = self._start_edenfs_service(
                    instance, write_args_error=OSError("read-only file system")
                )

        self.assertEqual(exit_code, 0)
        surviving.unlink.assert_called_once_with(missing_ok=True)
        self.assertIn(
            "may be auto-restarted from an earlier start's command",
            print_stderr.call_args_list[0].args[0],
        )

    def test_start_skips_the_args_file_when_privhelper_restart_is_off(self) -> None:
        instance: MagicMock = MagicMock(spec=EdenInstance)

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            _exit_code, write_args, _call = self._start_edenfs_service(
                instance, privhelper_restart=False
            )

        write_args.assert_not_called()

    def test_start_under_systemd_ignores_the_privhelper_restart_config(self) -> None:
        # systemd is launched from the file, so its write is not the one the
        # restart-edenfs-on-crash knob gates.
        instance: MagicMock = MagicMock(spec=EdenInstance)

        with tempfile.TemporaryDirectory() as temp_dir:
            instance.state_dir = Path(temp_dir)
            _exit_code, write_args, _call = self._start_edenfs_service(
                instance, platform="linux", systemd=True, privhelper_restart=False
            )

        write_args.assert_called_once()
