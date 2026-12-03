# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""helpers for commands that select changes with hunk patterns

Parsing the patterns, and the changes they select, is in ``hunkpatterns``.
"""

from . import cmdutil, dirstateguard, error, hunkpatterns, scmutil
from .i18n import _


def enabled(ui, opts, flags=()):
    """Whether ``record.hunk-patterns`` lets commands select changes with
    hunk patterns. When it does not, the options in ``flags``, which only
    work with them, abort if set in ``opts``."""
    if ui.configbool("record", "hunk-patterns", True):
        return True
    rejectopts(opts, flags, _("%s cannot be used when record.hunk-patterns is false"))
    return False


def rejectopts(opts, names, message, hint=None):
    """Abort if any option in ``names`` is set in ``opts``. ``message`` names
    the option with ``%s``."""
    for name in names:
        if opts.get(name):
            raise error.Abort(message % ("--" + name.replace("_", "-")), hint=hint)


def used(ui, pats, opts, flags=()):
    """Whether a command selects changes with hunk patterns: some of
    ``pats`` select part of a file (see ``hunkpatterns``), or one of
    ``flags`` is set in ``opts``. Never with ``record.hunk-patterns`` false
    (see ``enabled``)."""
    if not enabled(ui, opts, flags):
        return False
    return any(opts.get(flag) for flag in flags) or hunkpatterns.haspartial(pats)


def parseargs(ui, pats, opts):
    """The file patterns a command selects changes with, and the new content
    they give with ``=>``: ``(patterns, bodies)``"""
    patterns = hunkpatterns.parseall(pats)
    return patterns, hunkpatterns.readbodies(ui, patterns)


def filematcher(ctx):
    """A function giving a matcher for one file pattern, for
    ``hunkpatterns.Changes.select``"""

    def matcher(pat):
        return scmutil.match(ctx, [pat], badfn=lambda path, msg: None)

    return matcher


# Diff options that hide no change. A diff that hides whitespace changes
# would leave them out of every selection and every rebuilt file.
_EVERYCHANGE = {
    "ignore_all_space": False,
    "ignore_space_change": False,
    "ignore_blank_lines": False,
    "ignore_space_at_eol": False,
}


def changeheaders(ui, repo, base, target, match=None, status=None, copy=None):
    """The patch headers of every change from ``base`` to ``target``, as
    ``cmdutil.selectableheaders`` gives them, whatever the diff options say"""
    return cmdutil.selectableheaders(
        ui, repo, base, target, match, status=status, opts=_EVERYCHANGE, copy=copy
    )


def selectable(ui, repo, base, target, match=None, headers=None):
    """The changes from ``base`` to ``target``, to select from with hunk
    patterns. ``headers`` gives them if they are already parsed (see
    ``changeheaders``)."""
    if headers is None:
        headers = changeheaders(ui, repo, base, target, match)
    return hunkpatterns.Changes(headers, islinkin(base, target))


def choose(changes, patterns, ctx, bodies=None):
    """The ``changes`` that ``patterns`` select, matching file patterns in
    ``ctx``, or all of them if there are no patterns. Aborts if that is
    nothing."""
    if patterns:
        selection = changes.select(patterns, filematcher(ctx), bodies)
    else:
        selection = changes.everything()
    if not selection:
        raise error.Abort(_("no changes selected"))
    return selection


def islinkin(*ctxs):
    """A function telling whether a path is a symlink in any of ``ctxs``"""

    def islink(path):
        return any(path in ctx and "l" in ctx.flags(path) for ctx in ctxs)

    return islink


def show(ui, changes, selection, indent=""):
    """Print a summary of the selected changes per file (the patch with -v)"""
    if ui.verbose:
        ui.writebytes(changes.patch(selection))
        return
    for line in changes.statlines(selection, indent):
        ui.write(line + "\n")


def commit(ui, repo, commitfunc, pats, opts):
    """Run ``commitfunc`` on the changes that hunk patterns select.

    Hunk patterns can select part of a file (see :prog:`help patterns`). The
    selection is applied in memory; the working copy is not modified. With
    ``--dry-run``, the selection is printed and nothing is committed.
    """
    if opts.get("interactive"):
        raise error.Abort(_("cannot select part of a file with --interactive"))
    patterns, bodies = parseargs(ui, pats, opts)
    paths = list(dict.fromkeys(pattern.path for pattern in patterns))

    def select(headers):
        wctx = repo[None]
        changes = selectable(ui, repo, wctx.p1(), wctx, headers=headers)
        return changes, choose(changes, patterns, wctx, bodies)

    if opts.pop("dry_run", None):
        changes, selection = _prepared(ui, repo, paths, opts, select)
        show(ui, changes, selection)
        return 0

    def selectfilter(ui, originalchunks, operation=None):
        changes, selection = select(originalchunks)
        return changes.chunks(selection), {}

    ui.metrics.inc("record.hunkpatterns", 1)
    return cmdutil.dorecord(
        ui,
        repo,
        commitfunc,
        None,
        False,
        selectfilter,
        *paths,
        prompts=False,
        **{**opts, **_EVERYCHANGE},
    )


def _prepared(ui, repo, paths, opts, select):
    """``select`` the changes the commit would see, without committing.

    Like ``commit``, new, missing and moved files are marked first, as
    ``--addremove`` and move detection say; the dirstate is put back
    afterwards.
    """
    match = scmutil.match(repo[None], paths, opts)
    addremove, automv = opts.get("addremove"), opts.get("automv")
    guard = None
    if addremove or automv:
        guard = dirstateguard.dirstateguard(repo, "dry-run")
    try:
        if guard:
            ui.pushbuffer()
            try:
                failed = scmutil.addremove(
                    repo, match, addremove=addremove, automv=automv
                )
            finally:
                ui.popbuffer()
            if failed:
                raise error.Abort(
                    _("failed to mark all new/missing files as added/removed")
                )
        wctx = repo[None]
        return select(changeheaders(ui, repo, wctx.p1(), wctx, match))
    finally:
        if guard:
            guard.release()
