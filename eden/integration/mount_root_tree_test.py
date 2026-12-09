#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

from pathlib import Path
from typing import Dict, List, Optional

from eden.fs.service.eden.thrift_types import FaultDefinition

from .lib import edenclient, testcase


class MountRootTreeTestBase(testcase.EdenRepoTest):
    """Mounting a checkout and the root tree of its commit, which can need a
    remote fetch and therefore credentials."""

    git_test_supported = False
    enable_fault_injection = True

    def populate_repo(self) -> None:
        self.repo.write_file("hello", "hola\n")
        self.repo.commit("Initial commit.")

    def make_root_tree_unavailable(self) -> None:
        with self.eden.get_thrift_client() as client:
            client.injectFault(
                FaultDefinition(
                    keyClass="SaplingBackingStore::getRootTree",
                    keyValueRegex=".*",
                    errorType="runtime_error",
                    errorMessage="injected root tree failure",
                )
            )

    def assert_mounted(self) -> None:
        self.assertEqual("RUNNING", self.eden.list_cmd_simple().get(self.mount))
        self.assertEqual("hola\n", (Path(self.mount) / "hello").read_text())


@testcase.eden_repo_test(run_on_nfs=False, run_coroutines=False, run_io_uring=False)
class MountRootTreeTest(MountRootTreeTestBase):
    def test_mount_fails_without_the_root_tree(self) -> None:
        self.eden.unmount(Path(self.mount))
        self.make_root_tree_unavailable()

        with self.assertRaises(edenclient.EdenCommandError) as context:
            self.eden.mount(Path(self.mount))
        self.assertIn("injected root tree failure", context.exception.stderr)

        self.remove_fault("SaplingBackingStore::getRootTree")
        self.eden.mount(Path(self.mount))
        self.assert_mounted()


class MountWithoutRootTreeTestBase(MountRootTreeTestBase):
    online_fsck: bool = False

    def edenfs_extra_config(self) -> Optional[Dict[str, List[str]]]:
        configs = dict(super().edenfs_extra_config() or {})
        configs["mount"] = list(configs.get("mount", [])) + [
            "mount-without-root-tree = true"
        ]
        configs["overlay"] = list(configs.get("overlay", [])) + [
            f"online-fsck = {str(self.online_fsck).lower()}"
        ]
        return configs


@testcase.eden_repo_test(run_on_nfs=False, run_coroutines=False, run_io_uring=False)
class MountWithoutRootTreeTest(MountWithoutRootTreeTestBase):
    def test_mount_after_a_clean_unmount_does_not_need_the_root_tree(
        self,
    ) -> None:
        self.eden.unmount(Path(self.mount))
        self.make_root_tree_unavailable()

        self.eden.mount(Path(self.mount))

        self.assert_mounted()
        self.assertEqual(
            1, self.get_counters().get("overlay.mount_without_root_tree.sum", 0)
        )

    def test_mount_after_an_unclean_shutdown_needs_the_root_tree(self) -> None:
        self.eden.unmount(Path(self.mount))
        # What a crash leaves: the overlay check runs at the next mount.
        (
            self.eden.overlay_dir_for_mount(Path(self.mount)) / "next-inode-number"
        ).unlink()
        self.make_root_tree_unavailable()

        with self.assertRaises(edenclient.EdenCommandError) as context:
            self.eden.mount(Path(self.mount))
        self.assertIn("injected root tree failure", context.exception.stderr)


@testcase.eden_repo_test(run_on_nfs=False, run_coroutines=False, run_io_uring=False)
class MountWithoutRootTreeOnlineFsckTest(MountWithoutRootTreeTestBase):
    online_fsck = True

    def test_mount_after_an_unclean_shutdown_does_not_need_the_root_tree(
        self,
    ) -> None:
        self.eden.unmount(Path(self.mount))
        # What a crash leaves. The inode reservation, still in place, lets
        # online fsck skip the overlay check, the only step of this mount that
        # needs the root tree.
        (
            self.eden.overlay_dir_for_mount(Path(self.mount)) / "next-inode-number"
        ).unlink()
        self.make_root_tree_unavailable()

        self.eden.mount(Path(self.mount))

        self.assert_mounted()
        counters = self.get_counters()
        self.assertEqual(1, counters.get("overlay.online_fsck_startup_skip.sum", 0))
        self.assertEqual(1, counters.get("overlay.mount_without_root_tree.sum", 0))
