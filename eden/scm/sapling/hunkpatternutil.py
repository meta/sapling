# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""helpers for commands that select changes with hunk patterns

Parsing the patterns, and the changes they select, is in ``hunkpatterns``.
"""

from bindings import pathmatcher

from . import cmdutil, dirstateguard, error, hunkpatterns, scmutil, util
from .i18n import _
from .node import nullid

_LISTFILES = ("listfile:", "listfile0:")
_STDINLISTFILES = ("listfile:-", "listfile0:-")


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


def expandlistfiles(ui, pats, opts):
    """``pats`` with each ``listfile:`` or ``listfile0:`` pattern replaced by
    the patterns it lists, so that a list file can give hunk patterns too,
    as if each were an argument. Only one of ``listfile:-``, ``=>@-`` and
    ``-l -`` can read standard input. If the list files give no patterns at
    all, ``pats`` is returned as it is, so that an empty list file still
    matches nothing."""
    pats = list(pats)
    if not ui.configbool("record", "hunk-patterns", True) or not any(
        pat.startswith(_LISTFILES) for pat in pats
    ):
        return pats
    expanded, warnings = pathmatcher.expandlistfiles(pats, "relpath")
    if any(pat in _STDINLISTFILES for pat in pats):
        logfiles = opts.get("logfile") or []
        if isinstance(logfiles, str):
            logfiles = [logfiles]
        if "-" in logfiles or any(
            hunkpatterns.parse(pat).body == "@-" for pat in expanded
        ):
            raise error.Abort(
                _("only one of 'listfile:-', '=>@-' and '-l -' can read standard input")
            )
    if not expanded:
        return pats
    for warning in warnings:
        ui.warn(_("warning: %s\n") % warning)
    return expanded


def used(ui, pats, opts, flags=()):
    """Whether a command selects changes with hunk patterns: some of
    ``pats`` select part of a file (see ``hunkpatterns``), or one of
    ``flags`` is set in ``opts``. Never with ``record.hunk-patterns`` false
    (see ``enabled``)."""
    if not enabled(ui, opts, flags):
        return False
    return any(opts.get(flag) for flag in flags) or hunkpatterns.haspartial(pats)


def parseargs(ui, pats, opts, command=None, content=True):
    """The file patterns a command selects changes with, and the new content
    they give with ``=>``: ``(patterns, bodies)``. Without ``content``,
    ``command`` takes no new content, and a pattern that gives some aborts."""
    patterns = hunkpatterns.parseall(pats)
    if not content:
        hunkpatterns.rejectcontent(patterns, command)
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


def remaining(ui, repo, changes, selection, base):
    """For a command that discards ``selection``: ``(whole, partial, kept)``,
    the files it takes all of, the files it takes part of, and a memctx on
    ``base`` with the changes to the latter that it leaves"""
    whole, partial, rest = changes.remainder(selection)
    kept = cmdutil.applyselected(ui, repo, changes.patch(rest), base, quiet=True)
    return whole, partial, kept


def report(ui, changes, selection):
    """Report the changes a command took, per file"""
    for line in changes.statlines(selection):
        ui.status(line + "\n")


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


def revert(ui, repo, ctx, parents, pats, opts):
    """Implement ``revert`` with hunk patterns: discard the selected changes
    between ``ctx`` and the working copy.

    Files whose changes are all selected are reverted as plain ``revert``
    would; files only partly selected are rewritten, keeping their other
    changes.
    """
    if parents[1] != nullid:
        raise error.Abort(
            _("cannot select part of a file during a merge"),
            hint=_("commit the merge, or abort it with '@prog@ goto --clean .'"),
        )
    rejectopts(
        opts,
        ("all", "interactive"),
        _("%s cannot be used with hunk patterns"),
    )
    patterns, _bodies = parseargs(ui, pats, opts, "revert", content=False)
    wctx = repo[None]
    with repo.wlock():
        match = scmutil.match(
            wctx,
            [pattern.path for pattern in patterns],
            opts,
            badfn=lambda path, msg: None,
        )
        changes = selectable(ui, repo, ctx, wctx, match)
        selection = choose(changes, patterns, wctx)
        if opts.get("dry_run"):
            show(ui, changes, selection)
            return 0

        ui.metrics.inc("revert.hunkpatterns", 1)
        whole, partial, kept = remaining(ui, repo, changes, selection, ctx)
        for header in partial:
            path = header.filename()
            if not opts.get("no_backup"):
                target = repo.wjoin(path)
                bakname = scmutil.origpath(ui, repo, target)
                ui.note(_("saving current version of %s as %s\n") % (path, bakname))
                util.copyfile(target, bakname)
            repo.wwrite(path, kept[path].data(), kept[path].flags())
        if whole:
            paths = sorted(
                {path for header in whole for path in hunkpatterns.selectpaths(header)}
            )
            cmdutil.revert(
                ui,
                repo,
                ctx,
                parents,
                match=scmutil.matchfiles(repo, paths),
                no_backup=opts.get("no_backup"),
            )
        report(ui, changes, selection)
    return 0
