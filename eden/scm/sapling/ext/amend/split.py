# Portions Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# split.py - split a changeset into smaller parts
#
# Copyright 2011 Peter Arrenbrecht <peter.arrenbrecht@gmail.com>
#                Logilab SA        <contact@logilab.fr>
#                Pierre-Yves David <pierre-yves.david@ens-lyon.org>
#                Patrick Mezard <patrick@mezard.eu>
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2 or any later version.


from dataclasses import dataclass
from typing import Any

from sapling import (
    bookmarks,
    cmdutil,
    commands,
    context,
    error,
    hg,
    hintutil,
    hunkpatterns,
    hunkpatternutil,
    mutation,
    registrar,
    rewriteutil,
    scmutil,
    util,
    visibility,
)
from sapling.ext import rebase
from sapling.i18n import _
from sapling.node import hex
from sapling.utils import subtreeutil

from ..extlib.phabricator import diffprops
from . import common


cmdtable = {}
command = registrar.command(cmdtable)


@command(
    "split|spl",
    [
        ("r", "rev", [], _("revision to split")),
        ("", "no-rebase", False, _("don't rebase descendants after split")),
        (
            "",
            "dry-run",
            None,
            _("list the changes of each part and split nothing (-v for patches)"),
        ),
        (
            "",
            "plan",
            "",
            _("read the parts and their messages from a JSON file ('-' for stdin)"),
            _("FILE"),
        ),
    ]
    + commands.commitopts
    + commands.commitopts2,
    _("[OPTION]... [[-r] REV] | -r REV FILE... | --plan FILE [[-r] REV]"),
    legacyaliases=["spli"],
)
def split(ui, repo, *revs, **opts):
    """split a commit into smaller commits

    Prompt for hunks to be selected until exhausted. Each selection of hunks
    will form a separate commit, in order from parent to child: the first
    selection will form the first commit, the second selection will form
    the second commit, and so on.

    Operates on the current revision by default. Use ``--rev`` to split a given
    commit instead.

    Each new commit starts with the original commit message in your editor.

    To split without prompting, give ``-r REV`` and the file patterns of the
    changes for a new first commit, with its message from ``-m`` (several
    are joined into paragraphs, as for :prog:`commit`) or ``-l``. The changes
    no pattern selects stay in a second commit with the original message,
    including any ``Differential Revision`` line::

        @prog@ split -r . 'src/a.py@@-10,2+10,2' src/test_a.py -m 'Fix the timeout'

    To split into more commits, give ``--plan FILE`` (``-`` for standard
    input), a JSON plan with each new commit's file patterns and message,
    from parent to child, and optionally the commit to split as ``"rev"``,
    instead of ``-r``::

        {"version": 1,
         "rev": ".^",
         "parts": [{"hunks": ["src/a.py@@-10,2+10,2", "src/test_a.py"],
                    "message": "Fix the timeout"},
                   {"hunks": ["src/b.py@@{logging}"], "message": "Log more"},
                   {"hunks": "rest", "message": "Clean up"}]}

    The last part's hunks can be ``"rest"``, the changes no other part
    selects, and it can leave out its message to keep the original one;
    changes no part selects form a last part with the original message.
    ``"replace"`` gives a change new content: ``{"hunk": PATTERN, "lines":
    [LINE, ...]}``.

    Hunk patterns can select part of a file (see :prog:`help patterns`), with
    line numbers from :prog:`diff -c REV`. A part can give a change new
    content with ``=>``, such as a stub that a later part replaces with the
    real code: a later part that selects the change must select all of it.
    ``--dry-run`` lists each part's changes (add ``-v`` for its patch). The
    working copy is not modified, and descendants are rebased onto the last
    part unless ``--no-rebase`` is given.

    .. container:: agent

       Agents must not run split without file patterns or a plan:
       interactive split prompts for every hunk and opens an editor. Check
       the parts with ``--dry-run``, then run the same command without it.
    """
    usehunkpatterns = hunkpatternutil.enabled(ui, opts, ("plan", "dry_run"))
    if usehunkpatterns and (opts.get("plan") or (revs and opts.get("rev"))):
        if not opts.get("plan"):
            revs = hunkpatternutil.expandlistfiles(ui, revs, opts)
        return splithunkpatterns(ui, repo, revs, opts)
    if opts.get("dry_run"):
        raise error.Abort(
            _("--dry-run needs file patterns for the parts"),
            hint=_("see '@prog@ help split'"),
        )
    if opts.get("message") or opts.get("logfile"):
        if usehunkpatterns:
            hint = _(
                "to split with given messages and no prompts, give -r REV and "
                "file patterns, or --plan (see '@prog@ help split')"
            )
        else:
            hint = _("each new commit's message is edited in your editor")
        raise error.Abort(
            _("interactive split does not support --message or --logfile"),
            hint=hint,
        )

    newcommits = []

    ctx = _splittarget(repo, (list(revs) + opts.get("rev")) or ["."])
    rev = ctx.rev()
    if opts.get("no_rebase"):
        torebase = ()
    else:
        torebase = list(map(hex, repo.nodes("descendants(%d) - (%d)", rev, rev)))

    with repo.wlock(), repo.lock():
        cmdutil.bailifchanged(repo)
        if torebase:
            cmdutil.checkunfinished(repo)
        r = ctx.hex()
        allowunstable = visibility.tracking(repo)
        if not allowunstable:
            # XXX We should check head revs
            if repo.revs("(%d::) - %d", rev, rev):
                raise error.Abort(_("cannot split commit: %s not a head") % ctx)

        prev = ctx.p1()
        bmupdate = common.bookmarksupdater(repo, ctx.node())
        bookactive = repo._activebookmark
        if bookactive is not None:
            repo.ui.status(_("(leaving bookmark %s)\n") % repo._activebookmark)
        bookmarks.deactivate(repo)
        hg.update(repo, prev)

        commands.revert(ui, repo, rev=r, all=True)

        def haschanges():
            modified, added, removed, deleted = repo.status()[:4]
            return modified or added or removed or deleted

        # We need to detect the case where the user selects all remaining
        # changes, as that will end the split.  That's the commit we want to
        # mark as the result of the split.  To do this, wrap the recordfilter
        # function and compare the output to see if it contains all the
        # originalchunks.
        shouldrecordmutation = [False]

        def mutinfo(extra):
            if shouldrecordmutation[0]:
                return mutation.record(
                    repo,
                    extra,
                    [ctx.node()],
                    "split",
                    splitting=[c.node() for c in newcommits],
                )

        def recordfilter(ui, originalchunks, operation=None):
            chunks, newopts = cmdutil.recordfilter(ui, originalchunks, operation)
            if cmdutil.comparechunks(chunks, originalchunks):
                shouldrecordmutation[0] = True
            return chunks, newopts

        msg = (
            cmdutil.hgprefix("This is the original pre-split commit message. ")
            + "Edit it as appropriate.\n\n"
        )
        msg += ctx.description()
        opts["message"] = msg
        opts["edit"] = True
        opts["_commitmutinfofunc"] = mutinfo
        try:
            with rewriteutil.splitting(repo):
                while haschanges():
                    pats = ()
                    with repo.transaction("split"):
                        cmdutil.dorecord(
                            ui,
                            repo,
                            commands.commit,
                            "commit",
                            False,
                            recordfilter,
                            *pats,
                            **opts,
                        )
                    # TODO: Does no seem like the best way to do this
                    # We should make dorecord return the newly created commit
                    newcommits.append(repo["."])
                    if haschanges():
                        if ui.prompt("Done splitting? [yN]", default="n") == "y":
                            shouldrecordmutation[0] = True
                            with repo.transaction("split"):
                                commands.commit(ui, repo, **opts)
                            newcommits.append(repo["."])
                            break
                    else:
                        ui.status(_("no more change to split\n"))
        except Exception:
            # Rollback everything
            hg.updaterepo(repo, r, True)  # overwrite=True
            if newcommits:
                visibility.remove(repo, [c.node() for c in newcommits])

            if bookactive is not None:
                bookmarks.activate(repo, bookactive)
            raise

        if newcommits:
            _hintduplicatediffs(ui, repo, [c.node() for c in newcommits])

            tip = repo[newcommits[-1]]
            with repo.transaction("post-split"):
                bmupdate(tip.node())
                if bookactive is not None:
                    bookmarks.activate(repo, bookactive)
            if torebase:
                rebaseopts = {"dest": ["_destrestack(SRC)"], "rev": torebase}
                rebase.rebase(ui, repo, **rebaseopts)
            unfi = repo
            with repo.transaction("post-split-hide"):
                visibility.remove(repo, [unfi[r].node()])


def _hintduplicatediffs(ui, repo, nodes):
    """Hint about Phabricator if several of ``nodes`` name the same diff"""
    phabdiffs = {}
    for node in nodes:
        phabdiff = diffprops.parserevfromcommitmsg(repo[node].description())
        if phabdiff:
            phabdiffs.setdefault(phabdiff, []).append(node)
    if any(len(commits) > 1 for commits in phabdiffs.values()):
        hintutil.trigger("split-phabricator", ui.config("split", "phabricatoradvice"))


def splithunkpatterns(ui, repo, revs, opts):
    """Split a commit into parts chosen by file patterns or a plan, in
    memory"""
    planpath = opts.get("plan")
    if planpath:
        hunkpatternutil.rejectopts(
            opts,
            ("message", "logfile"),
            _("--plan cannot be used with %s"),
            hint=_('give each part a "message" in the plan'),
        )
        plan = hunkpatterns.readplan(
            ui, planpath, "split", rest=True, plankeys=("rev",)
        )
        # The arguments are revisions, and the plan gives the patterns.
        given = list(revs) + opts.get("rev")
        if plan.rev is not None and given:
            raise error.Abort(
                _("the commit to split is given both in the plan and as an argument"),
                hint=_('give it with -r or as "rev" in the plan, not both'),
            )
        revarg = [plan.rev] if plan.rev is not None else given or ["."]
        if len(revarg) != 1:
            raise error.Abort(
                _("more than one revset is given"),
                hint=_(
                    "with --plan, give only the commit to split; the plan has the file patterns"
                ),
            )
        planparts, bodies = plan.parts, plan.bodies
        groups = [part.patterns for part in planparts if not part.rest]
    else:
        revarg = opts.get("rev")
        patterns = hunkpatterns.parseall(revs)
        bodies = hunkpatterns.readbodies(ui, patterns)
        groups = [patterns]

    with repo.wlock(), repo.lock():
        ctx = _splittarget(repo, revarg, patterns=not planpath)
        rewriteutil.precheck(repo, [ctx.rev()], "split")
        cmdutil.checkunfinished(repo)

        changes = hunkpatternutil.selectable(ui, repo, ctx.p1(), ctx)
        hint = _(
            "with -r, the other arguments are file patterns (see '@prog@ help split')"
        )
        selections = hunkpatterns.selectparts(
            changes, groups, hunkpatternutil.filematcher(ctx), bodies, nomatchhint=hint
        )
        states = hunkpatterns.splitstates(changes, selections)
        selections = states.parts
        if len(selections) < 2:
            raise error.Abort(
                _("split needs at least two parts"),
                hint=_("the patterns select every change, so nothing is left"),
            )
        if planpath:
            messages = _planmessages(planparts, len(selections))
        else:
            messages = [_firstmessage(repo, opts), None]
        parts = _parts(ui, repo, ctx, changes, states)

        if opts.get("dry_run"):
            _showparts(ui, repo, ctx, parts, messages)
            return 0

        descendants = list(repo.set("descendants(%n) - %n", ctx.node(), ctx.node()))
        leftbehind = []
        if opts.get("no_rebase"):
            if descendants and not visibility.tracking(repo):
                # Without visibility tracking the old commit is stripped,
                # which would take its descendants with it.
                raise error.Abort(
                    _("cannot split commit: %s not a head") % ctx,
                    hint=_(
                        "without --no-rebase, its descendants move onto the last part"
                    ),
                )
            leftbehind, descendants = descendants, []
        if any(len(d.parents()) > 1 for d in descendants):
            raise error.Abort(
                _("cannot split a commit with merge descendants"),
                hint=_(
                    "use --no-rebase to leave the descendants on the original commit"
                ),
            )

        ui.metrics.inc("split.hunkpatterns", 1)
        with repo.transaction("split"), rewriteutil.splitting(repo):
            newnodes = _commitparts(ui, repo, ctx, parts, messages, opts)
            rebased = _rebasedescendants(repo, ctx, newnodes[-1], descendants)
            moves = scmutil.cleanupnodes(repo, {ctx.node(): newnodes}, "split")
            moves.update(scmutil.cleanupnodes(repo, rebased, "rebase"))
            newparent = moves.get(repo.dirstate.p1())
            if newparent is not None:
                # The last part has the same file contents as the commit it
                # replaces, and so do the rebased descendants, so the working
                # copy and dirstate stay valid with the new parent.
                with repo.dirstate.parentchange():
                    repo.dirstate.setparents(newparent)

    _reportsplit(ui, repo, ctx, newnodes, rebased, leftbehind)
    return 0


def _splittarget(repo, revarg, patterns=False):
    """The commit to split: the one revision in ``revarg``. With
    ``patterns``, the arguments other than ``-r`` are file patterns."""
    if len(revarg) != 1:
        if patterns:
            hint = _("give one -r; with -r, the other arguments are file patterns")
        else:
            hint = _(
                "use either `@prog@ split <rs>` or `@prog@ split --rev <rs>`, not both"
            )
        raise error.Abort(_("more than one revset is given"), hint=hint)
    ctx = scmutil.revsingle(repo, revarg[0])
    if len(ctx.parents()) > 1:
        raise error.Abort(_("cannot split merge commits"))
    subtreeutil.check_commit_splitability(repo, ctx.rev())
    return ctx


def _firstmessage(repo, opts):
    """The message of the first part from ``-m`` or ``-l``, as
    :prog:`commit` reads it"""
    if not (opts.get("message") or opts.get("logfile")):
        raise error.Abort(
            _("give the first part a message with -m or -l"),
            hint=_("the changes no pattern selects keep the original message"),
        )
    message = cmdutil.logmessage(
        repo, {"message": opts.get("message"), "logfile": opts.get("logfile")}
    )
    if not (message or "").strip():
        raise error.Abort(_("part 1 has an empty message"))
    return message


def _planmessages(planparts, count):
    """Messages for the parts of a ``--plan``, ``count`` parts in all; the
    last may be None, to keep the original message"""
    given = [part.message for part in planparts]
    restgiven = planparts[-1].rest
    if restgiven and count == len(planparts) - 1:
        raise error.Abort(
            _('nothing is left for the "rest" part'),
            hint=_('the other parts select every change; leave out "rest"'),
        )
    if not restgiven and count > len(planparts):
        given.append(None)
    for partno, message in enumerate(given[:-1], 1):
        if message is None:
            raise error.Abort(
                _('part %d has no "message" (only the last part may omit it)') % partno
            )
    _checkmessages(given)
    return given


def _checkmessages(messages):
    """Abort if a message is empty; None keeps the original message"""
    for partno, message in enumerate(messages, 1):
        if message is not None and not message.strip():
            raise error.Abort(
                _("part %d has an empty message") % partno,
                hint=_("omit the last part's message to keep the original message"),
            )


@dataclass
class _Part:
    """One part of a split: the files it changes, their contents before and
    after it (None for a missing file), the copies it adds, by destination,
    and the contents of their sources before it"""

    files: list[str]
    before: dict[str, Any]
    after: dict[str, Any]
    copies: dict[str, str]
    sources: dict[str, Any]


def _parts(ui, repo, ctx, changes, states):
    """The parts of splitting ``ctx`` into ``states`` (see
    ``hunkpatterns.splitstates``). Each part but the last rebuilds only the
    files it changes, from the parent of ``ctx`` in memory, so the work is in
    proportion to the part; the last ends with ``ctx`` itself. Aborts if a
    part changes nothing."""
    base = ctx.p1()
    # The content of each file the parts so far changed
    current = {}

    def content(path):
        if path in current:
            return current[path]
        return base[path] if path in base else None

    sources = {}
    for header in changes.headers:
        _status, source = hunkpatterns.filestatus(header)
        if source is not None:
            sources[header.filename()] = source

    parts = []
    count = len(states.parts)
    for partno in range(1, count + 1):
        headers = states.changed(changes, partno)
        # A copy changes only its destination: the patch leaves its source
        # as it was in the parent, which an earlier part may have changed.
        paths = sorted(
            {path for header in headers for path in hunkpatterns.selectpaths(header)}
        )
        if partno == count:
            after = {path: ctx[path] if path in ctx else None for path in paths}
        else:
            patch = changes.patch(states.state(changes, partno, headers), headers)
            mctx = cmdutil.applyselected(ui, repo, patch, base, quiet=True)
            after = {path: mctx[path] for path in paths}
        before = {path: content(path) for path in paths}
        files = [
            path for path in paths if cmdutil.filediffers(before[path], after[path])
        ]
        if not files:
            raise error.Abort(
                _("part %d changes nothing") % partno,
                hint=_(
                    "an earlier part already gives its changes this content with '=>'"
                ),
            )
        copies = {
            path: sources[path]
            for path in files
            if path in sources and before[path] is None
        }
        sourcecontents = {source: content(source) for source in copies.values()}
        copies = {
            dest: source
            for dest, source in copies.items()
            if sourcecontents[source] is not None
        }
        current.update(after)
        parts.append(
            _Part(
                files,
                {path: before[path] for path in files},
                {path: after[path] for path in files},
                copies,
                sourcecontents,
            )
        )
    return parts


def _commitparts(ui, repo, ctx, parts, messages, opts):
    """Commit each part, recording the split on the last; return the nodes"""
    user = opts.get("user") or ui.username()
    date = opts.get("date") or ui.configdate("devel", "default-date") or util.makedate()
    parent = ctx.p1()
    newnodes = []
    for partno, (part, message) in enumerate(zip(parts, messages), 1):
        extra, mutinfo, loginfo = {}, None, None
        if partno == len(parts):
            mutinfo = mutation.record(
                repo, extra, [ctx.node()], "split", splitting=newnodes
            )
            loginfo = {"predecessors": ctx.hex(), "mutation": "split"}
        mctx = context.memctx(
            repo,
            [parent],
            ctx.description() if message is None else message,
            part.files,
            lambda _repo, _ctx, path, after=part.after: after[path],
            user=user,
            date=date,
            extra=extra,
            mutinfo=mutinfo,
            loginfo=loginfo,
        )
        node = mctx.commit()
        newnodes.append(node)
        parent = repo[node]
    return newnodes


def _rebasedescendants(repo, ctx, newtip, descendants):
    """Recreate descendants of ``ctx`` on top of ``newtip``.

    ``newtip`` has the same file contents as ``ctx``, so each descendant
    keeps its file contents exactly and no merge is needed; its changed files
    get new file revisions on top of the new parent's, and it gets the date
    rebase would give it. ``descendants`` are in revision order, in which a
    commit always comes after its parent, so each parent is ``ctx`` or already
    recreated.
    """
    date = rebase.defaultdate(repo.ui)
    mapping = {ctx.node(): newtip}
    rebased = {}
    for desc in descendants:
        parent = repo[mapping[desc.p1().node()]]
        mctx = context.memctx.mirrorformutation(
            desc, "rebase", parents=[parent], date=date
        )
        node = mctx.commit()
        mapping[desc.node()] = node
        rebased[desc.node()] = (node,)
    return rebased


def _showparts(ui, repo, ctx, parts, messages):
    """Print what each part changes on top of the part before it (with -v,
    the patch)"""
    base = ctx.p1()
    for partno, (part, message) in enumerate(zip(parts, messages), 1):
        if message is None:
            title = _("(original message) ") + ctx.description().split("\n", 1)[0]
        else:
            title = message.split("\n", 1)[0]
        ui.write(_("part %d/%d: %s\n") % (partno, len(parts), title))
        status = scmutil.status(
            [
                path
                for path in part.files
                if part.before[path] is not None and part.after[path] is not None
            ],
            [path for path in part.files if part.before[path] is None],
            [path for path in part.files if part.after[path] is None],
            [],
            [],
            [],
            [],
        )
        before = _snapshot(repo, base, {**part.sources, **part.before})
        after = _snapshot(repo, base, part.after)
        # Copies are given, since the parts are not committed yet.
        headers = hunkpatternutil.changeheaders(
            ui, repo, before, after, status=status, copy=part.copies
        )
        delta = hunkpatternutil.selectable(ui, repo, before, after, headers=headers)
        hunkpatternutil.show(ui, delta, delta.everything(), indent="  ")


def _snapshot(repo, base, contents):
    """A memctx on ``base`` with the file contents ``contents`` (None for a
    missing file), to diff"""
    return context.memctx(
        repo, [base], "", sorted(contents), lambda _repo, _mctx, path: contents[path]
    )


def _reportsplit(ui, repo, ctx, newnodes, rebased, leftbehind):
    ui.status(_("split %s into %d commits:\n") % (ctx, len(newnodes)))
    for node in newnodes:
        newctx = repo[node]
        ui.status("  %s %s\n" % (newctx, newctx.description().split("\n", 1)[0]))
    if rebased:
        ui.status(_("rebased %d descendants\n") % len(rebased))
    if leftbehind:
        hintutil.trigger("amend-restack", ctx.node())
    _hintduplicatediffs(ui, repo, newnodes)
