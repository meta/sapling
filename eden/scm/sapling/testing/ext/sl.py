# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""sl extension for TestTmp

- register the "sl" command (and "hg" for backwards compat)
- sets HGRCPATH / SL_CONFIG_PATH
- sets test environ variables
- source tinit.sh
"""

import os
import subprocess
import sys
from functools import partial
from typing import BinaryIO

from ..sh import Env, Scope
from ..sh.bufio import BufIO
from ..sh.interp import interpcode
from ..sh.types import InterpResult
from ..t.runtime import TestTmp
from ..t.shext import shellenv, wrap, wrapexe
from .python import python


class _UiOutput:
    """Binary output wrapper for a ui object passed as rawsystem(out=...)."""

    def __init__(self, ui):
        self._ui = ui

    @property
    def closed(self) -> bool:
        return False

    def write(self, data) -> int:
        if isinstance(data, str):
            self._ui.write(data)
            return len(data)
        data = bytes(data)
        self._ui.writebytes(data)
        return len(data)

    def flush(self) -> None:
        self._ui.flush()

    def readable(self) -> bool:
        return False

    def writable(self) -> bool:
        return True

    def seekable(self) -> bool:
        return False

    def isatty(self) -> bool:
        return False

    def close(self) -> None:
        pass


def _wrap_system_output(out):
    if (
        out is not None
        and out.__class__.__module__ == "sapling.ui"
        and out.__class__.__name__ == "ui"
    ):
        # ui.system(..., subproc=True) passes the ui object itself as
        # rawsystem(out=...) so subprocess output is captured by the active
        # ui buffer. debugruntest's nested in-process commands need binary-ish
        # IO instead, so write through ui.writebytes() to keep that capture.
        return _UiOutput(out)
    return out


def testsetup(t: TestTmp):
    _checkenvironment()

    testdir = t.getenv("TESTDIR")
    runtestdir = _get_runtestdir(t)
    environ_before_test = os.environ.copy()
    source_root = os.path.dirname(testdir)

    # consider run-tests.py --watchman
    use_watchman = os.getenv("HGFSMONITOR_TESTS") == "1"

    # extra hgrc fixup via $RUNTESTDIR/features.py
    testfile = t.getenv("TESTFILE")
    featurespy = os.path.join(runtestdir, "features.py")

    inprocesshg = True
    modernconfigs = True
    if os.path.exists(testfile):
        with open(testfile, "rb") as f:
            content = f.read().decode("utf-8", errors="ignore")
        if "#inprocess-hg-incompatible" in content:
            inprocesshg = False
        if "#modern-config-incompatible" in content:
            modernconfigs = False

    hgrc = _get_hgrc(runtestdir, use_watchman, str(t.path), modernconfigs)

    hgrcpath = t.path / "config"
    hgrcpath.write_bytes(hgrc.encode())

    if os.path.exists(featurespy):
        with open(featurespy, "r") as f:
            globalenv = {}
            exec(f.read(), globalenv)
            setup = globalenv.get("setup")
            if setup:
                testname = os.path.basename(testfile)
                setup(testname, str(hgrcpath))

    # the 'f' utility in $RUNTESTDIR/f
    fpath = os.path.join(runtestdir, "f")
    if os.path.exists(fpath):
        fmain = None

        @t.command
        def f(args, stdout, stdin, fs, fpath=fpath) -> int:
            nonlocal fmain
            if fmain is None:
                fmain = _execpython(fpath)["main"]
            os.chdir(fs.cwd())
            try:
                fmain(args, stdout=stdout, stdin=stdin)
            except SystemExit as e:
                # pyre-fixme[6]: For 1st argument expected `Union[array[typing.Any],
                #  SupportsTrunc, bytearray, bytes, _CData, memoryview, mmap,
                #  PickleBuffer, str, SupportsInt, SupportsIndex]` but got `Union[None,
                #  int, str]`.
                return int(e.code)
            else:
                return 0

    # extra pattern substitutions in $TESTDIR/common-pattern.py
    fpath = os.path.join(testdir, "common-pattern.py")
    if os.path.exists(fpath):
        t.substitutions += _execpython(fpath).get("substitutions") or []
    t.substitutions += [
        (r"\bHG_TXNID=TXN:[a-f0-9]{40}\b", r"HG_TXNID=TXN:$ID$"),
    ]

    environ = {
        "COLUMNS": "80",
        "DAEMON_PIDS": str(t.path / "daemon.pids"),
        "HGCOLORS": "16",
        "HGEDITOR": "internal:none",
        "HGEMITWARNINGS": "1",
        "HGENCODINGMODE": "strict",
        "HGENCODING": "utf-8",
        "HGMERGE": "internal:merge",
        "HGOUTPUTENCODING": "utf-8",
        "HGRCPATH": str(hgrcpath),
        "HGUSER": "test",
        "LANG": "en_US.UTF-8",
        "LANGUAGE": "en_US.UTF-8",
        "LC_ALL": "en_US.UTF-8",
        "LOCALIP": "127.0.0.1",
        "RUST_BACKTRACE": "0",
        "RUNTESTDIR": runtestdir,
        "SL_CONFIG_PATH": str(hgrcpath),
        # Normalize TERM to avoid control sequence variations.
        # We use a non-existent terminal to avoid any terminfo dependency.
        "TERM": "fake-term",
        "TZ": "GMT",
    }

    if use_watchman:
        watchman_sock = os.getenv("WATCHMAN_SOCK")
        watchman_path = t.path.parents[2] / "install" / "bin" / "watchmanscript"
        t.requireexe("watchman", fullpath=str(watchman_path))
        if watchman_sock:
            environ["WATCHMAN_SOCK"] = watchman_sock
            environ["HGFSMONITOR_TESTS"] = "1"

    for k, v in environ.items():
        t.setenv(k, v)

    tinitpath = os.path.join(runtestdir, "tinit.sh")
    if os.path.exists(tinitpath):
        with open(tinitpath, "rb") as f:
            t.sheval(f.read().decode())

    # set up dotfiles related to configs
    if modernconfigs:
        _setupmodernclient(t)

    hgpath = None
    run = None
    try:
        import bindings
        from sapling import util

        run = bindings.commands.run
    except ImportError:
        hgpath = os.environ.get("HG")
        if hgpath and not os.path.exists(hgpath):
            hgpath = None
    else:
        hgpath = util.hgcmd()[0]

    # Resolve hgpath to an absolute path. The telemetry wrapper
    # (scm/telemetry/hg) sets HGEXECUTABLEPATH from argv[0], which may
    # be a bare name like "sl". We need the full path so that symlinks
    # in $TESTTMP/bin and subprocess spawning work correctly.
    if hgpath and not os.path.isabs(hgpath):
        hgpath = sys.executable

    if hgpath:
        _register_source_files_command(t, source_root, environ_before_test, hgpath)

        # provide access to the real binary
        # set symlink=True, since going through cmd.exe to execute
        # `.bat` is incompatilbe with node IPC channel.
        t.requireexe("sl", hgpath, symlink=True)
        t.requireexe("hg", hgpath, symlink=True)
        # required for util.hgcmd to work in buck test, where
        # the entry point is a shell script, not argv[0].
        t.setenv("HGEXECUTABLEPATH", hgpath)

        orig_path = os.pathsep.join([str(t.path / "bin"), t._origpathenv])
        run_external = wrapexe(hgpath, env_override={"PATH": orig_path})

        def external_sl(env: Env) -> InterpResult:
            # Both names run the same executable. Default to sl unless the
            # test supplied an identity, e.g. SL_IDENTITY=hg sl init.
            if "SL_IDENTITY" not in env.exportedenvvars:
                env.setenv("SL_IDENTITY", "sl", Scope.COMMAND)
                env.exportenv("SL_IDENTITY")
            return run_external(env)

        t.shenv.cmdtable["sl"] = external_sl

    # change the 'sl' and 'hg' shell commands to run inline without spawning
    if run is not None and inprocesshg:
        t.command(sl)
        t.command(hg)


def _register_source_files_command(
    t: TestTmp,
    source_root: str,
    base_environ: dict[str, str],
    hgpath: str,
) -> None:
    def sl_source_files(args, stdout, stderr) -> int:
        if _invalid_source_files_arg(args):
            stderr.write(
                b"abort: sl-source-files expects one non-option glob pattern\n"
            )
            return 1

        env = {
            name: base_environ[name]
            for name in ("HOME", "LANG", "LC_ALL", "PATH", "TMP", "TMPDIR", "USER")
            if name in base_environ
        }
        proc = subprocess.run(
            [hgpath, "files", f"glob:{args[0]}"],
            cwd=source_root,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        stdout.write(proc.stdout)
        if proc.returncode:
            stderr.write(proc.stderr)
        return proc.returncode

    t.shenv.cmdtable["sl-source-files"] = wrap(sl_source_files)


def _invalid_source_files_arg(args: list[str]) -> bool:
    return len(args) != 1 or args[0].startswith("-")


_checkedenvironment = False


def _checkenvironment():
    """check the python global state is clean"""
    # - "sapling.dispatch" module is not yet imported. This happens if run via
    #   'hg debugpython' or via vanilla 'python' - okay.
    # - "sapling.dispatch" module is imported. This is the regular "hg" command
    #   path. It's not okay since uisetup()s might be called and Python global
    #   state is no longer clean.

    # Only check the first time.
    global _checkedenvironment
    if _checkedenvironment:
        return
    _checkedenvironment = True

    mod = sys.modules.get("sapling.dispatch")
    if mod is not None:
        sys.stderr.write(
            "testing should not be run under regular sapling environment\n"
            "(ignore the above warning if you use `.t --direct` to run tests)\n"
        )


def _is_in_process_incompatible(env: Env) -> bool:
    if "panic" in (env.getenv("FAILPOINTS") or ""):
        # Cannot reliably handle Rust panic in-process. So it's incompatible.
        return True
    return False


def sl(stdin: BinaryIO, stdout: BinaryIO, stderr: BinaryIO, env: Env) -> int:
    """run sl commands in-process"""
    return _sl_impl(stdin, stdout, stderr, env)


def hg(stdin: BinaryIO, stdout: BinaryIO, stderr: BinaryIO, env: Env) -> int:
    """run hg commands in-process (backwards compat alias for sl)"""
    return _sl_impl(stdin, stdout, stderr, env)


def _sl_impl(stdin: BinaryIO, stdout: BinaryIO, stderr: BinaryIO, env: Env) -> int:
    """run sl/hg commands

    Prefer to run in-process using the sapling modules without spawning new
    processes.

    If incompatible settings are found (ex. FAILPOINTS=something=panic),
    and HGEXECUTABLEPATH is set, spawn HGEXECUTABLEPATH instead.
    """
    if _is_in_process_incompatible(env):
        hgpath = env.getenv("HGEXECUTABLEPATH")
        if hgpath:
            hg_external = wrapexe(hgpath).__wrapped__
            return hg_external(stdin=stdin, stdout=stdout, stderr=stderr, env=env)

    # debugpython won't work - emulate Py_Main instead
    if env.args[1:2] == ["debugpython"]:
        if env.args[2:3] == ["--"]:
            env.args = [env.args[0]] + env.args[3:]
        else:
            env.args = [env.args[0]] + env.args[2:]
        args = env.args[1:]
        return python(args, stdin, stdout, stderr, env)

    import bindings
    from sapling import encoding, extensions, util

    # emulate ui.system via sheval
    rawsystem = partial(_rawsystem, env, stdin, stdout, stderr)
    origstdio = (util.stdin, util.stdout, util.stderr)

    # bindings.commands.run might keep the stdio streams to prevent
    # file deletion (for example, if stdout redirects to a file).
    # Workaround that by using a temporary in-memory stream.
    if os.name == "nt":
        real_stdout, real_stderr = stdout, stderr
        stdout = BufIO()
        if real_stdout is real_stderr:
            stderr = stdout
        else:
            stderr = BufIO()

    # Set identity based on argv[0] so "$ sl" uses SL identity
    # and "$ hg" uses HG identity. Check the shell env first
    # (e.g. "HGIDENTITY=sl hg init" sets it explicitly), then
    # fall back to deriving from argv[0].
    explicit_identity = env.getenv("HGIDENTITY") or env.getenv("SL_IDENTITY")
    identity_val = explicit_identity or (env.args[0] if env.args else "sl")

    # Set SL_IDENTITY directly on the command-level env so shellenv
    # syncs it to os.environ. Since the command env is discarded after
    # the command exits, this won't leak into subsequent commands.
    env.envvars["SL_IDENTITY"] = identity_val
    env.exportedenvvars.add("SL_IDENTITY")

    try:
        with (
            shellenv(env, stdin=stdin, stdout=stdout, stderr=stderr),
            extensions.wrappedfunction(util, "rawsystem", rawsystem),
            extensions.wrappedfunction(subprocess, "run", _patchedsubprun),
        ):
            bindings.identity.resetdefault()
            bindings.hgmetrics.reset()

            encoding.setfromenviron()
            util.stdin = stdin
            util.stdout = stdout
            util.stderr = stderr
            sys.argv = env.args
            util._reloadenv()
            exitcode = bindings.commands.run(env.args, stdin, stdout, stderr)
            bindings.atexit.drop_queued()
            return exitcode
    finally:
        # See above. This avoids leaking file descriptions that prevents
        # file deletion on Windows.
        if os.name == "nt":
            # pyre-fixme[16]: `BinaryIO` has no attribute `getvalue`.
            real_stdout.write(stdout.getvalue())
            real_stdout.flush()
            # pyre-fixme[61]: `real_stdout` is undefined, or not always defined.
            # pyre-fixme[61]: `real_stderr` is undefined, or not always defined.
            if real_stdout is not real_stderr:
                real_stderr.write(stderr.getvalue())
                real_stderr.flush()
            # release blackbox for deletion
            bindings.blackbox.reset()
        # restore environ
        encoding.setfromenviron()
        util.stdin, util.stdout, util.stderr = origstdio


def _setupmodernclient(t: TestTmp):
    # touch $TESTTMP/.eagerepo to enable eager repo by default
    (t.path / ".eagerepo").touch()
    # for dummy ssh
    t.setenv("DUMMYSSH_STABLE_ORDER", 1)
    # for commitcloud
    t.setenv("COMMITCLOUD", 1)


def _get_runtestdir(t: TestTmp) -> str:
    return os.path.abspath(t.getenv("RUNTESTDIR") or t.getenv("TESTDIR"))


def _rawsystem(
    shenv,
    stdin,
    stdout,
    stderr,
    orig,
    cmd: str | list[str],
    environ=None,
    cwd=None,
    out=None,
    shell: bool = True,
):
    # use testing.sh to run the command
    env = shenv.nested(Scope.SHELL)
    out = _wrap_system_output(out)
    env.stdin = stdin
    env.stdout = out or stdout
    env.stderr = out or stderr
    env.fs.chdir(cwd or os.getcwd())
    if environ is not None:
        for k, v in environ.items():
            env.setenv(k, str(v), Scope.SHELL)
            env.exportenv(k)
    if shell:
        res = interpcode(cmd, env)
    else:
        env.args = list(cmd)
        res = env.getcmd(env.args[0])(env)
    if res.out:
        env.stdout.write(res.out.encode())
    return res.exitcode


def _patchedsubprun(orig, args, **kwargs):
    if os.name == "nt" and args:
        # append ".bat" to args[0]
        arg0bat = f"{args[0]}.bat"
        paths = os.getenv("PATH", "").split(os.pathsep)
        if any(os.path.exists(os.path.join(p, arg0bat)) for p in paths):
            args[0] = arg0bat
    return orig(args, **kwargs)


def _execpython(path):
    """execute python code at path, return its globals"""
    with open(path, "r") as f:
        src = f.read()
    code = compile(src, path, "exec")
    env = {}
    exec(code, env)
    return env


def _get_hgrc(
    testdir: str,
    use_watchman: bool,
    testtmp: str,
    modernconfigs: bool,
) -> str:
    fpath = os.path.join(testdir, "default_hgrc.py")
    result = ""
    if os.path.exists(fpath):
        result = _execpython(fpath).get("get_content")(
            use_watchman,
            modernconfig=modernconfigs,
            testdir=testdir,
            testtmp=testtmp,
        )
    return result
