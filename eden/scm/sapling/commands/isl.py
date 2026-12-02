# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

import os
import os.path
import shutil
import sys
import tempfile
from typing import Dict, List, Optional, Tuple

import bindings
from bindings import webview

from .. import error
from ..i18n import _
from ..node import hex
from . import util
from .cmdtable import command

DEFAULT_PORT = 3011


@command(
    "web|isl",
    [
        (
            "p",
            "port",
            DEFAULT_PORT,
            _("port for Sapling Web"),
        ),
        ("", "json", False, _("output machine-readable JSON")),
        ("", "open", True, _("open Sapling Web in a local browser")),
        ("f", "foreground", False, _("keep the server process in the foreground")),
        (
            "",
            "kill",
            False,
            _("kill any running server process, but do not start a new server"),
        ),
        (
            "",
            "force",
            False,
            _("kill any running server process, then start a new server"),
        ),
        (
            "",
            "platform",
            "browser",
            _(
                "which environment ISL is being embedded in, used to support IDE integrations (ADVANCED)"
            ),
        ),
        (
            "",
            "app",
            None,
            _(
                "Use a native OS window or Chrome-like browser to open ISL in a standalone window. "
                + "Use --no-app to use a normal browser tab instead.",
            ),
        ),
        (
            "",
            "browser",
            "",
            _(
                "Path to a specific Chrome-like browser "
                + "to open ISL in as a standalone window (ADVANCED)"
            ),
        ),
        (
            "",
            "dev",
            False,
            _(
                "Spawn in dev mode on port 3000. ISL must have already been built from source. "
                + " See addons/isl/README.md for more information. (ADVANCED)"
            ),
        ),
        (
            "",
            "session",
            "",
            _(
                "Provide a specific ID for this ISL session used in analytics. (ADVANCED)"
            ),
        ),
        (
            "",
            "bind",
            "",
            _(
                "hostname or IP for the server to bind to, allowing access from "
                "other machines. Use 'all' to accept connections on all "
                "interfaces. Requires --cert and --key so the auth token is "
                "not sent in plain text. (default: localhost) (ADVANCED)"
            ),
        ),
        (
            "",
            "cert",
            "",
            _(
                "path to a TLS certificate file, to serve over HTTPS. "
                "Must be used together with --key. Required when --bind is "
                "specified. (ADVANCED)"
            ),
        ),
        (
            "",
            "key",
            "",
            _(
                "path to a TLS key file, to serve over HTTPS. "
                "Must be used together with --cert. Required when --bind is "
                "specified. (ADVANCED)"
            ),
        ),
        (
            "",
            "persist",
            False,
            _(
                "keep the server running after the last client disconnects, "
                "instead of shutting down when idle (ADVANCED)"
            ),
        ),
    ],
)
def isl_cmd(ui, repo, **opts):
    """launch Sapling Web GUI on localhost or a bound address

    Sapling Web is a collection of web-based tools including Interactive Smartlog,
    which is a GUI that facilitates source control operations such as creating,
    reordering, or rebasing commits.
    Running this command launches a web server that makes Sapling Web and
    Interactive Smartlog available in a local web browser.
    With ``--bind`` (plus ``--cert`` and ``--key``), the server serves HTTPS
    and can be reached from other machines.
    When possible, this command opens a separate OS window,
    either using a webview or a Chrome-like browser with --app.

    Examples:

    Launch Sapling Web locally on port 8081::

        $ @prog@ web --port 8081
        Listening on http://localhost:8081/?token=bbe168b7b4af1614dd5b9ddc48e7d30e&cwd=%2Fhome%2Falice%2Fsapling
        Server logs will be written to /dev/shm/tmp/isl-server-logrkrmxp/isl-server.log

    Serve other machines over HTTPS with ``--bind`` (requires ``--cert`` and ``--key``)::

        $ @prog@ web --port 8081 --bind all --cert cert.pem --key key.pem
        Listening on https://devbox1234.example.com:8081/?token=bbe168b7b4af1614dd5b9ddc48e7d30e&cwd=%2Fhome%2Falice%2Fsapling

    Using the ``--json`` option to get the current status of Sapling Web::

        $ @prog@ web --port 8081 --json | jq
        {
            "url": "http://localhost:8081/?token=bbe168b7b4af1614dd5b9ddc48e7d30e&cwd=%2Fhome%2Falice%2Fsapling",
            "port": 8081,
            "token": "bbe168b7b4af1614dd5b9ddc48e7d30e",
            "pid": 1521158,
            "wasServerReused": true,
            "logFileLocation": "/dev/shm/tmp/isl-server-logrkrmxp/isl-server.log",
            "cwd": "/home/alice/sapling"
        }

    Using the ``--kill`` option to shut down the server::

        $ @prog@ web --port 8081 --kill
        killed ISL server process 1521158
    """
    port = opts.get("port")
    open_isl = opts.get("open")
    json_output = opts.get("json")
    foreground = opts.get("foreground")
    kill = opts.get("kill")
    force = opts.get("force")
    platform = opts.get("platform")
    browser = opts.get("browser")
    app = opts.get("app")
    if app is None:
        app = "web" not in sys.argv
    dev = opts.get("dev")
    session = opts.get("session")
    bind = opts.get("bind")
    cert = opts.get("cert")
    key = opts.get("key")
    persist = opts.get("persist")
    if bool(cert) != bool(key):
        raise error.Abort(_("--cert and --key must be used together"))
    if bind and not (cert and key):
        raise error.Abort(
            _(
                "--bind requires --cert and --key, so the auth token is not "
                "sent in plain text to other hosts"
            )
        )

    force_no_app = ui.configbool("web", "force-no-app")

    isl_args, server_cwd = get_dev_isl_args_cwd(ui) if dev else get_isl_args_cwd(ui)
    nodepath, entrypoint = isl_args
    webview.open_isl(
        {
            "repoCwd": repo.root,
            "port": port,
            "noOpen": not open_isl,
            "json": json_output,
            "foreground": foreground,
            "force": force,
            "kill": kill,
            "platform": platform,
            "slcommand": util.hgcmd()[0],
            "slversion": util.version(),
            "serverCwd": server_cwd,
            "nodepath": nodepath,
            "entrypoint": entrypoint,
            "browser": None if browser == "" else browser,
            "noApp": force_no_app or not app,
            "dev": dev,
            "session": session,
            "bind": bind or None,
            "tlsCert": cert or None,
            "tlsKey": key or None,
            "persist": bool(persist),
            "chromelike_user_data_dir": repo.ui.config(
                "isl", "chromelike-user-data-dir"
            ),
        }
    )


def untar(tar_path, dest_dir) -> Dict[str, str]:
    """untar to the destination directory, return the tar metadata (dict)"""
    import tarfile

    os.makedirs(dest_dir, exist_ok=True)
    with tarfile.open(tar_path, "r", format=tarfile.PAX_FORMAT) as tar:
        # build-tar.py sets the "source_hash" but if it doesn't, use the file
        # size as an approx.
        source_hash = tar.pax_headers.get("source_hash") or str(
            os.stat(tar_path).st_size
        )
        existing_source_hash_path = os.path.join(dest_dir, ".source_hash")
        existing_source_hash = ""
        try:
            with open(existing_source_hash_path, "rb") as f:
                existing_source_hash = f.read().decode()
        except FileNotFoundError:
            pass
        # extract if changed
        if source_hash != existing_source_hash:
            # Delete the existing directory. Rename first for better
            # compatibility on Windows.
            if os.path.isdir(dest_dir):
                to_delete_dir = f"{dest_dir}.to-delete"
                shutil.rmtree(to_delete_dir, ignore_errors=True)
                try:
                    os.rename(dest_dir, to_delete_dir)
                except FileExistsError:
                    # If the "to_delete_dir" exists and failed to delete,
                    # pick a subdir inside it to move to.
                    # This usually happens on Windows.
                    randon_name = hex(os.urandom(5))
                    os.rename(dest_dir, os.path.join(to_delete_dir, randon_name))
                shutil.rmtree(to_delete_dir, ignore_errors=True)
                os.makedirs(dest_dir, exist_ok=True)
            if hasattr(tarfile, "data_filter"):
                tar.extractall(dest_dir, filter="data")
            else:
                tar.extractall(dest_dir)
            # write source_hash so we can skip extractall() next time
            with open(existing_source_hash_path, "wb") as f:
                f.write(source_hash.encode())
        return tar.pax_headers or {}


def resolve_path(candidates, which=shutil.which) -> Optional[str]:
    """resolve full path from candidates"""
    for path in candidates:
        if not os.path.isabs(path):
            path = which(path)
        if path and os.path.isfile(path):
            return path
    return None


def find_nodejs(ui) -> str:
    """find the path to nodejs, or raise if nothing found"""
    candidates = ui.configlist("web", "node-path") + ["node"]
    node_path = resolve_path(candidates)
    if node_path is None:
        raise error.Abort(_("cannot find nodejs to execute ISL"))
    return node_path


def get_isl_args_cwd(ui) -> Tuple[List[str], str]:
    # find "isl-dist.tar.xz"
    isl_dist_name = "isl-dist.tar.xz"
    candidates = ui.configlist("web", "isl-dist-path") + [
        os.path.join("..", "lib", isl_dist_name),
        isl_dist_name,
    ]
    exe_dir = os.path.dirname(os.path.realpath(sys.executable))
    isl_tar_path = resolve_path(
        candidates,
        lambda p: os.path.join(exe_dir, p),
    )
    if isl_tar_path is None:
        raise error.Abort(_("ISL is not available with this @prog@ install"))

    # extract "isl-dist.tar.xz"
    data_dir = bindings.dirs.data_local_dir() or tempfile.gettempdir()
    dest_dir = os.path.join(data_dir, "Sapling", "ISL")
    ui.note_err(_("extracting %s to %s\n") % (isl_tar_path, dest_dir))
    try:
        tar_metadata = untar(isl_tar_path, dest_dir)
    except Exception as e:
        raise error.Abort(_("cannot extract ISL: %s") % (e,))

    # the args are: node entry_point ...
    node_path = find_nodejs(ui)
    entry_point = tar_metadata.get("entry_point") or "isl-server/dist/run-proxy.js"
    return [node_path, entry_point], dest_dir


def get_dev_isl_args_cwd(ui) -> Tuple[List[str], str]:
    node_path = find_nodejs(ui)
    entry_point = "isl-server/dist/run-proxy.js"
    return [node_path, entry_point], os.path.normpath(
        os.path.join(os.path.dirname(sys.executable), "..", "addons")
    )
