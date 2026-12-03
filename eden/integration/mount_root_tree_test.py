#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

from pathlib import Path

from eden.fs.service.eden.thrift_types import FaultDefinition

from .lib import edenclient, testcase


@testcase.eden_repo_test(run_on_nfs=False, run_coroutines=False, run_io_uring=False)
class MountRootTreeTest(testcase.EdenRepoTest):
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

    def test_mount_fails_without_the_root_tree(self) -> None:
        self.eden.unmount(Path(self.mount))
        self.make_root_tree_unavailable()

        with self.assertRaises(edenclient.EdenCommandError) as context:
            self.eden.mount(Path(self.mount))
        self.assertIn("injected root tree failure", context.exception.stderr)

        self.remove_fault("SaplingBackingStore::getRootTree")
        self.eden.mount(Path(self.mount))
        self.assert_mounted()
