# Portions Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# uncommit help functions
#
# Copyright 2011 Peter Arrenbrecht <peter.arrenbrecht@gmail.com>
#                Logilab SA        <contact@logilab.fr>
#                Pierre-Yves David <pierre-yves.david@ens-lyon.org>
#                Patrick Mezard <patrick@mezard.eu>
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2 or any later version.

"""uncommit part or all of a local changeset (EXPERIMENTAL)

This command undoes the effect of a local commit, returning the affected
files to their uncommitted state. This means that files modified, added or
removed in the changeset will be left unchanged, and so will remain modified,
added and removed in the working directory.
"""

from typing import Optional

from .. import (
    cmdutil,
    context,
    copies,
    crecord,
    error,
    hunkpatterns,
    hunkpatternutil,
    mutation,
    rewriteutil,
    scmutil,
    treestate,
)
from ..i18n import _
from ..node import nullid
from .cmdtable import command


@command(
    "uncommit|unc",
    [
        ("", "keep", False, _("allow an empty commit after uncommiting")),
        ("i", "interactive", None, _("choose the changes to uncommit interactively")),
        (
            "",
            "dry-run",
            None,
            _("list the changes that would be uncommitted and change nothing"),
        ),
    ]
    + cmdutil.walkopts,
    _("[OPTION]... [FILE]..."),
    legacyaliases=["unco", "uncom", "uncomm", "uncommi"],
)
def uncommit(ui, repo, *pats, **opts) -> Optional[int]:
    """uncommit part or all of the current commit

    Reverse the effects of an :prog:`commit` operation. When run with no
    arguments, hides the current commit and checks out the parent commit,
    but does not revert the state of the working copy. Changes that were
    contained in the uncommitted commit become pending changes in the
    working copy.

    The current commit can be in the middle of a stack. If some of its
    changes are uncommitted, or all of them with ``--keep``, the commit is
    rewritten and its descendants are restacked onto the new version as
    :prog:`amend` restacks them (see ``amend.autorestack``). Descendants
    whose restack would conflict are left on the old version; run
    :prog:`restack` to move them. Uncommitting every change of a commit
    that has descendants requires ``--keep``, which leaves the commit in the
    stack, empty: without it, nothing would replace the commit.

    By default, you cannot run :prog:`uncommit` if there are pending changes
    in the working copy.

    You can selectively uncommit files from the current commit by optionally
    specifying a list of files to remove. The specified files are removed from
    the list of changed files in the current commit, but are not modified on
    disk, so they appear as pending changes in the working copy.

    To uncommit only part of a file's changes, name it with a hunk pattern such
    as ``FILE@@-10,2+10,2``, with line numbers from :prog:`diff -c .` (see
    :prog:`help patterns`), or use ``--interactive`` to choose the changes
    in a UI. The chosen changes are removed from the commit and left as
    pending changes; the files on disk are not modified.
    ``--dry-run`` lists the changes that would be uncommitted. Renames,
    copies, deletions, mode changes and binary files are uncommitted whole.

    .. container:: agent

       To move some changes of the current commit back to the working copy,
       name them with hunk patterns, not ``-i``, which needs a TTY. Check
       with ``--dry-run``, then run the same command without it.

    .. note::

       Running :prog:`uncommit` is similar to running :prog:`undo --keep`
       immediately after :prog:`commit`. However, unlike :prog:`undo`, which can
       only undo a commit if it was the last operation you performed,
       :prog:`uncommit` can uncommit any draft commit you check out.
    """

    pats = hunkpatternutil.expandlistfiles(ui, pats, opts)
    hunkpatternutil.enabled(ui, opts, ("dry_run",))
    partial = opts.get("interactive") or hunkpatternutil.used(ui, pats, opts)

    with repo.wlock(), repo.lock():
        if (
            not pats
            and not opts.get("interactive")
            and not repo.ui.configbool("experimental", "uncommitondirtywdir")
        ):
            cmdutil.bailifchanged(repo)
        old = repo["."]
        rewriteutil.precheck(repo, [old.rev()], "uncommit")
        if len(old.parents()) > 1:
            raise error.Abort(_("cannot uncommit merge changeset"))
        descendants = list(repo.nodes("descendants(%n) - %n", old.node(), old.node()))

        if partial:
            return _uncommitselected(ui, repo, old, pats, opts, descendants)

        match = scmutil.match(old, pats, opts)
        if opts.get("dry_run"):
            return _previewfiles(ui, repo, old, match, opts.get("keep"), descendants)

        with repo.transaction("uncommit"):
            newid = commitfilteredctx(repo, old, match, opts.get("keep"))
            if newid is None:
                ui.status(_("nothing to uncommit\n"))
                return 1
            if descendants and newid == old.p1().node():
                raise _removalabort()

            _replace(repo, old, newid, repo.status(old.p1(), old, match=match))

        if descendants and newid != old.p1().node():
            rewriteutil.restackdescendants(
                ui, repo, old.node(), descendants, "uncommit"
            )


def _replace(repo, old, newid, status) -> None:
    """Replace ``old`` with ``newid`` (its parent if it was fully uncommitted)
    and make the working copy's pending changes relative to it.

    ``status`` is the status from ``newid`` to ``old``, or one that lists the
    same files.
    """
    if newid != old.p1().node():
        # Move local changes on filtered changeset
        mapping = {old.node(): (newid,)}
    else:
        # Fully removed the old commit
        mapping = {old.node(): ()}

    scmutil.cleanupnodes(repo, mapping, "uncommit")

    with repo.dirstate.parentchange():
        repo.dirstate.setparents(newid, nullid)
        fixdirstate(repo, old, repo[newid], status)


def _uncommitselected(ui, repo, old, pats, opts, descendants) -> int:
    """Uncommit the changes chosen with ``--interactive`` or hunk patterns.

    The new commit is ``old`` without the chosen changes, built in memory;
    the files on disk are not modified. ``descendants`` of ``old`` are
    restacked onto it as for a partial uncommit by file.
    """
    base = old.p1()
    if opts.get("interactive"):
        chosen = _chooseinteractively(ui, repo, old, pats, opts)
        if chosen is None:
            ui.status(_("nothing to uncommit\n"))
            return 1
        changes, selection = chosen
    else:
        changes, selection = _choosebyhunkpatterns(ui, repo, old, pats, opts)
    whole, partial, kept = hunkpatternutil.remaining(ui, repo, changes, selection, base)
    touched = {
        path for header in whole + partial for path in hunkpatterns.selectpaths(header)
    }
    files, filectx = _remaining(repo, old, touched, kept)
    if descendants and not files and not opts.get("keep"):
        raise _removalabort()
    if opts.get("dry_run"):
        hunkpatternutil.show(ui, changes, selection)
        return 0

    ui.metrics.inc("uncommit.partial", 1)
    with repo.transaction("uncommit"):
        if files or opts.get("keep"):
            newid = _recommit(repo, old, files, lambda _r, _m, path: filectx(path))
        else:
            newid = base.node()
        _replace(repo, old, newid, repo.status(repo[newid], old))
    hunkpatternutil.report(ui, changes, selection)
    if descendants and newid != base.node():
        rewriteutil.restackdescendants(ui, repo, old.node(), descendants, "uncommit")
    return 0


def _choosebyhunkpatterns(ui, repo, old, pats, opts):
    """``(changes, selection)``: the changes of ``old``, and the ones file
    patterns choose"""
    patterns, _bodies = hunkpatternutil.parseargs(
        ui, pats, opts, "uncommit", content=False
    )
    # All of the commit's changes, so renames show as renames.
    match = scmutil.match(old, [], opts)
    changes = hunkpatternutil.selectable(ui, repo, old.p1(), old, match)
    return changes, hunkpatternutil.choose(changes, patterns, old)


def _chooseinteractively(ui, repo, old, pats, opts):
    """``(changes, selection)``: the changes of ``old``, and the ones chosen
    in the chunk selector, or None if none are chosen"""
    if hunkpatternutil.used(ui, pats, {}):
        raise error.Abort(_("cannot select part of a file with --interactive"))
    hunkpatternutil.rejectopts(
        opts, ("dry_run",), _("--interactive cannot be used with %s")
    )
    if not ui.interactive():
        raise error.Abort(
            _("running non-interactively"),
            hint=_(
                "name the changes to uncommit with hunk patterns instead; see "
                "'@prog@ help uncommit'"
            ),
        )
    # All of the commit's changes, so renames show as renames, then only
    # those that touch the named files.
    changes = hunkpatternutil.selectable(
        ui, repo, old.p1(), old, scmutil.match(old, [], opts)
    )
    match = scmutil.match(old, pats, opts)
    headers = [
        crecord.uiheader(h)
        for h in changes.headers
        if any(match(path) for path in hunkpatterns.selectpaths(h))
    ]
    crecord.patch(headers)
    if headers:
        cmdutil.selectinteractively(ui, headers, operation="uncommit")
    selection = _chosen(changes, headers)
    return (changes, selection) if selection else None


def _chosen(changes, headers):
    """The changes chosen in ``headers``, the ``uiheader`` objects of
    ``changes.headers``, as a selection of ``changes``.

    Choices are taken as hunk patterns take them, so that what stays keeps
    its order: the removed and added line of a pair go together, and other
    blocks and whole-file changes are chosen whole.
    """
    selection = hunkpatterns.Selection()
    for header in headers:
        whole = changes.wholefile(header.nonuiheader)
        if whole is not None:
            # The header can be chosen apart from its hunks, as for a rename.
            chosen = [header.applied and not header.partial] + [
                hunk.applied and not hunk.partial for hunk in header.hunks
            ]
            if all(chosen):
                selection.units.update(whole.units())
            elif header.applied or any(hunk.applied for hunk in header.hunks):
                raise error.Abort(
                    _("cannot uncommit part of %s, %s")
                    % (header.filename(), whole.reason),
                    hint=_("choose all of its changes or none"),
                )
            continue
        for hunk in header.hunks:
            block = changes.blocks[id(hunk._hunk)]
            sides = [
                [
                    line.applied
                    for line in hunk.changedlines
                    if line.prettystr()[:1] == sign
                ]
                for sign in (b"-", b"+")
            ]
            if not block.paired:
                chosen = sides[0] + sides[1]
                if all(chosen):
                    selection.units.update(block.units())
                elif any(chosen):
                    raise error.Abort(
                        _("cannot uncommit part of %s") % block.location(),
                        hint=_("it removes %d lines and adds %d; choose all of it")
                        % (len(block.removed), len(block.added)),
                    )
                continue
            for row in range(block.rows):
                chosen = [side[row] for side in sides if row < len(side)]
                if all(chosen):
                    selection.units.add((block.key, row))
                elif any(chosen):
                    raise error.Abort(
                        _("cannot uncommit only one side of %s")
                        % block.location([row]),
                        hint=_("choose its removed and added line together"),
                    )
    return selection


def _remaining(repo, old, touched, kept):
    """What is left of ``old`` when the files in ``touched`` get the content
    of ``kept``.

    Return ``(files, filectx)``: the files that still differ from the parent,
    and a function giving the new content of a file (None if it is absent).
    """
    base = old.p1()

    def filectx(path):
        if path in touched:
            return kept[path]
        return old[path] if path in old else None

    files = sorted(
        path
        for path in set(old.files()) | touched
        if cmdutil.filediffers(base[path] if path in base else None, filectx(path))
    )
    return files, filectx


def _removalabort():
    """The error for uncommitting every change of a commit with descendants"""
    return error.Abort(
        _("cannot uncommit every change of a commit that has descendants"),
        hint=_("use --keep to leave the commit in the stack, empty"),
    )


def _filesplan(ctx, match):
    """Which files uncommitting the files ``match`` matches takes out of
    ``ctx`` and which stay: ``(exclude, files)``, or None if it changes
    nothing"""
    initialfiles = set(ctx.visiblefiles())
    exclude = set(f for f in initialfiles if match(f))

    # No files matched commit, so nothing excluded
    if initialfiles and not exclude:
        return None
    return exclude, initialfiles - exclude


def _previewfiles(ui, repo, old, match, keep, descendants) -> int:
    """List the changes uncommitting the files ``match`` matches would take
    out of ``old``, as ``commitfilteredctx`` takes them"""
    plan = _filesplan(old, match)
    if plan is None:
        ui.status(_("nothing to uncommit\n"))
        return 1
    exclude, files = plan
    if descendants and not files and not keep:
        raise _removalabort()
    status = repo.status(old.p1(), old, match=scmutil.matchfiles(repo, exclude))
    for letter, paths in zip("MAR", (status.modified, status.added, status.removed)):
        for path in paths:
            ui.write("%s %s\n" % (letter, path))
    return 0


def commitfilteredctx(repo, ctx, match, allowempty):
    """Recommit ctx with changed files not in match. Return the new
    node identifier, or None if nothing changed.
    """
    base = ctx.p1()
    plan = _filesplan(ctx, match)
    if plan is None:
        return None
    _exclude, files = plan
    # return the p1 so that we don't create an obsmarker later
    if not files and not allowempty:
        return ctx.p1().node()

    # Filter copies
    copied = copies.pathcopies(base, ctx)
    copied = dict((dst, src) for dst, src in copied.items() if dst in files)

    def filectxfn(repo, memctx, path, contentctx=ctx, redirect=()):
        if path not in contentctx:
            return None
        fctx = contentctx[path]
        mctx = context.memfilectx(
            repo,
            memctx,
            fctx.path(),
            fctx.data(),
            fctx.islink(),
            fctx.isexec(),
            copied=copied.get(path),
        )
        return mctx

    return _recommit(repo, ctx, files, filectxfn)


def _recommit(repo, old, files, filectxfn):
    """Commit a new version of ``old`` on its parent with ``files``, whose
    content ``filectxfn`` gives as for a memctx, recorded as an uncommit.
    Return the new node."""
    extra = dict(old.extra())
    mutinfo = mutation.record(repo, extra, [old.node()], "uncommit")
    loginfo = {"predecessors": old.hex(), "mutation": "uncommit"}

    new = context.memctx(
        repo,
        parents=[old.p1()],
        text=old.description(),
        files=files,
        filectxfn=filectxfn,
        user=old.user(),
        date=old.date(),
        extra=extra,
        loginfo=loginfo,
        mutinfo=mutinfo,
    )
    overrides = {("phases", "new-commit"): old.phase()}
    with repo.ui.configoverride(overrides, "uncommit"):
        return repo.commitctx(new)


def fixdirstate(repo, oldctx, newctx, status) -> None:
    """fix the dirstate after switching the working directory from oldctx to
    newctx which can be result of either unamend or uncommit.
    """
    ds = repo.dirstate
    copies = dict(ds.copies())
    s = status
    for f in s.modified:
        if ds[f] == "r":
            # modified + removed -> removed
            continue
        ds.normallookup(f)

    for f in s.added:
        if ds[f] == "r":
            # added + removed -> unknown
            ds.untrack(f)
        elif ds[f] != "a":
            ds.add(f)

    p1 = list(repo.set("p1()"))
    p2 = list(repo.set("p2()"))
    for f in s.removed:
        if ds[f] == "a":
            # removed + added -> normal
            ds.normallookup(f)
        elif ds[f] != "r":
            # For treestate, ds.remove is a no-op if f is not tracked.
            # In that case, we need to manually "correct" the state by
            # using low-level treestate API.
            if f not in ds:
                state = 0
                if any(f in ctx for ctx in p1):
                    state |= treestate.treestate.EXIST_P1
                if any(f in ctx for ctx in p2):
                    state |= treestate.treestate.EXIST_P2
                mode = 0
                mtime = -1
                size = 0
                ds._map._tree.insert(f, state, mode, size, mtime, None)
            else:
                ds.remove(f)

    # The renamed() call below requires file history. Let's fetch it in bulk
    # instead of one-by-one.
    if hasattr(repo, "fileservice"):
        keys = list((f, oldctx[f].filenode()) for f in s.modified + s.added)
        repo.fileservice.prefetch(keys, fetchdata=False, fetchhistory=True)

    # Merge old parent and old working dir copies
    oldcopies = {}
    for f in s.modified + s.added:
        src = oldctx[f].renamed()
        if src:
            oldcopies[f] = src[0]
    oldcopies.update(copies)
    copies = dict((dst, oldcopies.get(src, src)) for dst, src in oldcopies.items())
    # Adjust the dirstate copies
    for dst, src in copies.items():
        if ds[dst] == "?":
            # A copy whose pending removal untracked it above.
            continue
        if src not in newctx or dst in newctx or ds[dst] != "a":
            src = None
        ds.copy(src, dst)
