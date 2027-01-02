# Portions Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# metaedit.py - edit changeset metadata
#
# Copyright 2011 Peter Arrenbrecht <peter.arrenbrecht@gmail.com>
#                Logilab SA        <contact@logilab.fr>
#                Pierre-Yves David <pierre-yves.david@ens-lyon.org>
#                Patrick Mezard <patrick@mezard.eu>
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2 or any later version.


from typing import Optional

from sapling import (
    cmdutil,
    commands,
    error,
    hg,
    identity,
    json,
    node as nodemod,
    phases,
    registrar,
    scmutil,
    util,
)
from sapling.i18n import _
from sapling.node import bin

from . import common, fold

cmdtable = {}
command = registrar.command(cmdtable)


def editmessages(repo, revs):
    """Invoke editor to edit messages in batch. Return {node: new message}"""
    nodebanners = []
    editortext = ""

    for rev in revs:
        ctx = repo[rev]
        message = ctx.description()
        short = nodemod.short(ctx.node())
        bannerstart = cmdutil.hgprefix(_("Begin of commit %s") % short)
        bannerend = cmdutil.hgprefix(_("End of commit %s") % short)
        nodebanners.append((ctx.node(), bannerstart, bannerend))
        if editortext:
            editortext += cmdutil.hgprefix("-" * 77) + "\n"
        else:
            editortext += (
                cmdutil.hgprefix(
                    _(
                        "Editing %s commits in batch. Do not change lines starting with '%s:'."
                    )
                    % (len(revs), identity.tmplprefix()),
                )
                + "\n"
            )

        editortext += "%s\n%s\n%s\n" % (bannerstart, message, bannerend)

    result = {}
    ui = repo.ui
    newtext = ui.edit(editortext, ui.username(), action="metaedit", repopath=repo.path)
    for node, bannerstart, bannerend in nodebanners:
        if bannerstart in newtext and bannerend in newtext:
            newmessage = newtext.split(bannerstart, 1)[1].split(bannerend, 1)[0]
            result[node] = newmessage

    return result


@command(
    "metaedit|meta|me",
    [
        ("r", "rev", [], _("revision to edit")),
        ("", "fold", False, _("fold specified revisions into one")),
        (
            "",
            "batch",
            False,
            _("edit messages of multiple commits in one editor invocation"),
        ),
        ("", "json-input-file", "", _("read commit messages and users from JSON file")),
        ("M", "reuse-message", "", _("reuse commit message from another commit")),
    ]
    + commands.commitopts
    + commands.commitopts2
    + cmdutil.messagefieldopts
    + cmdutil.formatteropts,
    _("[OPTION]... [-r] [REV]"),
    cmdtemplate=True,
    legacyaliases=["met", "meta", "metaed", "metaedi"],
)
def metaedit(ui, repo, templ, *revs, **opts) -> Optional[int]:
    """edit commit message and other metadata

    :prog:`metaedit` lets you edit commit messages. With no
    arguments, the current commit message is modified. To edit
    the commit message for a different commit, specify ``-r
    REV``. To edit the commit messages for multiple commits,
    specify ``--batch``.

    By default, :prog:`metaedit` launches your default editor so that
    you can interactively edit the commit message. Specify ``-m`` to
    specify the commit message on the command line.

    You can edit other pieces of commit metadata such as the user or
    date, by specifying ``-u`` or ``-d``, respectively. The expected
    format for the user is 'Full Name <user@example.com>'.


    There is also an automation-friendly JSON input mode which allows
    the caller to provide the mapping between commit and new message
    and username in the following format::

        {
            "<commit_hash>": {
                "message": "<message>",
                "user": "<user>" // optional
            }
        }

    .. note::

        You can specify ``--fold`` to fold multiple revisions into one when the
        given revisions form a linear unbroken chain. However, :prog:`fold` is
        the preferred command for this purpose. See :prog:`help fold` for more
        information.

    .. container:: verbose

     Some examples:

     - Edit the commit message for the current commit::

         @prog@ metaedit

     - Change the username for the current commit::

         @prog@ metaedit --user 'New User <new-email@example.com>'

    """
    cmdutil.checkunfinished(repo, op="amend")

    revs = list(revs)
    revs.extend(opts["rev"])
    if not revs:
        if opts["fold"]:
            raise error.Abort(_("revisions must be specified with --fold"))
        revs = ["."]

    with repo.wlock(), repo.lock():
        revs = scmutil.revrange(repo, revs)
        msgmap = {}  # {node: message}, predefined messages, currently used by --batch
        usermap = {}  # {node: author}, predefined authors, used by --jsoninputfile

        if opts["fold"]:
            root, head = fold._foldcheck(repo, revs)
        else:
            if repo.revs("%ld and public()", revs):
                raise error.Abort(
                    _("cannot edit commit information for public revisions")
                )
            root = head = repo[revs.first()]

        wctx = repo[None]
        p1 = wctx.p1()
        tr = repo.transaction("metaedit")
        newp1 = None
        try:
            commitopts = opts.copy()
            allctx = [repo[r] for r in revs]
            jsoninputfile = None

            if any(
                commitopts.get(name) for name in ["message", "logfile", "reuse_message"]
            ):
                commitopts["edit"] = False
            elif commitopts.get("message_field"):
                if root != head:
                    raise error.Abort(
                        _("--message-field only supports a single commit")
                    )
                commitopts["edit"] = False
                if not commitopts.get("message"):
                    commitopts["message"] = head.description()
            else:
                if opts["fold"]:
                    msgs = [
                        cmdutil.hgprefix(_("This is a fold of %d changesets."))
                        % len(allctx)
                    ]
                    msgs += [
                        _("%s: Commit message of %s.\n\n%s\n")
                        % (
                            identity.tmplprefix(),
                            nodemod.short(c.node()),
                            c.description(),
                        )
                        for c in allctx
                    ]
                else:
                    msgs = [head.description()]
                    jsoninputfile = opts.get("json_input_file")
                    if jsoninputfile:
                        try:
                            if cmdutil.isstdiofilename(jsoninputfile):
                                inputjson = ui.fin.read().decode()
                            else:
                                inputjson = util.readfile(jsoninputfile).decode()
                            msgusermap = json.loads(inputjson)
                        except IOError as inst:
                            raise error.Abort(
                                _("can't read JSON input file '%s': %s")
                                % (jsoninputfile, inst.strerror)
                            )
                        except ValueError as inst:
                            raise error.Abort(
                                _("can't decode JSON input file '%s': %s")
                                % (jsoninputfile, str(inst))
                            )

                        if not isinstance(msgusermap, dict):
                            raise error.Abort(
                                _(
                                    "JSON input is not a dictionary (see --help for input format)"
                                )
                            )

                        try:
                            msgmap = {
                                bin(node): msguser.get("message")
                                for (node, msguser) in msgusermap.items()
                                if "message" in msguser
                            }

                            usermap = {
                                bin(node): msguser.get("user")
                                for (node, msguser) in msgusermap.items()
                                if "user" in msguser
                            }
                        except TypeError:
                            raise error.Abort(_("invalid JSON input"))
                    elif opts["batch"] and len(revs) > 1:
                        msgmap = editmessages(repo, revs)

                commitopts["message"] = "\n".join(msgs)
                commitopts["edit"] = True

            if root == head:
                # fast path: use metarewrite
                replacemap = {}
                # adding commitopts to the revisions to metaedit
                allctxopt = [{"ctx": ctx, "commitopts": commitopts} for ctx in allctx]
                # all descendants that can be safely rewritten
                newunstable = common.newunstable(repo, revs)
                newunstableopt = [
                    {"ctx": ctx} for ctx in [repo[r] for r in newunstable]
                ]
                # we need to edit descendants with the given revisions to not to
                # corrupt the stacks
                if _histediting(repo):
                    ui.note(
                        _(
                            "during histedit, the descendants of "
                            "the edited commit weren't auto-rebased\n"
                        )
                    )
                else:
                    allctxopt += newunstableopt
                # we need topological order for all
                allctxopt = sorted(allctxopt, key=lambda copt: copt["ctx"].rev())

                def _rewritesingle(c, _commitopts):
                    # Predefined message overrides other message editing choices.
                    msg = msgmap.get(c.node())
                    if jsoninputfile:
                        _commitopts["edit"] = False
                    if msg is not None:
                        _commitopts["message"] = msg
                        _commitopts["edit"] = False
                    user = usermap.get(c.node())
                    if user is not None:
                        _commitopts["user"] = user
                    if _commitopts.get("edit", False):
                        msg = "%s: Commit message of changeset %s\n%s" % (
                            identity.tmplprefix(),
                            str(c),
                            c.description(),
                        )
                        _commitopts["message"] = msg
                    bases = [
                        replacemap.get(c.p1().node(), c.p1().node()),
                        replacemap.get(c.p2().node(), c.p2().node()),
                    ]
                    newid, created = common.metarewrite(
                        repo, c, [repo[b] for b in bases], commitopts=_commitopts
                    )
                    if created:
                        replacemap[c.node()] = newid

                for copt in allctxopt:
                    _rewritesingle(
                        copt["ctx"],
                        copt.get(
                            "commitopts", {"date": commitopts.get("date") or None}
                        ),
                    )

                if p1.node() in replacemap:
                    repo.setparents(replacemap[p1.node()])
                if len(replacemap) > 0:
                    mapping = dict(
                        map(
                            lambda oldnew: (oldnew[0], [oldnew[1]]),
                            replacemap.items(),
                        )
                    )
                    templ.setprop("nodereplacements", mapping)
                    scmutil.cleanupnodes(repo, mapping, "metaedit")
                    # TODO: set poroper phase boundaries (affects secret
                    # phase only)
                else:
                    ui.status(_("nothing changed\n"))
                    return 1
            else:
                # slow path: create a new commit
                targetphase = max(c.phase() for c in allctx)

                # TODO: if the author and message are the same, don't create a
                # new hash. Right now we create a new hash because the date can
                # be different.
                newid, created = common.rewrite(
                    repo,
                    root,
                    allctx,
                    head,
                    [root.p1(), root.p2()],
                    commitopts=commitopts,
                    mutop="metaedit",
                )
                if created:
                    if p1.rev() in revs:
                        newp1 = newid
                    phases.retractboundary(repo, tr, targetphase, [newid])
                    mapping = dict([(repo[rev].node(), [newid]) for rev in revs])
                    templ.setprop("nodereplacements", mapping)
                    scmutil.cleanupnodes(repo, mapping, "metaedit")
                else:
                    ui.status(_("nothing changed\n"))
                    return 1
            tr.close()
        finally:
            tr.release()

        if opts["fold"]:
            ui.status(_("%i changesets folded\n") % len(revs))
        if newp1 is not None:
            hg.update(repo, newp1)


def _histediting(repo):
    return repo.localvfs.exists("histedit-state")
