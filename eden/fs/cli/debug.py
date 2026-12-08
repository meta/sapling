#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# pyre-strict


import argparse
import binascii
import collections
import collections.abc
import datetime
import inspect
import json
import os
import re
import shlex
import stat
import subprocess
import sys
import time
from pathlib import Path
from typing import (
    Any,
    Callable,
    cast,
    DefaultDict,
    Dict,
    IO,
    Iterator,
    List,
    Optional,
    Pattern,
    Sequence,
    Tuple,
    Type,
    Union,
)

import eden.dirstate
import eden.fs.service.eden.thrift_types as eden_thrift_types
from eden.fs.cli.cmd_util import get_eden_instance
from eden.fs.service.eden.thrift_clients import EdenService as ModernEdenService
from eden.fs.service.eden.thrift_enums import AttributesRequestScope
from eden.fs.service.eden.thrift_types import (
    AclInfoOrError,
    Blake3OrError,
    BlobMetadataOrError,
    BlobMetadataWithOrigin,
    DataFetchOrigin,
    DebugGetBlobMetadataRequest,
    DebugGetRawJournalParams,
    DebugGetScmBlobRequest,
    DebugGetScmTreeRequest,
    DebugInvalidateRequest,
    DebugJournalDelta,
    DigestHashOrError,
    DigestSizeOrError,
    DIS_COMPUTE_ACCURATE_MODE,
    DIS_COMPUTE_BLOB_SIZES,
    DIS_NOT_RECURSIVE,
    DIS_REQUIRE_LOADED,
    DIS_REQUIRE_MATERIALIZED,
    EdenError,
    FileAttributeDataOrErrorV2,
    FileAttributeDataV2,
    FileAttributes,
    GetAttributesFromFilesParams,
    ModeOrError,
    MountId,
    MtimeOrError,
    ObjectIdOrError,
    ScmBlobMetadata,
    ScmBlobOrError,
    ScmBlobWithOrigin,
    ScmTreeEntry,
    ScmTreeOrError,
    ScmTreeWithOrigin,
    Sha1OrError,
    SizeOrError,
    SourceControlTypeOrError,
    SyncBehavior,
    TimeSpec,
    TreeInodeDebugInfo,
    UnderAclOrError,
)
from thrift.python.serializer import Protocol, serialize as thrift_serialize
from thrift.python.types import Struct as ThriftStruct

from . import (
    cmd_util,
    rage as rage_mod,
    stats_print,
    subcmd as subcmd_mod,
    tabulate,
    ui as ui_mod,
)
from .config import EdenCheckout, EdenInstance
from .subcmd import Subcmd
from .util import format_cmd, format_mount, print_stderr, split_inodes_by_operation_type


MB: int = 1024**2
debug_cmd = subcmd_mod.Decorator()


# This is backported from Python 3.9.
#
# TODO: Use argparse.BooleanOptionalAction when we
# can expect Python 3.9 or later.
class BooleanOptionalAction(argparse.Action):
    # pyre-fixme[3]: Return type must be annotated.
    def __init__(
        self,
        # pyre-fixme[2]: Parameter must be annotated.
        option_strings,
        # pyre-fixme[2]: Parameter must be annotated.
        dest,
        # pyre-fixme[2]: Parameter must be annotated.
        default=None,
        # pyre-fixme[2]: Parameter must be annotated.
        type=None,
        # pyre-fixme[2]: Parameter must be annotated.
        choices=None,
        # pyre-fixme[2]: Parameter must be annotated.
        required=False,
        # pyre-fixme[2]: Parameter must be annotated.
        help=None,
        # pyre-fixme[2]: Parameter must be annotated.
        metavar=None,
    ):
        _option_strings = []
        for option_string in option_strings:
            _option_strings.append(option_string)

            if option_string.startswith("--"):
                option_string = "--no-" + option_string[2:]
                _option_strings.append(option_string)

        super().__init__(
            option_strings=_option_strings,
            dest=dest,
            nargs=0,
            default=default,
            type=type,
            choices=choices,
            required=required,
            help=help,
            metavar=metavar,
        )

    # pyre-fixme[3]: Return type must be annotated.
    # pyre-fixme[2]: Parameter must be annotated.
    def __call__(self, parser, namespace, values, option_string=None):
        if option_string in self.option_strings:
            # pyrefly: ignore [missing-attribute]
            setattr(namespace, self.dest, not option_string.startswith("--no-"))

    # pyre-fixme[3]: Return type must be annotated.
    def format_usage(self):
        return " | ".join(self.option_strings)


def escape_path(value: bytes) -> str:
    """
    Take a binary path value, and return a printable string, with special
    characters escaped.
    """

    def human_readable_byte(b: int) -> str:
        if b < 0x20 or b >= 0x7F:
            return "\\x{:02x}".format(b)
        elif b == ord(b"\\"):
            return "\\\\"
        return chr(b)

    return "".join(human_readable_byte(b) for b in value)


def hash_str(value: bytes) -> str:
    """
    Take a hash as a binary value, and return it represented as a hexadecimal
    string.
    """
    return binascii.hexlify(value).decode("utf-8")


def object_id_str(value: bytes) -> str:
    # While we migrate the representation of object IDs, continue to support
    # older versions of EdenFS returning 20-byte binary hashes.
    if len(value) == 20:
        return hash_str(value)
    return value.decode("utf-8", errors="replace")


def parse_object_id(value: str) -> bytes:
    return value.encode()


@debug_cmd("parents", "Show EdenFS's current working copy parent")
class ParentsCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "path",
            nargs=argparse.OPTIONAL,
            help="The path to an EdenFS mount point. Uses `pwd` by default.",
        )

        parser.add_argument(
            "--hg", action="store_true", help="Include Mercurial's parents in output"
        )

    def _commit_hex(self, commit: bytes) -> str:
        return binascii.hexlify(commit).decode("utf-8")

    def run(self, args: argparse.Namespace) -> int:
        null_commit_id = 20 * b"\x00"

        path = args.path or os.getcwd()
        _, checkout, _ = cmd_util.require_checkout(args, path)
        try:
            working_copy_parent, checked_out_revision = checkout.get_snapshot()[0:2]
        except Exception as ex:
            print_stderr(f"error parsing EdenFS snapshot : {ex}")
            return 1

        if args.hg:
            hg_parents, _, _ = _get_dirstate_data(checkout)

            print("Mercurial p0: {}".format(self._commit_hex(hg_parents[0])))
            if hg_parents[1] != null_commit_id:
                print("Mercurial p1: {}".format(self._commit_hex(hg_parents[1])))
            print("EdenFS snapshot: {}".format(working_copy_parent))
        else:
            print(working_copy_parent)

        return 0


@debug_cmd("localreponame", "Print the basename of the EdenFS checkout path")
class LocalRepoNameCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "path",
            nargs=argparse.OPTIONAL,
            help="The path to an EdenFS mount point. Uses `pwd` by default.",
        )

    def run(self, args: argparse.Namespace) -> int:
        path = args.path or os.getcwd()
        _, checkout, _ = cmd_util.find_checkout(args, path)
        if checkout is None:
            return 1
        print(checkout.path.name, file=sys.stdout)
        return 0


@debug_cmd(
    "tree",
    "Show EdenFS's data for a source control tree. Fetches from ObjectStore "
    "by default: use options to inspect different origins.",
)
class TreeCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        add_get_object_options(parser, "tree")
        parser.add_argument("mount", help="The EdenFS mount point path.")
        parser.add_argument("id", help="The tree ID")

    def print_all_trees(self, trees: Sequence[ScmTreeWithOrigin]) -> None:
        print_all_objects(
            trees,
            "tree",
            lambda tree: tree.scmTreeData.type is not ScmTreeOrError.Type.treeEntries,
            lambda trees: trees[0].scmTreeData.treeEntries
            == trees[1].scmTreeData.treeEntries,
            lambda tree: print_tree(tree.scmTreeData.treeEntries),
        )

    def print_tree_or_error(self, treeOrError: ScmTreeOrError) -> None:
        if treeOrError.type is ScmTreeOrError.Type.treeEntries:
            print_tree(treeOrError.treeEntries)
        else:
            error = treeOrError.error
            sys.stdout.buffer.write(f"ERROR fetching data: {error}\n".encode())

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, _rel_path = cmd_util.require_checkout(args, args.mount)
        tree_id = parse_object_id(args.id)

        origin_flags = get_origin_flags(args)

        with instance.get_thrift_client() as client:
            resp = client.debugGetTree(
                DebugGetScmTreeRequest(
                    mountId=MountId(mountPoint=bytes(checkout.path)),
                    id=tree_id,
                    origins=origin_flags,
                )
            )
            if args.all:
                self.print_all_trees(resp.trees)
            else:
                self.print_tree_or_error(resp.trees[0].scmTreeData)
        return 0


class Process:
    # pyre-fixme[2]: Parameter must be annotated.
    def __init__(self, pid, cmd, mount) -> None:
        # pyre-fixme[4]: Attribute must be annotated.
        self.pid = pid
        # pyre-fixme[4]: Attribute must be annotated.
        self.cmd = format_cmd(cmd)
        self.fetch_count = 0
        # pyre-fixme[4]: Attribute must be annotated.
        self.mount = format_mount(mount)

    def set_fetches(self, fetch_counts: int) -> None:
        self.fetch_count = fetch_counts


@debug_cmd("processfetch", "List processes and fetch counts")
class ProcessFetchCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "-s",
            "--short-cmdline",
            action="store_true",
            default=False,
            help="Show commands without arguments, otherwise show the entire cmdlines",
        )
        parser.add_argument(
            "-a",
            "--all-processes",
            action="store_true",
            default=False,
            help="Default option only lists recent processes. This option shows all "
            "processes from the beginning of this EdenFS. Old cmdlines might be unavailable",
        )
        parser.add_argument(
            "-m",
            "--mount",
            action="store_true",
            default=False,
            help="Show mount base name for each process",
        )
        parser.add_argument(
            "-t",
            "--time-window",
            type=int,
            default=16,
            help="Time window in seconds for access data collection (default: 16)",
        )

    def run(self, args: argparse.Namespace) -> int:
        # pyre-fixme[31]: Expression `Process())]` is not a valid type.
        processes: Dict[int, Process()] = {}

        header = ["PID", "FETCH COUNT", "CMD"]
        if args.mount:
            header.insert(1, "MOUNT")
        rows = []

        eden = cmd_util.get_eden_instance(args)
        with eden.get_thrift_client() as client:
            # Get the data in the past args.time_window seconds. All data is collected only within
            # this period except that fetchCountsByPid is from the beginning of start
            counts = client.getAccessCounts(args.time_window)

            for mount, accesses in counts.accessesByMount.items():
                # Get recent process accesses
                for pid, _ in accesses.accessCountsByPid.items():
                    cmd = counts.cmdsByPid.get(pid, b"<unknown>")
                    processes[pid] = Process(pid, cmd, mount)

                # When querying older versions of EdenFS fetchCountsByPid will be None
                fetch_counts_by_pid = accesses.fetchCountsByPid or {}

                # Set fetch counts for recent processes
                for pid, fetch_counts in fetch_counts_by_pid.items():
                    if pid not in processes:
                        if not args.all_processes:
                            continue
                        else:
                            cmd = counts.cmdsByPid.get(pid, b"<unknown>")
                            processes[pid] = Process(pid, cmd, mount)

                    processes[pid].set_fetches(fetch_counts)

        sorted_processes = sorted(
            processes.items(), key=lambda x: x[1].fetch_count, reverse=True
        )

        for pid, process in sorted_processes:
            if process.fetch_count:
                row: Dict[str, str] = {}
                cmd = process.cmd
                if args.short_cmdline:
                    cmd = cmd.split()[0]
                # pyrefly: ignore [unsupported-operation]
                row["PID"] = pid
                row["FETCH COUNT"] = process.fetch_count
                row["CMD"] = cmd
                if args.mount:
                    row["MOUNT"] = process.mount
                rows.append(row)

        print(tabulate.tabulate(header, rows))
        return 0


def add_get_object_options(parser: argparse.ArgumentParser, objectType: str) -> None:
    group = parser.add_mutually_exclusive_group()
    group.add_argument(
        "-o",
        "--object-cache-only",
        action="store_true",
        default=False,
        help=f"Only check the in memory object cache for the {objectType}",
    )
    group.add_argument(
        "-d",  # d for "disk cache"
        "--hgcache-only",
        action="store_true",
        default=False,
        help=f"Only check the hgcache for the {objectType}",
    )
    group.add_argument(
        "-r",
        "--remote-only",
        action="store_true",
        default=False,
        help=f"Only fetch the {objectType} from the servers. ",
    )
    group.add_argument(
        "-a",
        "--all",
        action="store_true",
        default=False,
        help=f"Fetch the {objectType} from all storage locations and display their contents. ",
    )


def get_origin_flags(args: argparse.Namespace) -> int:
    origin_flags = DataFetchOrigin.ANYWHERE
    if args.object_cache_only:
        origin_flags = DataFetchOrigin.MEMORY_CACHE
    elif args.hgcache_only:
        origin_flags = DataFetchOrigin.LOCAL_BACKING_STORE
    elif args.remote_only:
        origin_flags = DataFetchOrigin.REMOTE_BACKING_STORE
    elif args.all:
        origin_flags = (
            DataFetchOrigin.MEMORY_CACHE
            | DataFetchOrigin.LOCAL_BACKING_STORE
            | DataFetchOrigin.REMOTE_BACKING_STORE
            | DataFetchOrigin.ANYWHERE
        )
    return origin_flags


def origin_to_text(origin: DataFetchOrigin) -> str:
    if origin == DataFetchOrigin.MEMORY_CACHE:
        return "object cache"
    elif origin == DataFetchOrigin.LOCAL_BACKING_STORE:
        return "hgcache"
    elif origin == DataFetchOrigin.REMOTE_BACKING_STORE:
        return "servers"
    elif origin == DataFetchOrigin.ANYWHERE:
        return "EdenFS complete data fetching behavior"
    return "<unknown>"


def print_blob(blob: bytes) -> None:
    sys.stdout.buffer.write(blob)


def print_tree(treeEntries: Sequence[ScmTreeEntry]) -> None:
    max_object_id_len = max(
        (len(object_id_str(entry.id)) for entry in treeEntries), default=0
    )
    for entry in treeEntries:
        file_type_flags, perms = _parse_mode(entry.mode)
        print(
            "{} {:4o} {:<{}} {}".format(
                file_type_flags,
                perms,
                object_id_str(entry.id),
                max_object_id_len,
                escape_path(entry.name),
            )
        )


def print_blob_metadata(id: str, metadata: ScmBlobMetadata) -> None:
    print("Blob ID: {}".format(id))
    print("Size:    {}".format(metadata.size))
    print("SHA-1:   {}".format(hash_str(metadata.contentsSha1)))


def print_all_objects(
    objects: Sequence[Any],
    object_type: str,
    # pyre-fixme[24]: Generic type `Callable` expects 2 type parameters.
    is_error: Callable,
    # pyre-fixme[24]: Generic type `Callable` expects 2 type parameters.
    equal: Callable,
    # pyre-fixme[24]: Generic type `Callable` expects 2 type parameters.
    print_data: Callable,
) -> None:
    non_error_objects = []
    for obj in objects:
        non_error_found = not is_error(obj)
        pretty_origin = origin_to_text(obj.origin)
        pretty_non_error_found = "hit" if non_error_found else "miss"
        print(f"{pretty_origin}: {pretty_non_error_found}")
        if non_error_found:
            non_error_objects.append(obj)

    if len(non_error_objects) == 0:
        return
    if len(non_error_objects) == 1:
        print("\n")
        print_data(non_error_objects[0])
        return

    objects_match = True
    for obj in non_error_objects[1::]:
        if not equal((obj, non_error_objects[0])):
            objects_match = False
            break

    if objects_match:
        print(f"\nAll {object_type}s match :) \n")
        print_data(non_error_objects[0])
    else:
        print(f"\n!!!!! {object_type} mismatch !!!!! \n")
        for obj in non_error_objects:
            pretty_fromwhere = origin_to_text(obj.origin)
            print(f"{object_type} from {pretty_fromwhere}\n")
            print("-----------------------------\n")
            print_data(obj)
            print("\n-----------------------------\n\n")


@debug_cmd(
    "blob",
    "Show EdenFS's data for a source control blob. Fetches from ObjectStore "
    "by default: use options to inspect different origins.",
)
class BlobCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        add_get_object_options(parser, "blob")
        parser.add_argument(
            "mount",
            help="The EdenFS mount point path.",
        )
        parser.add_argument("id", help="The blob ID")

    def print_blob_or_error(self, blobOrError: ScmBlobOrError) -> None:
        if blobOrError.type is ScmBlobOrError.Type.blob:
            print_blob(blobOrError.blob)
        else:
            error = blobOrError.error
            sys.stdout.buffer.write(f"ERROR fetching data: {error}\n".encode())

    def print_all_blobs(self, blobs: Sequence[ScmBlobWithOrigin]) -> None:
        print_all_objects(
            blobs,
            "blob",
            lambda blob: blob.blob.type is not ScmBlobOrError.Type.blob,
            lambda blobs: blobs[0].blob.blob == blobs[1].blob.blob,
            lambda blob: print_blob(blob.blob.blob),
        )

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, _rel_path = cmd_util.require_checkout(args, args.mount)
        blob_id = parse_object_id(args.id)

        origin_flags = get_origin_flags(args)

        with instance.get_thrift_client() as client:
            data = client.debugGetBlob(
                DebugGetScmBlobRequest(
                    mountId=MountId(mountPoint=bytes(checkout.path)),
                    id=blob_id,
                    origins=origin_flags,
                )
            )
            if args.all:
                self.print_all_blobs(data.blobs)
            else:
                self.print_blob_or_error(data.blobs[0].blob)

        return 0


@debug_cmd("blobmeta", "Show EdenFS's metadata about a source control blob")
class BlobMetaCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        add_get_object_options(parser, "blob metadata")
        parser.add_argument("mount", help="The EdenFS mount point path.")
        parser.add_argument("id", help="The blob ID")

    def print_blob_metadata_or_error(
        self, id: str, metadataOrError: BlobMetadataOrError
    ) -> None:
        if metadataOrError.type is BlobMetadataOrError.Type.metadata:
            print_blob_metadata(id, metadataOrError.metadata)
        else:
            error = metadataOrError.error
            sys.stdout.buffer.write(f"ERROR fetching data: {error}\n".encode())

    def print_all_blob_metadatas(
        self, id: str, blob_metadatas: Sequence[BlobMetadataWithOrigin]
    ) -> None:
        print_all_objects(
            blob_metadatas,
            "blob metadata",
            lambda metadata: metadata.metadata.type
            is not BlobMetadataOrError.Type.metadata,
            lambda metadatas: metadatas[0].metadata.metadata
            == metadatas[1].metadata.metadata,
            lambda metadata: print_blob_metadata(id, metadata.metadata.metadata),
        )

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, _rel_path = cmd_util.require_checkout(args, args.mount)
        blob_id = parse_object_id(args.id)

        origin_flags = get_origin_flags(args)

        with instance.get_thrift_client() as client:
            info = client.debugGetBlobMetadata(
                DebugGetBlobMetadataRequest(
                    mountId=MountId(mountPoint=bytes(checkout.path)),
                    id=blob_id,
                    origins=origin_flags,
                )
            )

        if args.all:
            self.print_all_blob_metadatas(args.id, info.metadatas)
        else:
            self.print_blob_metadata_or_error(args.id, info.metadatas[0].metadata)

        return 0


_FILE_TYPE_FLAGS: Dict[int, str] = {
    stat.S_IFREG: "f",
    stat.S_IFDIR: "d",
    stat.S_IFLNK: "l",
}


def _parse_mode(mode: int) -> Tuple[str, int]:
    """
    Take a mode value, and return a tuple of (file_type, permissions)
    where file type is a one-character flag indicating if this is a file,
    directory, or symbolic link.
    """
    file_type_str = _FILE_TYPE_FLAGS.get(stat.S_IFMT(mode), "?")
    perms = mode & 0o7777
    return file_type_str, perms


@debug_cmd("buildinfo", "Show the build info for the EdenFS server")
class BuildInfoCmd(Subcmd):
    def run(self, args: argparse.Namespace) -> int:
        instance = cmd_util.get_eden_instance(args)
        do_buildinfo(instance)
        return 0


def do_buildinfo(instance: EdenInstance, out: Optional[IO[bytes]] = None) -> None:
    if out is None:
        out = sys.stdout.buffer
    build_info = instance.get_server_build_info()
    sorted_build_info = collections.OrderedDict(sorted(build_info.items()))
    for key, value in sorted_build_info.items():
        out.write(b"%s: %s\n" % (key.encode(), value.encode()))


@debug_cmd("systemd", "Print the systemd unit name for this EdenFS instance")
class SystemdCmd(Subcmd):
    def run(self, args: argparse.Namespace) -> int:
        if sys.platform != "linux":
            print(
                "error: eden debug systemd is only supported on Linux", file=sys.stderr
            )
            return 1
        instance = cmd_util.get_eden_instance(args)
        from . import daemon

        try:
            unit = daemon._get_systemd_unit(instance)
            print(unit)
            return 0
        except (RuntimeError, OSError) as e:
            print(f"error: failed to get systemd unit name: {e}", file=sys.stderr)
            return 1


@debug_cmd(
    "gc_process_fetch", "clear and start a new recording of process fetch counts"
)
class GcProcessFetchCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "mount",
            nargs=argparse.OPTIONAL,
            help="The path to an EdenFS mount point. If not specified,"
            " process fetch data will be cleared for all mounts.",
        )

    def run(self, args: argparse.Namespace) -> int:
        eden = cmd_util.get_eden_instance(args)
        with eden.get_thrift_client() as client:
            if args.mount:
                instance, checkout, _rel_path = cmd_util.require_checkout(
                    args, args.mount
                )
                client.clearFetchCountsByMount(bytes(checkout.path))
            else:
                client.clearFetchCounts()
        return 0


@debug_cmd("subscribe", "Subscribes to journal changes. Responses are in JSON format")
class SubscribeCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "mount_point",
            nargs=argparse.OPTIONAL,
            help="The path to an EdenFS mount point. Uses `pwd` by default.",
        )
        parser.add_argument(
            "--throttle",
            help="Number of milliseconds to wait between events.",
        )

    def run(self, args: argparse.Namespace) -> int:
        raise NotImplementedError("Stub -- only implemented in Rust")


@debug_cmd("hg_copy_map_get_all", "Copymap for dirstate")
class HgCopyMapGetAllCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "path",
            nargs=argparse.OPTIONAL,
            help="The path to an EdenFS mount point. Uses `pwd` by default.",
        )

    def run(self, args: argparse.Namespace) -> int:
        path = args.path or os.getcwd()
        _instance, checkout, _rel_path = cmd_util.require_checkout(args, path)
        _parents, _dirstate_tuples, copymap = _get_dirstate_data(checkout)
        _print_copymap(copymap)
        return 0


def _print_copymap(copy_map: Dict[str, str]) -> None:
    copies = [f"{item[1]} -> {item[0]}" for item in copy_map.items()]
    copies.sort()
    for copy in copies:
        print(copy)


@debug_cmd("hg_dirstate", "Print full dirstate")
class HgDirstateCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "path",
            nargs=argparse.OPTIONAL,
            help="The path to an EdenFS mount point. Uses `pwd` by default.",
        )

    def run(self, args: argparse.Namespace) -> int:
        path = args.path or os.getcwd()
        _instance, checkout, _rel_path = cmd_util.require_checkout(args, path)
        _parents, dirstate_tuples, copymap = _get_dirstate_data(checkout)
        out = ui_mod.get_output()
        entries = list(dirstate_tuples.items())
        out.writeln(f"Non-normal Files ({len(entries)}):", attr=out.BOLD)
        entries.sort(key=lambda entry: entry[0])  # Sort by key.
        for path, dirstate_tuple in entries:
            _print_hg_nonnormal_file(Path(os.fsdecode(path)), dirstate_tuple, out)

        out.writeln(f"Copymap ({len(copymap)}):", attr=out.BOLD)
        _print_copymap(copymap)
        return 0


def _print_hg_nonnormal_file(
    rel_path: Path,
    dirstate_tuple: Tuple[str, Any, int],
    out: ui_mod.Output,
) -> None:
    status = _dirstate_char_to_name(dirstate_tuple[0])
    merge_state = _dirstate_merge_state_to_name(dirstate_tuple[2])

    out.writeln(f"{rel_path}", fg=out.GREEN)
    out.writeln(f"    status = {status}")
    out.writeln(f"    mode = {oct(dirstate_tuple[1])}")
    out.writeln(f"    mergeState = {merge_state}")


def _dirstate_char_to_name(state: str) -> str:
    if state == "n":
        return "Normal"
    elif state == "m":
        return "NeedsMerging"
    elif state == "r":
        return "MarkedForRemoval"
    elif state == "a":
        return "MarkedForAddition"
    elif state == "?":
        return "NotTracked"
    else:
        raise Exception(f"Unrecognized dirstate char: {state}")


def _dirstate_merge_state_to_name(merge_state: int) -> str:
    if merge_state == 0:
        return "NotApplicable"
    elif merge_state == -1:
        return "BothParents"
    elif merge_state == -2:
        return "OtherParent"
    else:
        raise Exception(f"Unrecognized merge_state value: {merge_state}")


def _get_dirstate_data(
    checkout: EdenCheckout,
) -> Tuple[Tuple[bytes, bytes], Dict[str, Tuple[str, Any, int]], Dict[str, str]]:
    """Returns a tuple of (parents, dirstate_tuples, copymap).
    On error, returns None.
    """
    filename = checkout.hg_dot_path.joinpath("dirstate")
    with filename.open("rb") as f:
        return eden.dirstate.read(f, str(filename))


@debug_cmd("inode", "Show data about loaded inodes")
class InodeCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "path",
            help="The path to the EdenFS mount point.  If a subdirectory inside "
            "a mount point is specified, only data about inodes under the "
            "specified subdirectory will be reported.",
        )
        parser.add_argument(
            "--recursive",
            action="store_true",
            default=False,
            help="Report data on all subdirectories recursively.",
        )
        parser.add_argument(
            "--show-permission",
            action="store_true",
            default=False,
            help="Show accurate file permissions for each inode. (Not available on Windows)",
        )

    def run(self, args: argparse.Namespace) -> int:
        out = sys.stdout.buffer
        instance, checkout, rel_path = cmd_util.require_checkout(args, args.path)
        with instance.get_thrift_client() as client:
            flags = DIS_REQUIRE_LOADED | DIS_COMPUTE_BLOB_SIZES
            if not args.recursive:
                flags |= DIS_NOT_RECURSIVE
            if args.show_permission:
                flags |= DIS_COMPUTE_ACCURATE_MODE

            results = client.debugInodeStatus(
                bytes(checkout.path),
                bytes(rel_path),
                flags=flags,
                sync=SyncBehavior(),
            )

        out.write(b"%d loaded TreeInodes\n" % len(results))
        for inode_info in results:
            _print_inode_info(inode_info, out)
        return 0


@debug_cmd(
    "modified",
    "Enumerate all potentially-modified inode paths",
    aliases=["materialized"],
)
class MaterializedCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "path",
            default=None,
            nargs=argparse.OPTIONAL,
            help="The path to the EdenFS mount point.  If a subdirectory inside "
            "a mount point is specified, only data about inodes under the "
            "specified subdirectory will be reported.",
        )

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, rel_path = cmd_util.require_checkout(args, args.path)

        with instance.get_thrift_client() as client:
            results = client.debugInodeStatus(
                bytes(checkout.path),
                bytes(rel_path),
                DIS_REQUIRE_MATERIALIZED,
                sync=SyncBehavior(),
            )

        if not results:
            return 0

        by_inode = {}
        for result in results:
            by_inode[result.inodeNumber] = result

        # pyre-fixme[53]: Captured variable `by_inode` is not annotated.
        # pyre-fixme[3]: Return type must be annotated.
        # pyre-fixme[2]: Parameter must be annotated.
        def walk(ino, path):
            print(os.fsdecode(path if path else b"/"))
            try:
                inode = by_inode[ino]
            except KeyError:
                return
            for entry in inode.entries:
                if entry.materialized:
                    walk(entry.inodeNumber, os.path.join(path, entry.name))

        root = results[0]
        # In practice, this condition is always true, because edenfs creates .eden at startup.
        if root.materialized:
            walk(root.inodeNumber, root.path)

        return 0


@debug_cmd("file_stats", "Show data about loaded and written files")
class FileStatsCMD(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument("path", help="The path to the EdenFS mount point")

    def make_file_entries(
        self, paths_and_sizes: List[Tuple[str, int]]
    ) -> List[Dict[str, Union[str, int]]]:
        return [
            {"path": path, "size": file_size} for (path, file_size) in paths_and_sizes
        ]

    def make_summary(self, paths_and_sizes: List[Tuple[str, int]]) -> Dict[str, Any]:
        # large files larger than 10mb are processed differently by mercurial
        large_paths_and_sizes = [
            (path, size) for path, size in paths_and_sizes if size > 10 * MB
        ]
        summary = {
            "file_count": len(paths_and_sizes),
            "total_bytes": sum(size for _, size in paths_and_sizes),
            "large_file_count": len(large_paths_and_sizes),
            "large_files": self.make_file_entries(large_paths_and_sizes),
            "largest_directories_by_file_count": self.get_largest_directories_by_count(
                paths_and_sizes
            ),
        }

        return summary

    @staticmethod
    def get_largest_directories_by_count(
        paths_and_sizes: List[Tuple[str, int]], min_file_count: int = 1000
    ) -> List[Dict[str, Union[int, str]]]:
        """
        Returns a list of directories that contain more than min_file_count
        files.
        """
        directories: DefaultDict[str, int] = collections.defaultdict(int)
        directories["."] = 0
        for filepath, _ in paths_and_sizes:
            for parent in Path(filepath).parents:
                directories[str(parent)] += 1

        directory_list: List[Dict[str, Union[int, str]]] = sorted(
            (
                {"path": path, "file_count": file_count}
                for path, file_count in directories.items()
                if file_count >= min_file_count
            ),
            key=lambda d: d["path"],
        )

        return directory_list

    def run(self, args: argparse.Namespace) -> int:
        request_root = args.path
        instance, checkout, rel_path = cmd_util.require_checkout(args, request_root)

        with instance.get_thrift_client() as client:
            inode_results = client.debugInodeStatus(
                bytes(checkout.path), bytes(rel_path), flags=0, sync=SyncBehavior()
            )

        read_files, written_files = split_inodes_by_operation_type(inode_results)
        operations = {
            "summary": {
                "read": self.make_summary(read_files),
                "written": self.make_summary(written_files),
            },
            "details": {
                "read_files": self.make_file_entries(read_files),
                "written_files": self.make_file_entries(written_files),
            },
        }
        json.dump(operations, fp=sys.stdout, indent=4, separators=(",", ": "))

        return 0


@debug_cmd("fuse_calls", "Show data about outstanding fuse calls")
class FuseCallsCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument("path", help="The path to the EdenFS mount point.")

    def run(self, args: argparse.Namespace) -> int:
        out = sys.stdout.buffer
        instance, checkout, _rel_path = cmd_util.require_checkout(args, args.path)
        with instance.get_thrift_client() as client:
            outstanding_call = client.debugOutstandingFuseCalls(bytes(checkout.path))

        out.write(b"Outstanding FUSE calls: %d\n" % len(outstanding_call))
        for count, call in enumerate(outstanding_call):
            out.write(b"Call %d\n" % (count + 1))
            out.write(b"\topcode: %d\n" % call.opcode)
            out.write(b"\tunique: %d\n" % call.unique)
            out.write(b"\tnodeid: %d\n" % call.nodeid)
            out.write(b"\tuid: %d\n" % call.uid)
            out.write(b"\tgid: %d\n" % call.gid)
            out.write(b"\tpid: %d\n" % call.pid)

        return 0


@debug_cmd(
    "start_recording",
    "Start an activity recording session and get its id",
)
class StartRecordingCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "--output-dir",
            help="The output dir to store the performance profile",
        )

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, _rel_path = cmd_util.require_checkout(args, os.getcwd())
        with instance.get_thrift_client() as client:
            result = client.debugStartRecordingActivity(
                bytes(checkout.path), args.output_dir.encode()
            )
            if result.unique:
                sys.stdout.buffer.write(str(result.unique).encode())
                return 0
        print(f"Fail to start recording at {args.output_dir}", file=sys.stderr)
        return 1


@debug_cmd(
    "stop_recording",
    "Stop the given activity recording session and get the output file",
)
class StopRecordingCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "--unique",
            type=int,
            help="The id of the recording to stop",
        )

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, _rel_path = cmd_util.require_checkout(args, os.getcwd())
        output_path: Optional[bytes] = None
        with instance.get_thrift_client() as client:
            result = client.debugStopRecordingActivity(
                bytes(checkout.path), args.unique
            )
            output_path = result.path
        if output_path is None:
            print(f"Fail to stop recording: {args.unique}", file=sys.stderr)
            return 1
        sys.stdout.buffer.write(output_path)
        return 0


@debug_cmd(
    "list_recordings",
    "List active activity recording sessions",
)
class ListRecordingsCmd(Subcmd):
    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, _rel_path = cmd_util.require_checkout(args, os.getcwd())
        with instance.get_thrift_client() as client:
            result = client.debugListActivityRecordings(bytes(checkout.path))
            if not result.recordings:
                print("There is no active activity recording sessions.")
            else:
                for recording in result.recordings:
                    path = recording.path
                    print(
                        f"ID: {recording.unique} Output file: {'' if path is None else path.decode()}"
                    )
        return 0


def _print_inode_info(inode_info: TreeInodeDebugInfo, out: IO[bytes]) -> None:
    out.write(inode_info.path + b"\n")
    out.write(b"  Inode number:  %d\n" % inode_info.inodeNumber)
    out.write(b"  Ref count:     %d\n" % inode_info.refcount)
    out.write(b"  Materialized?: %s\n" % str(inode_info.materialized).encode())
    out.write(b"  Object ID:     %s\n" % object_id_str(inode_info.treeHash).encode())
    out.write(
        b"\nEntries have the following columns: INODE_NUM FILE_TYPE PERMISSIONS_OCTAL LOADED? [OBJECT_ID] PATH\n"
    )
    out.write(b"  Entries (%d total):\n" % len(inode_info.entries))

    max_object_id_len = max(
        (len(object_id_str(entry.hash)) for entry in inode_info.entries), default=0
    )

    for entry in inode_info.entries:
        if entry.loaded:
            loaded_flag = "L"
        else:
            loaded_flag = "-"

        # Please update the column description string above if you change the format
        file_type_str, perms = _parse_mode(entry.mode)
        line = "    {:9} {} {:4o} {} {:<{}} {}\n".format(
            entry.inodeNumber,
            file_type_str,
            perms,
            loaded_flag,
            object_id_str(entry.hash),
            max_object_id_len,
            escape_path(entry.name),
        )
        out.write(line.encode())


@debug_cmd("getpath", "Get the EdenFS path that corresponds to an inode number")
class GetPathCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "path",
            nargs=argparse.OPTIONAL,
            help="The path to an EdenFS mount point. Uses `pwd` by default.",
        )
        parser.add_argument(
            "number",
            type=int,
            help="Display information for the specified inode number.",
        )

    def run(self, args: argparse.Namespace) -> int:
        path = args.path or os.getcwd()
        instance, checkout, _rel_path = cmd_util.require_checkout(args, path)

        with instance.get_thrift_client() as client:
            inodePathInfo = client.debugGetInodePath(bytes(checkout.path), args.number)

        state = "loaded" if inodePathInfo.loaded else "unloaded"
        resolved_path = (
            checkout.path.joinpath(os.fsdecode(inodePathInfo.path))
            if inodePathInfo.linked
            else "[unlinked]"
        )
        print(f"{state} {resolved_path}")
        return 0


@debug_cmd("unload", "Unload unused inodes")
class UnloadInodesCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "path",
            help="The path to the EdenFS mount point.  If a subdirectory inside "
            "a mount point is specified, only inodes under the "
            "specified subdirectory will be unloaded.",
        )
        parser.add_argument(
            "age",
            type=float,
            nargs=argparse.OPTIONAL,
            default=0,
            help="Minimum age of the inodes to be unloaded in seconds",
        )

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, rel_path = cmd_util.require_checkout(args, args.path)

        with instance.get_thrift_client() as client:
            # set the age in nanoSeconds
            seconds = int(args.age)
            nanoSeconds = int((args.age - seconds) * 10**9)
            age = TimeSpec(seconds=seconds, nanoSeconds=nanoSeconds)
            count = client.unloadInodeForPath(
                bytes(checkout.path), bytes(rel_path), age
            )

            unload_path = checkout.path.joinpath(rel_path)
            print(f"Unloaded {count} inodes under {unload_path}")

        return 0


@debug_cmd("flush_cache", "Flush kernel cache for inode")
class FlushCacheCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "path", help="Path to a directory/file inside an EdenFS mount."
        )

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, rel_path = cmd_util.require_checkout(args, args.path)

        with instance.get_thrift_client() as client:
            client.invalidateKernelInodeCache(bytes(checkout.path), bytes(rel_path))

        return 0


@debug_cmd("log", "Display/Gather the EdenFS log file. Defaults to Display mode.")
class LogCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        group = parser.add_mutually_exclusive_group()
        group.add_argument(
            "--upload",
            action="store_true",
            help=(
                "Gather logs from eden and uploads them externally. "
                "This uses the upload tool specified by the rage.reporter config value"
            ),
        )
        group.add_argument(
            "--stdout",
            action="store_true",
            help="Print the logs to stdout: ignore reporter.",
        )
        parser.add_argument(
            "--full",
            action="store_true",
            help="Gather the full logs from eden. Works with the upload and stdout options",
        )
        parser.add_argument(
            "--size",
            type=int,
            default=1000000,
            help=(
                "The amount of the logs we should gather in bytes. "
                "Size is ignored if --full is set. Defaults to 1M. Works with --upload and --stdout"
            ),
        )
        parser.add_argument(
            "--tail",
            action="store_true",
            help="Tail the end of the log file",
        )
        parser.add_argument(
            "--path",
            action="store_true",
            help="Print the location of the EdenFS log file",
        )

    def upload_logs(
        self, args: argparse.Namespace, instance: EdenInstance, eden_log_path: Path
    ) -> int:
        rage_processor = rage_mod.get_rage_reporter(instance)

        # pyre-fixme[24]: Generic type `subprocess.Popen` expects 1 type parameter.
        proc: Optional[subprocess.Popen] = None
        if rage_processor and not args.stdout:
            proc = subprocess.Popen(shlex.split(rage_processor), stdin=subprocess.PIPE)
            sink = rage_mod.IOWithRedaction(cast(IO[bytes], proc.stdin))
        else:
            proc = None
            sink = rage_mod.IOWithRedaction(sys.stdout.buffer)

        limit = None if args.full else args.size
        rage_mod.print_log_file(eden_log_path, sink, tail_limit=limit)
        if proc:
            sink.wrapped.close()
            proc.wait()
        return 0

    def run(self, args: argparse.Namespace) -> int:
        instance = cmd_util.get_eden_instance(args)

        eden_log_path = instance.get_log_path()
        if not eden_log_path.exists():
            print(f"No log file found at {eden_log_path}", file=sys.stderr)
            return 1

        if args.path:
            print(eden_log_path, file=sys.stdout)
            return 0

        if args.stdout or args.upload:
            return self.upload_logs(args, instance, eden_log_path)
        elif args.tail:
            if sys.platform == "win32":
                cmd = [
                    "powershell.exe",
                    "cat",
                    "-tail",
                    "50",
                    "-wait",
                    str(eden_log_path),
                ]
                subprocess.run(cmd)
            else:
                cmd = ["tail", "-f", str(eden_log_path)]
                os.execvp(cmd[0], cmd)
                raise Exception("we should never reach here")
        else:
            # Display eden's log with the system pager if possible.
            pager_env = os.getenv("PAGER")
            if pager_env:
                pager_cmd = shlex.split(pager_env)
            else:
                pager_cmd = ["less", "+G"]
            pager_cmd.append(str(eden_log_path))

            os.execvp(pager_cmd[0], pager_cmd)
            raise Exception("we should never reach here")


@debug_cmd("logging", "Display or modify logging configuration for the edenfs daemon")
class LoggingCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "-a",
            "--all",
            action="store_true",
            help="Show the configuration of all logging categories, even ones "
            "with default configuration settings",
        )
        parser.add_argument(
            "--reset",
            action="store_true",
            help="Fully reset the logging config to the specified settings rather "
            "than updating the current configuration with the new settings.  "
            "(Beware that you need to specify log handlers unless you want them "
            "all to be deleted.)",
        )
        parser.add_argument(
            "config",
            type=str,
            nargs=argparse.OPTIONAL,
            help="A log configuration string to use to modify the log settings.  See "
            "folly/logging/docs/Config.md (https://git.io/fNZhr)"
            " for syntax documentation.  The most basic syntax is CATEGORY=LEVEL.",
        )

    def run(self, args: argparse.Namespace) -> int:
        instance = cmd_util.get_eden_instance(args)

        if args.reset and args.config is None:
            # The configuration to use if the caller specifies --reset with no
            # explicit config argument.
            args.config = (
                "WARN:default,eden=DBG2; default=stream:stream=stderr,async=true"
            )

        with instance.get_thrift_client() as client:
            if args.config is not None:
                if args.reset:
                    print(f"Resetting logging configuration to {args.config!r}")
                    client.setOption("logging_full", args.config)
                else:
                    print(f"Updating logging configuration with {args.config!r}")
                    client.setOption("logging", args.config)
                print("Updated configuration.  New config settings:")
            else:
                print("Current logging configuration:")

            if args.all:
                config_str = client.getOption("logging_full")
            else:
                config_str = client.getOption("logging")
            self.print_config(config_str)

        return 0

    def print_config(self, config_str: str) -> None:
        config = json.loads(config_str)

        handler_fmt = "  {:12} {:12} {}"
        separator = "  " + ("-" * 76)

        print("=== Log Handlers ===")
        if not config["handlers"]:
            print("  Warning: no log handlers configured!")
        else:
            print(handler_fmt.format("Name", "Type", "Options"))
            print(separator)
            for name, handler in sorted(config["handlers"].items()):
                options_str = ", ".join(
                    sorted("{}={}".format(k, v) for k, v in handler["options"].items())
                )
                print(handler_fmt.format(name, handler["type"], options_str))

        print("\n=== Log Categories ===")
        category_fmt = "  {:50} {:12} {}"
        print(category_fmt.format("Name", "Level", "Handlers"))
        print(separator)
        for name, category in sorted(config["categories"].items()):
            # For categories that do not inherit their parent's level (unusual)
            # show the level with a trailing '!'
            # Don't do this for the root category, though--it never inherits it's
            # parent's level since it has no parent.
            level_str = category["level"]
            if not category["inherit"] and name != "":
                level_str = level_str + "!"

            # Print the root category name as '.' instead of the empty string just
            # to help make it clear that there is a category name here.
            # (The logging config parsing code accepts '.' as the root category
            # name too.)
            if name == "":
                name = "."

            handlers_str = ", ".join(category["handlers"])
            print(category_fmt.format(name, level_str, handlers_str))


@debug_cmd("journal_set_memory_limit", "Sets the journal memory limit")
class DebugJournalSetMemoryLimitCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "limit",
            type=int,
            help="The amount of memory (in bytes) that the journal can keep.",
        )
        parser.add_argument(
            "path",
            nargs=argparse.OPTIONAL,
            help="The path to an EdenFS mount point. Uses `pwd` by default.",
        )

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, _rel_path = cmd_util.require_checkout(args, args.path)

        with instance.get_thrift_client() as client:
            try:
                client.setJournalMemoryLimit(bytes(checkout.path), args.limit)
            except EdenError as err:
                print(err, file=sys.stderr)
                return 1
            return 0


@debug_cmd("journal_get_memory_limit", "Gets the journal memory limit")
class DebugJournalGetMemoryLimitCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "path",
            nargs=argparse.OPTIONAL,
            help="The path to an EdenFS mount point. Uses `pwd` by default.",
        )

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, _rel_path = cmd_util.require_checkout(args, args.path)

        with instance.get_thrift_client() as client:
            try:
                mem = client.getJournalMemoryLimit(bytes(checkout.path))
            except EdenError as err:
                print(err, file=sys.stderr)
                return 1
            print("Journal memory limit is " + stats_print.format_size(mem))
            return 0


@debug_cmd(
    "flush_journal",
    "Flushes the journal, and causes any subscribers to get a truncated result",
)
class DebugFlushJournalCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "path",
            nargs=argparse.OPTIONAL,
            help="The path to an EdenFS mount point. Uses `pwd` by default.",
        )

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, _rel_path = cmd_util.require_checkout(args, args.path)

        with instance.get_thrift_client() as client:
            try:
                client.flushJournal(bytes(checkout.path))
            except EdenError as err:
                print(err, file=sys.stderr)
                return 1
            return 0


@debug_cmd("journal", "Prints the most recent entries from the journal")
class DebugJournalCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "-n",
            "--limit",
            type=int,
            default=1000,
            help="The number of journal entries to print.",
        )
        parser.add_argument(
            "-e",
            "--pattern",
            type=str,
            help="Show only deltas for paths matching this pattern. "
            "Specify '^((?!^\\.hg/).)*$' to exclude the .hg/ directory.",
        )
        parser.add_argument(
            "-f",
            "--follow",
            action="store_true",
            default=False,
            help="Output appended data as the journal grows.",
        )
        parser.add_argument(
            "-i",
            "--ignore-case",
            action="store_true",
            default=False,
            help="Ignore case in the pattern specified by --pattern.",
        )
        parser.add_argument(
            "path",
            nargs=argparse.OPTIONAL,
            help="The path to an EdenFS mount point. Uses `pwd` by default.",
        )

    def run(self, args: argparse.Namespace) -> int:
        pattern: Optional[Pattern[bytes]] = None
        if args.pattern:
            pattern_bytes = args.pattern.encode("utf-8")
            flags = re.IGNORECASE if args.ignore_case else 0
            pattern = re.compile(pattern_bytes, flags)

        instance, checkout, _ = cmd_util.require_checkout(args, args.path)
        mount = bytes(checkout.path)

        # pyre-fixme[53]: Captured variable `instance` is not annotated.
        # pyre-fixme[3]: Return type must be annotated.
        # pyre-fixme[2]: Parameter must be annotated.
        def refresh(params):
            with instance.get_thrift_client() as client:
                journal = client.debugGetRawJournal(params)

            deltas = journal.allDeltas
            if len(deltas) == 0:
                seq_num = params.fromSequenceNumber
            else:
                seq_num = deltas[0].fromPosition.sequenceNumber + 1
                _print_raw_journal_deltas(reversed(deltas), pattern)

            return seq_num

        try:
            params = DebugGetRawJournalParams(
                mountPoint=mount, fromSequenceNumber=1, limit=args.limit
            )
            seq_num = refresh(params)
            while args.follow:
                REFRESH_SEC = 2
                time.sleep(REFRESH_SEC)
                params = DebugGetRawJournalParams(
                    mountPoint=mount, fromSequenceNumber=seq_num
                )
                seq_num = refresh(params)
        except EdenError as err:
            print(err, file=sys.stderr)
            return 1
        except KeyboardInterrupt:
            if args.follow:
                pass
            else:
                raise

        return 0


def _print_raw_journal_deltas(
    deltas: Iterator[DebugJournalDelta], pattern: Optional[Pattern[bytes]]
) -> None:
    matcher: Callable[[bytes], bool] = (
        (lambda x: True) if pattern is None else cast(Any, pattern.match)
    )

    labels = {
        (False, False): "_",
        (False, True): "A",
        (True, False): "R",
        (True, True): "M",
    }

    for delta in deltas:
        entries: List[str] = []

        for path, info in delta.changedPaths.items():
            if not matcher(path):
                continue

            label = labels[(info.existedBefore, info.existedAfter)]
            entries.append(f"{label} {os.fsdecode(path)}")

        for path in delta.uncleanPaths:
            entries.append(f"X {os.fsdecode(path)}")

        # Only print journal entries if they changed paths that matched the matcher
        # or if they change the current working directory commit.
        if entries or delta.fromPosition.snapshotHash != delta.toPosition.snapshotHash:
            _print_journal_entry(delta, entries)


def _print_journal_entry(delta: DebugJournalDelta, entries: List[str]) -> None:
    if delta.fromPosition.snapshotHash != delta.toPosition.snapshotHash:
        from_commit = hash_str(delta.fromPosition.snapshotHash)
        to_commit = hash_str(delta.toPosition.snapshotHash)
        commit_ids = f"{from_commit} -> {to_commit}"
    else:
        commit_ids = hash_str(delta.toPosition.snapshotHash)

    if delta.fromPosition.sequenceNumber != delta.toPosition.sequenceNumber:
        print(
            f"MERGE {delta.fromPosition.sequenceNumber}-"
            f"{delta.toPosition.sequenceNumber} {commit_ids}"
        )
    else:
        print(f"DELTA {delta.fromPosition.sequenceNumber} {commit_ids}")

    if entries:
        entries.sort()
        print("  " + "\n  ".join(entries))


@debug_cmd("thrift", "Invoke a thrift function")
class DebugThriftCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "-l",
            "--list",
            action="store_true",
            help="List the available thrift functions.",
        )
        parser.add_argument(
            "--eval-all-args",
            action="store_true",
            help="Always pass all arguments through eval(), even for plain strings.",
        )
        parser.add_argument(
            "--json", action="store_true", help="Attempt to encode the result as JSON."
        )
        parser.add_argument(
            "function_name",
            nargs=argparse.OPTIONAL,
            help="The thrift function to call.",
        )
        parser.add_argument(
            "args",
            nargs=argparse.ZERO_OR_MORE,
            help="The arguments to the thrift function.",
        )

    def run(self, args: argparse.Namespace) -> int:
        if args.list:
            self._list_functions()
            return 0

        if not args.function_name:
            print("Error: no function name specified", file=sys.stderr)
            print(
                "Use the --list argument to see a list of available functions, or "
                "specify a function name",
                file=sys.stderr,
            )
            return 1

        # Look up the function information
        if not hasattr(ModernEdenService.Sync, args.function_name):
            print(f"Error: unknown function {args.function_name!r}", file=sys.stderr)
            print(
                'Run "eden debug thrift --list" to see a list of available functions',
                file=sys.stderr,
            )
            return 1
        fn = getattr(ModernEdenService.Sync, args.function_name)
        fn_sig = inspect.signature(fn)
        fn_params = [
            p
            for p in fn_sig.parameters.values()
            if p.name not in ("self", "rpc_options")
        ]

        if len(args.args) != len(fn_params):
            print(
                f"Error: {args.function_name} requires {len(fn_params)} "
                f"arguments, but {len(args.args)} were supplied>",
                file=sys.stderr,
            )
            return 1

        python_args = self._eval_args(
            args.args, fn_params, eval_strings=args.eval_all_args
        )

        instance = cmd_util.get_eden_instance(args)
        with instance.get_thrift_client() as client:
            fn = getattr(client, args.function_name)
            result = fn(**python_args)
            if args.json:
                json_result = self._thrift_result_to_json(result)
                json.dump(
                    json_result,
                    sys.stdout,
                    sort_keys=True,
                    indent=2,
                )
                sys.stdout.write("\n")
            else:
                print(result)

        return 0

    @staticmethod
    def _thrift_result_to_json(result: Any) -> Any:
        """Convert a thrift result to a JSON-serializable value."""
        if result is None:
            return None
        elif isinstance(result, ThriftStruct):
            return json.loads(thrift_serialize(result, protocol=Protocol.JSON))
        elif isinstance(result, (list, tuple)):
            # pyrefly: ignore [missing-attribute]
            return [DebugThriftCmd._thrift_result_to_json(item) for item in result]
        elif isinstance(result, collections.abc.Mapping):
            return {
                # pyrefly: ignore [missing-attribute]
                str(k): DebugThriftCmd._thrift_result_to_json(v)
                for k, v in result.items()
            }
        elif isinstance(result, bytes):
            return result.decode("utf-8", errors="replace")
        else:
            return result

    def _eval_args(
        self,
        args: List[str],
        fn_params: List[inspect.Parameter],
        eval_strings: bool,
    ) -> Dict[str, Any]:
        code_globals = {
            key: getattr(eden_thrift_types, key) for key in dir(eden_thrift_types)
        }
        parsed_args = {}
        for arg, param in zip(args, fn_params):
            # If the argument is a string type, don't pass it through eval.
            # This is purely to make it easier for humans to input strings.
            if not eval_strings and param.annotation in (str, bytes):
                parsed_arg = arg
            else:
                code = compile(arg, "<command_line>", "eval", 0, True)
                parsed_arg = eval(code, code_globals.copy())
            parsed_args[param.name] = parsed_arg

        return parsed_args

    def _list_functions(self) -> None:
        for name in sorted(dir(ModernEdenService.Sync)):
            if name.startswith("_"):
                continue
            method = getattr(ModernEdenService.Sync, name, None)
            if method is None or not callable(method):
                continue
            try:
                sig = inspect.signature(method)
            except (ValueError, TypeError):
                continue
            params = [
                p
                for p in sig.parameters.values()
                if p.name not in ("self", "rpc_options")
            ]
            param_strs = []
            for p in params:
                ann = p.annotation
                if ann is inspect.Parameter.empty:
                    param_strs.append(p.name)
                elif hasattr(ann, "__name__"):
                    param_strs.append(f"{p.name}: {ann.__name__}")
                else:
                    param_strs.append(f"{p.name}: {ann}")
            print(f"  {name}({', '.join(param_strs)})")


@debug_cmd("drop-fetch-requests", "Drop all pending source control object fetches")
class DropRequestsCmd(Subcmd):
    def run(self, args: argparse.Namespace) -> int:
        instance = cmd_util.get_eden_instance(args)
        with instance.get_thrift_client() as client:
            num_dropped = client.debugDropAllPendingRequests()
            print(f"Dropped {num_dropped} source control fetch requests")
            return 0


@debug_cmd(
    "gc-inodes",
    "Invalidate not recently used files and directories (non-materialized inodes)",
)
class GCInodesCmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "--mount", help="The EdenFS mount point path.", default=None
        )
        parser.add_argument(
            "--path",
            help="Relative path in the repo to recursively invalidate",
            default="",
        )
        parser.add_argument(
            "--age",
            help="Minimum age of the inodes to be deleted in seconds",
            default=0,
        )
        parser.add_argument(
            "--background",
            action="store_true",
            help="Run invalidation in the background",
        )

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, _rel_path = cmd_util.require_checkout(args, args.mount)
        # non-zero age is only supported on Windows
        if sys.platform == "win32":
            # On Windows, the atime is updated only once an hour,
            # so values below 1h may over-invalidate. This is also the
            # value used in `eden doctor`
            seconds = 3600
        else:
            seconds = 0
        if int(args.age) > 0:
            seconds = int(args.age)
        with instance.get_thrift_client() as client:
            try:
                result = client.debugInvalidateNonMaterialized(
                    DebugInvalidateRequest(
                        mount=MountId(mountPoint=os.fsencode(checkout.path)),
                        path=os.fsencode(args.path),
                        background=args.background,
                        age=TimeSpec(seconds=seconds),
                    )
                )
                if sys.platform == "darwin":
                    print(
                        f"Invalidated {result.numInvalidated} tree inodes under {checkout.path}/{args.path}"
                    )
                else:
                    print(
                        f"Invalidated {result.numInvalidated} inodes under {checkout.path}/{args.path}"
                    )
                return 0
            except EdenError as err:
                print(err, file=sys.stderr)
                return 1


@debug_cmd(
    "getAttributesFromFilesV2",
    "Get file attributes from EdenFS using the getAttributesFromFilesV2",
)
class GetAttributesFromFilesV2Cmd(Subcmd):
    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "mount",
            help="The EdenFS mount point path.",
        )
        parser.add_argument(
            "paths",
            nargs="+",
            help="File paths to get attributes for (relative to mount point)",
        )

        # Attribute selection options
        attr_group = parser.add_argument_group("attribute selection")
        attr_group.add_argument(
            "--all-attributes",
            action="store_true",
            help="Show all available attributes",
        )
        attr_group.add_argument(
            "--sha1-hash",
            action="store_true",
            help="Include SHA1 hash attribute",
        )
        attr_group.add_argument(
            "--blake3-hash",
            action="store_true",
            help="Include BLAKE3 hash attribute",
        )
        attr_group.add_argument(
            "--file-size",
            action="store_true",
            help="Include file size attribute",
        )
        attr_group.add_argument(
            "--source-control-type",
            action="store_true",
            help="Include source control type attribute",
        )
        attr_group.add_argument(
            "--object-id",
            action="store_true",
            help="Include object ID attribute",
        )
        attr_group.add_argument(
            "--digest-size",
            action="store_true",
            help="Include digest size attribute",
        )
        attr_group.add_argument(
            "--digest-hash",
            action="store_true",
            help="Include digest hash attribute",
        )
        attr_group.add_argument(
            "--mtime",
            action="store_true",
            help="Include modification time attribute",
        )
        attr_group.add_argument(
            "--mode",
            action="store_true",
            help="Include file mode attribute",
        )
        attr_group.add_argument(
            "--under-acl",
            action="store_true",
            default=False,
            help="Return whether any ACL applies to this path",
        )
        attr_group.add_argument(
            "--acls",
            action="store_true",
            default=False,
            help="Return rich ACL metadata for this path",
        )

        # Scope options - mutually exclusive
        scope_group = parser.add_argument_group(
            "scope options - by default it shows both files and trees"
        )
        scope_mutex = scope_group.add_mutually_exclusive_group()
        scope_mutex.add_argument(
            "--files-only",
            action="store_true",
            help="Only return attributes for files (not directories)",
        )
        scope_mutex.add_argument(
            "--trees-only",
            action="store_true",
            help="Only return attributes for directories (not files)",
        )

        # Sync options
        parser.add_argument(
            "--sync-timeout",
            type=int,
            help="Timeout in seconds for working copy synchronization. "
            "Use 0 to disable synchronization. "
            "If not specified, EdenFS will use its default timeout.",
        )

    def _source_control_type_to_string(self, scm_type: int) -> str:
        """Convert SourceControlType enum value to string representation."""
        type_mapping = {
            0: "TREE",
            1: "REGULAR_FILE",
            2: "EXECUTABLE_FILE",
            3: "SYMLINK",
            4: "UNKNOWN",
        }
        return type_mapping.get(scm_type, f"UNKNOWN({scm_type})")

    def _print_object_id(self, object_id: Optional[ObjectIdOrError]) -> None:
        """Print object ID attribute."""
        if object_id is None:
            print("  Object ID:             None")
            return
        obj_type = object_id.type
        if obj_type is ObjectIdOrError.Type.objectId:
            print(f"  Object ID:             {object_id_str(object_id.objectId)}")
        elif obj_type is ObjectIdOrError.Type.error:
            print(f"  Object ID:             {object_id.error.message}")
        else:
            print("  Object ID:             Empty")

    def _print_file_size(self, size: Optional[SizeOrError]) -> None:
        """Print file size attribute."""
        if size is None:
            print("  File Size:             None")
            return
        size_type = size.type
        if size_type is SizeOrError.Type.size:
            print(f"  File Size:             {stats_print.format_size(size.size)}")
        elif size_type is SizeOrError.Type.error:
            print(f"  File Size:             {size.error.message}")
        else:
            print("  File Size:             Empty")

    def _print_file_mode(self, mode: Optional[ModeOrError]) -> None:
        """Print file mode attribute."""
        if mode is None:
            print("  File Mode:             None")
            return
        mode_type = mode.type
        if mode_type is ModeOrError.Type.mode:
            print(f"  File Mode:             {mode.mode:04o}")
        elif mode_type is ModeOrError.Type.error:
            print(f"  File Mode:             {mode.error.message}")
        else:
            print("  File Mode:             Empty")

    def _print_source_control_type(
        self, scm_type: Optional[SourceControlTypeOrError]
    ) -> None:
        """Print source control type attribute."""
        if scm_type is None:
            print("  Source Control Type:   None")
            return
        scm_type_type = scm_type.type

        if scm_type_type is SourceControlTypeOrError.Type.sourceControlType:
            scm_type_str = self._source_control_type_to_string(
                scm_type.sourceControlType
            )
            print(f"  Source Control Type:   {scm_type_str}")
        elif scm_type_type is SourceControlTypeOrError.Type.error:
            print(f"  Source Control Type:   {scm_type.error.message}")
        else:
            print("  Source Control Type:   Empty")

    def _print_sha1_hash(self, sha1: Optional[Sha1OrError]) -> None:
        """Print SHA1 hash attribute."""
        if sha1 is None:
            print("  SHA1 Hash:            None")
            return

        sha1_type = sha1.type
        if sha1_type is Sha1OrError.Type.sha1:
            print(f"  SHA1 Hash:            {hash_str(sha1.sha1)}")
        elif sha1_type is Sha1OrError.Type.error:
            print(f"  SHA1 Hash:            {sha1.error.message}")
        else:
            print("  SHA1 Hash:            Empty")

    def _print_blake3_hash(self, blake3: Optional[Blake3OrError]) -> None:
        """Print BLAKE3 hash attribute."""
        if blake3 is None:
            print("  BLAKE3 Hash:          None")
            return

        blake3_type = blake3.type
        if blake3_type is Blake3OrError.Type.blake3:
            print(f"  BLAKE3 Hash:          {hash_str(blake3.blake3)}")
        elif blake3_type is Blake3OrError.Type.error:
            print(f"  BLAKE3 Hash:          {blake3.error.message}")
        else:
            print("  BLAKE3 Hash:          Empty")

    def _print_digest_size(self, digest_size: Optional[DigestSizeOrError]) -> None:
        """Print digest size attribute."""
        if digest_size is None:
            print("  Digest Size:          None")
            return

        digest_size_type = digest_size.type
        if digest_size_type is DigestSizeOrError.Type.digestSize:
            print(
                f"  Digest Size:          {stats_print.format_size(digest_size.digestSize)}"
            )
        elif digest_size_type is DigestSizeOrError.Type.error:
            print(f"  Digest Size:          {digest_size.error.message}")
        else:
            print("  Digest Size:          Empty")

    def _print_digest_hash(self, digest_hash: Optional[DigestHashOrError]) -> None:
        """Print digest hash attribute."""
        if digest_hash is None:
            print("  Digest Hash:          None")
            return

        digest_hash_type = digest_hash.type
        if digest_hash_type is DigestHashOrError.Type.digestHash:
            print(f"  Digest Hash:          {hash_str(digest_hash.digestHash)}")
        elif digest_hash_type is DigestHashOrError.Type.error:
            print(f"  Digest Hash:          {digest_hash.error.message}")
        else:
            print("  Digest Hash:          Empty")

    def _print_mtime(self, mtime: Optional[MtimeOrError]) -> None:
        """Print modification time attribute."""
        if mtime is None:
            print("  Modification Time:    None")
            return

        mtime_type = mtime.type
        if mtime_type is MtimeOrError.Type.mtime:
            mtime_val = mtime.mtime
            timestamp = mtime_val.seconds + mtime_val.nanoSeconds / 1e9
            datetime_str = datetime.datetime.fromtimestamp(timestamp).strftime(
                "%Y-%m-%d %H:%M:%S"
            )
            print(f"  Modification Time:    {datetime_str}")
        elif mtime_type is MtimeOrError.Type.error:
            print(f"  Modification Time:    {mtime.error.message}")
        else:
            print("  Modification Time:    Empty")

    def _print_under_acl(self, under_acl: Optional[UnderAclOrError]) -> None:
        """Print under_acl attribute."""
        if under_acl is None:
            print("  Under ACL:            None")
            return

        under_acl_type = under_acl.type
        if under_acl_type is UnderAclOrError.Type.underAcl:
            print(f"  Under ACL:            {under_acl.underAcl}")
        elif under_acl_type is UnderAclOrError.Type.error:
            print(f"  Under ACL:            {under_acl.error.message}")
        else:
            print("  Under ACL:            Empty")

    def _print_acl_info(self, acl_info: Optional[AclInfoOrError]) -> None:
        """Print ACL info attribute."""
        if acl_info is None:
            print("  ACL Info:             None")
            return

        acl_info_type = acl_info.type
        if acl_info_type is AclInfoOrError.Type.error:
            print(f"  ACL Info:             {acl_info.error.message}")
        elif acl_info_type is AclInfoOrError.Type.aclInfo:
            info = acl_info.aclInfo
            print("  ACL Info:")
            print(f"    Under ACL:          {info.underAcl}")
            print("    ACL Entries:")
            for entry in info.acls:
                request = entry.requestAcl if entry.requestAcl else "N/A"
                print(
                    f"      - Root: {entry.restrictionRoot}, Region: {entry.repoRegionAcl}, Request: {request}"
                )
        else:
            print("  ACL Info:             Empty")

    def _print_file_attributes(
        self, attr_data: FileAttributeDataV2, requested_attributes: int
    ) -> None:
        """Print requested file attributes from attr_data."""
        if requested_attributes & FileAttributes.SHA1_HASH:
            self._print_sha1_hash(attr_data.sha1)
        if requested_attributes & FileAttributes.BLAKE3_HASH:
            self._print_blake3_hash(attr_data.blake3)
        if requested_attributes & FileAttributes.OBJECT_ID:
            self._print_object_id(attr_data.objectId)
        if requested_attributes & FileAttributes.FILE_SIZE:
            self._print_file_size(attr_data.size)
        if requested_attributes & FileAttributes.MODE:
            self._print_file_mode(attr_data.mode)
        if requested_attributes & FileAttributes.SOURCE_CONTROL_TYPE:
            self._print_source_control_type(attr_data.sourceControlType)
        if requested_attributes & FileAttributes.DIGEST_SIZE:
            self._print_digest_size(attr_data.digestSize)
        if requested_attributes & FileAttributes.DIGEST_HASH:
            self._print_digest_hash(attr_data.digestHash)
        if requested_attributes & FileAttributes.MTIME:
            self._print_mtime(attr_data.mtime)
        if requested_attributes & FileAttributes.UNDER_ACL:
            self._print_under_acl(attr_data.underAcl)
        if requested_attributes & FileAttributes.ACLs:
            self._print_acl_info(attr_data.aclInfo)

    def _print_path_result(
        self,
        path: str,
        attr_result: FileAttributeDataOrErrorV2,
        requested_attributes: int,
    ) -> None:
        """Print results for a single path."""
        print(f"\nPath: {path}")
        print("=" * (len(path) + 6))

        attr_result_type = attr_result.type
        if attr_result_type is FileAttributeDataOrErrorV2.Type.fileAttributeData:
            attr_data = attr_result.fileAttributeData
            self._print_file_attributes(attr_data, requested_attributes)
        elif attr_result_type is FileAttributeDataOrErrorV2.Type.error:
            error = attr_result.error
            print(f"  ERROR: {error.message}")
        else:
            print("  Empty attribute result")

    def _get_requested_attributes(self, args: argparse.Namespace) -> int:
        """Build the requested attributes bitmask based on command line arguments."""
        if args.all_attributes:
            # Request all available attributes
            return (
                FileAttributes.SHA1_HASH
                | FileAttributes.BLAKE3_HASH
                | FileAttributes.OBJECT_ID
                | FileAttributes.FILE_SIZE
                | FileAttributes.MODE
                | FileAttributes.SOURCE_CONTROL_TYPE
                | FileAttributes.DIGEST_SIZE
                | FileAttributes.DIGEST_HASH
                | FileAttributes.MTIME
                | FileAttributes.UNDER_ACL
                | FileAttributes.ACLs
            )

        # Check if any specific attributes were requested
        requested_attrs = 0
        if args.sha1_hash:
            requested_attrs |= FileAttributes.SHA1_HASH
        if args.blake3_hash:
            requested_attrs |= FileAttributes.BLAKE3_HASH
        if args.object_id:
            requested_attrs |= FileAttributes.OBJECT_ID
        if args.file_size:
            requested_attrs |= FileAttributes.FILE_SIZE
        if args.mode:
            requested_attrs |= FileAttributes.MODE
        if args.source_control_type:
            requested_attrs |= FileAttributes.SOURCE_CONTROL_TYPE
        if args.digest_size:
            requested_attrs |= FileAttributes.DIGEST_SIZE
        if args.digest_hash:
            requested_attrs |= FileAttributes.DIGEST_HASH
        if args.mtime:
            requested_attrs |= FileAttributes.MTIME
        if args.under_acl:
            requested_attrs |= FileAttributes.UNDER_ACL
        if args.acls:
            requested_attrs |= FileAttributes.ACLs

        # If no attributes were explicitly requested, use defaults
        if requested_attrs == 0:
            requested_attrs = (
                FileAttributes.OBJECT_ID
                | FileAttributes.MODE
                | FileAttributes.FILE_SIZE
                | FileAttributes.SOURCE_CONTROL_TYPE
                | FileAttributes.MTIME
            )

        return requested_attrs

    def _get_scope(self, args: argparse.Namespace) -> Optional[AttributesRequestScope]:
        """Get the AttributesRequestScope based on command line arguments."""
        if args.files_only:
            return AttributesRequestScope.FILES
        elif args.trees_only:
            return AttributesRequestScope.TREES
        else:
            return None  # Default to TREES_AND_FILES (or no scope specified)

    def run(self, args: argparse.Namespace) -> int:
        instance, checkout, _ = cmd_util.require_checkout(args, args.mount)

        # Convert paths to bytes
        paths = [os.fsencode(path) for path in args.paths]

        # Get the requested attributes based on command line arguments
        requested_attributes = self._get_requested_attributes(args)

        # Get the scope based on command line arguments
        scope = self._get_scope(args)

        # Get the sync behavior based on command line arguments
        sync_timeout = args.sync_timeout if args.sync_timeout is not None else None
        sync_behavior = SyncBehavior(syncTimeoutSeconds=sync_timeout)

        # Create the request params
        params = GetAttributesFromFilesParams(
            mountPoint=bytes(checkout.path),
            paths=paths,
            requestedAttributes=requested_attributes,
            sync=sync_behavior,
            scope=scope,
        )

        try:
            with instance.get_thrift_client() as client:
                result = client.getAttributesFromFilesV2(params)
                for i, path in enumerate(args.paths):
                    attr_result = result.res[i]
                    self._print_path_result(path, attr_result, requested_attributes)

            return 0
        except EdenError as err:
            print(f"EdenFS error: {err.message}", file=sys.stderr)
            return 1


@subcmd_mod.subcmd("debug", "Internal commands for examining EdenFS state")
class DebugCmd(Subcmd):
    # pyre-fixme[13]: Attribute `parser` is never initialized.
    parser: argparse.ArgumentParser

    def setup_parser(self, parser: argparse.ArgumentParser) -> None:
        # The "debug_posix" module contains other debug subcommands that are
        # supported on POSIX platforms (basically, not Windows).  Import this module
        # if we aren't running on Windows.  This will make sure it has registered all of
        # its subcommands in our debug_cmd.commands list.
        if sys.platform != "win32":
            from . import debug_posix  # noqa: F401
        else:
            from . import debug_windows  # noqa: F401

        subcmd_add_list: List[Type[Subcmd]] = []
        # Save the parser so we can use it to print help in run() if we are
        # called with no arguments.
        self.parser = parser
        self.add_subcommands(parser, debug_cmd.commands + subcmd_add_list)

    def run(self, args: argparse.Namespace) -> int:
        self.parser.print_help()
        return 0
