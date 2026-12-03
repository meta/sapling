# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""apply working directory changes to changesets

The absorb extension provides a command to use annotate information to
amend modified chunks into the corresponding non-public changesets.

::

    [absorb]
    # only check 50 recent non-public changesets at most
    maxstacksize = 50
    # make `amend --correlated` a shortcut to the main command
    amendflag = correlated
    # truncate descriptions after 50 characters
    maxdescwidth = 50

    [color]
    absorb.description = yellow
    absorb.node = blue bold
    absorb.path = bold
"""

import bisect
import collections
import contextlib
import functools
import io
import json
from dataclasses import dataclass, field

import bindings
from sapling import (
    cmdutil,
    commands,
    context,
    crecord,
    error,
    extensions,
    hunkpatterns,
    hunkpatternutil,
    identity,
    mdiff,
    node,
    patch,
    registrar,
    rewriteutil,
    scmutil,
    util,
)
from sapling.i18n import _, _n

testedwith = "ships-with-fb-ext"

cmdtable = {}
command = registrar.command(cmdtable)


colortable = {
    "absorb.description": "yellow",
    "absorb.node": "blue bold",
    "absorb.path": "bold",
}

defaultdict = collections.defaultdict


class nullui:
    """blank ui object doing nothing"""

    debugflag = False
    verbose = False
    quiet = True

    def __getitem__(name):
        def nullfunc(*args, **kwds):
            return

        return nullfunc


class emptyfilecontext:
    """minimal filecontext representing an empty file"""

    def data(self):
        return b""

    def node(self):
        return node.nullid


def uniq(lst):
    """list -> list. remove duplicated items without changing the order"""
    seen = set()
    result = []
    for x in lst:
        if x not in seen:
            seen.add(x)
            result.append(x)
    return result


def getdraftstack(headctx, limit=None, immutable=None):
    """(ctx, int?) -> [ctx]. get a linear stack of non-public changesets.

    changesets are sorted in topo order, oldest first.
    return at most limit items, if limit is a positive number.

    merges are considered as non-draft as well. i.e. every commit
    returned has and only has 1 parent.

    immutable, if provided, are considered as non-draft as well.
    """
    ctx = headctx
    repo = ctx.repo()
    immutable_revs = scmutil.revrange(repo, immutable or [])
    result = []
    while not ctx.ispublic() and not ctx.obsolete() and ctx.rev() not in immutable_revs:
        if limit and len(result) >= limit:
            break
        if len(ctx.parents()) > 1:
            break
        result.append(ctx)
        ctx = ctx.p1()
    result.reverse()
    return result


def getfilestack(stack, path, seenfctxs=None):
    """([ctx], str, set) -> [fctx], {ctx: fctx}

    stack is a list of contexts, from old to new. usually they are what
    "getdraftstack" returns.

    follows renames, but not copies.

    seenfctxs is a set of filecontexts that will be considered "immutable".
    they are usually what this function returned in earlier calls, useful
    to avoid issues that a file was "moved" to multiple places and was then
    modified differently, like: "a" was copied to "b", "a" was also copied to
    "c" and then "a" was deleted, then both "b" and "c" were "moved" from "a"
    and we enforce only one of them to be able to affect "a"'s content.

    return an empty list and an empty dict, if the specified path does not
    exist in stack[-1] (the top of the stack).

    otherwise, return a list of de-duplicated filecontexts, and the map to
    convert ctx in the stack to fctx, for possible mutable fctxs. the first item
    of the list would be outside the stack and should be considered immutable.
    the remaining items are within the stack.

    for example, given the following changelog and corresponding filelog
    revisions:

      changelog: 3----4----5----6----7
      filelog:   x    0----1----1----2 (x: no such file yet)

    - if stack = [5, 6, 7], returns ([0, 1, 2], {5: 1, 6: 1, 7: 2})
    - if stack = [3, 4, 5], returns ([e, 0, 1], {4: 0, 5: 1}), where "e" is a
      dummy empty filecontext.
    - if stack = [2], returns ([], {})
    - if stack = [7], returns ([1, 2], {7: 2})
    - if stack = [6, 7], returns ([1, 2], {6: 1, 7: 2}), although {6: 1} can be
      removed, since 1 is immutable.
    """
    assert stack

    if seenfctxs is None:
        seenfctxs = set()

    if path not in stack[-1]:
        return [], {}

    fctxs = []
    fctxmap = {}

    pctx = stack[0].p1()  # the public (immutable) ctx we stop at
    for ctx in reversed(stack):
        if path not in ctx:  # the file is added in the next commit
            pctx = ctx
            break
        fctx = ctx[path]
        fctxs.append(fctx)
        if fctx in seenfctxs:  # treat fctx as the immutable one
            pctx = None  # do not add another immutable fctx
            break
        fctxmap[ctx] = fctx  # only for mutable fctxs
        renamed = fctx.renamed()
        if renamed:
            path = renamed[0]  # follow rename
            if path in ctx:  # but do not follow copy
                pctx = ctx.p1()
                break

    if pctx is not None:  # need an extra immutable fctx
        if path in pctx:
            fctxs.append(pctx[path])
        else:
            fctxs.append(emptyfilecontext())

    fctxs.reverse()
    # note: we rely on a property of hg: filerev is not reused for linear
    # history. i.e. it's impossible to have:
    #   changelog:  4----5----6 (linear, no merges)
    #   filelog:    1----2----1
    #                         ^ reuse filerev (impossible)
    # because parents are part of the hash. if that's not true, we need to
    # remove uniq and find a different way to identify fctxs.
    return uniq(fctxs), fctxmap


def overlaycontext(memworkingcopy, ctx, parents=None, date=None):
    """({path: content}, ctx, (p1node, p2node)?, {}?) -> memctx
    memworkingcopy overrides file contents.
    """
    mctx = context.memctx.mirrorformutation(
        ctx,
        "absorb",
        parents=parents,
        date=date,
    )
    for path, data in memworkingcopy.items():
        fctx = context.overlayfilectx(ctx[path], datafunc=lambda data=data: data)
        mctx[path] = fctx
    return mctx


class filefixupstate:
    """state needed to apply fixups to a single file

    internally, it keeps file contents of several revisions and a linelog.

    the linelog uses odd revision numbers for original contents (fctxs passed
    to __init__), and even revision numbers for fixups, like:

        linelog rev 1: self.fctxs[0] (from an immutable "public" changeset)
        linelog rev 2: fixups made to self.fctxs[0]
        linelog rev 3: self.fctxs[1] (a child of fctxs[0])
        linelog rev 4: fixups made to self.fctxs[1]
        ...

    a typical use is like:

        1. call diffwith, to calculate self.fixups
        2. (optionally), present self.fixups to the user, or change it
        3. call apply, to apply changes
        4. read results from "finalcontents", or call getfinalcontent
    """

    def __init__(self, fctxs, path, ui=None, opts=None):
        """([fctx], ui or None) -> None

        fctxs should be linear, and sorted by topo order - oldest first.
        fctxs[0] will be considered as "immutable" and will not be changed.
        """
        self.fctxs = fctxs
        self.path = path
        self.ui = ui or nullui()
        self.opts = opts or {}

        # following fields are built from fctxs. they exist for perf reason
        self.contents = [f.data() for f in fctxs]
        self.contentlines = list(map(mdiff.splitnewlines, self.contents))
        self.linelog = self._buildlinelog()
        if self.ui.debugflag:
            assert self._checkoutlinelog() == self.contents

        # used for _iscontinuous check
        self.gap_lines = _calculate_gap_lines(self.linelog)
        # {linelog rev: (line ids, {line id: index})}, read while analysing
        # chunks, before any fixup changes the linelog (see _linesat)
        self._linescache = {}

        # following fields will be filled later
        self.chunkstats = [0, 0]  # [adopted, total : int]
        self.chunkresults = []  # [(chunk, fixups, reason they could not be made)]
        self.annotated = []  # [(rev, linenum, pc, deleted)] of the top content
        self.targetlines = []  # [str]
        self.fixups = []  # [(linelog rev, a1, a2, b1, b2)]
        self.finalcontents = []  # [str]
        self.ctxaffected = set()

    def diffwith(self, targetfctx, fm=None, chooser=None, chunks=None):
        """calculate fixups needed by examining the differences between
        self.fctxs[-1] and targetfctx, chunk by chunk.

        targetfctx is the target state we move towards. we may or may not be
        able to get there because not all modified chunks can be amended into
        a non-public fctx unambiguously.

        call this only once, before apply().

        update self.fixups, self.chunkstats, and self.targetlines.

        chooser, if given, picks a destination for each chunk (``absorb
        --to``): None for absorb's usual inference, the file context
        of the commit to amend, or a string explaining why the chunk cannot
        be applied.

        chunks, if given, are the chunks of that difference, (a1, a2, b1, b2)
        in order, as a selection of changes made it, instead of a new diff.
        """
        a = self.contents[-1]
        alines = self.contentlines[-1]
        b = targetfctx.data()
        blines = mdiff.splitnewlines(b)
        self.targetlines = blines

        # [(rev, linenum, pc, deleted)]
        annotated = self.linelog.checkout_lines(self.linelog.max_rev())
        # change the last dummy line to belong to the last actual line
        if len(annotated) > 1:
            annotated[-1] = (annotated[-2][0], annotated[-2][1], *annotated[-1][2:])
        assert len(annotated) == len(alines) + 1
        self.annotated = annotated

        # analyse diff blocks
        if chunks is None:
            chunks = self._alldiffchunks(a, b, alines, blines)
        for chunk in chunks:
            dest = chooser(chunk) if chooser else None
            reason = None
            if dest is None:
                newfixups = self._analysediffchunk(chunk, annotated)
            elif isinstance(dest, str):
                newfixups, reason = [], dest
            else:
                newfixups, reason = self._forcedfixups(chunk, annotated, dest)
            self.chunkresults.append((chunk, newfixups, reason))
            self.chunkstats[0] += bool(newfixups)  # 1 or 0
            self.chunkstats[1] += 1
            self.fixups += newfixups
            if fm is not None:
                self._showchanges(fm, alines, blines, chunk, newfixups)

    def apply(self):
        """apply self.fixups. update self.linelog, self.finalcontents.

        call this only once, before getfinalcontent(), after diffwith().
        """
        max_rev = self.linelog.max_rev()
        for rev, a1, a2, b1, b2 in reversed(self.fixups):
            blines = self.targetlines[b1:b2]
            if self.ui.debugflag:
                idx = (max(rev - 1, 0)) // 2
                self.ui.write(
                    _("%s: chunk %d:%d -> %d lines\n")
                    % (node.short(self.fctxs[idx].node()), a1, a2, len(blines))
                )
            self.linelog = self.linelog.edit_chunk(max_rev, a1, a2, rev, b1, b2)
        if self.opts.get("edit_lines", False):
            self.finalcontents = self._checkoutlinelogwithedits()
        else:
            self.finalcontents = self._checkoutlinelog()

    def getfinalcontent(self, fctx):
        """(fctx) -> str. get modified file content for a given filecontext"""
        idx = self.fctxs.index(fctx)
        return self.finalcontents[idx]

    def _analysediffchunk(self, chunk, annotated):
        """analyse a different chunk and return new fixups found

        return [] if no lines from the chunk can be safely applied.

        the chunk (or lines) cannot be safely applied, if, for example:
          - the modified (deleted) lines belong to a public changeset
            (self.fctxs[0])
          - the chunk is a pure insertion and the adjacent lines (at most 2
            lines) belong to different non-public changesets, or do not belong
            to any non-public changesets.
          - the chunk is modifying lines from different changesets.
            in this case, if the number of lines deleted equals to the number
            of lines added, assume it's a simple 1:1 map (could be wrong).
            otherwise, give up.
          - the chunk is modifying lines from a single non-public changeset,
            but other revisions touch the area as well. i.e. the lines are
            not continuous as seen from the linelog.
        """
        a1, a2, b1, b2 = chunk
        # find involved indexes from annotate result
        involved = annotated[a1:a2]
        if not involved and annotated:  # a1 == a2 and a is not empty
            # pure insertion, check nearby lines. ignore lines belong
            # to the public (first) changeset (i.e. annotated[i][0] == 1)
            involved = [info for info in self._nearby(annotated, a1) if info[0] != 1]
        involvedrevs = list(set(r[0] for r in involved))
        newfixups = []
        if len(involvedrevs) == 1 and self._iscontinuous(a1, a2 - 1):
            # chunk belongs to a single revision
            rev = involvedrevs[0]
            if rev > 1:
                fixuprev = rev + 1
                newfixups.append((fixuprev, a1, a2, b1, b2))
        elif b1 == b2 or (a2 - a1 == b2 - b1 and not self.opts.get("_select")):
            # 1:1 line mapping (a guess, so not for selected changes), or chunk was
            # deleted
            for i in range(a1, a2):
                rev, linenum = annotated[i][:2]
                if rev > 1:
                    if b1 == b2:  # deletion, simply remove that single line
                        nb1 = nb2 = 0
                    else:  # 1:1 line mapping, change the corresponding rev
                        nb1 = b1 + i - a1
                        nb2 = nb1 + 1
                    fixuprev = rev + 1
                    newfixups.append((fixuprev, i, i + 1, nb1, nb2))
        return self._optimizefixups(newfixups)

    @staticmethod
    def _nearby(annotated, a):
        """The annotated lines next to an insertion before line ``a`` of the
        top content: line ``a - 1``, if there is one, and line ``a``.

        ``annotated`` has an entry for each line of the top content and one
        more for its end, which belongs to the last line. A diff chunk never
        starts past the end of the content, so ``a`` is at most the index of
        that last entry: both indexes are always in range, and an insertion
        at the end is next to the last line.
        """
        return [annotated[i] for i in sorted({max(0, a - 1), a})]

    def _forcedfixups(self, chunk, annotated, destfctx):
        """Fixups amending ``chunk`` into ``destfctx``, or ([], reason)"""
        a1, a2, b1, b2 = chunk
        destrev = self.fctxs.index(destfctx) * 2 + 1
        if self._fits(chunk, annotated, destrev):
            return [(destrev + 1, a1, a2, b1, b2)], None
        dest = node.short(destfctx.changectx().node())
        earliest = self._revname(self._earliestdestination(chunk, annotated))
        involved = annotated[a1:a2] or self._nearby(annotated, a1)
        if max(info[0] for info in involved) > destrev:
            reason = _("lines are newer than %s; the earliest valid destination is %s")
        else:
            reason = _(
                "%s or a later commit has other lines among these; the earliest "
                "valid destination is %s"
            )
        return [], reason % (dest, earliest)

    def _fits(self, chunk, annotated, destrev):
        """Whether ``chunk`` can be amended into linelog revision ``destrev``.

        Every line the chunk changes (for an insertion, the lines around it)
        must already exist there, and the lines it changes must be next to
        each other there and in every later commit. Amending lines that are
        apart in a commit also removes the lines between them from that
        commit on: lines a later commit added would be lost, and the removal
        of lines a later commit removed would move into the destination.
        """
        a1, a2 = chunk[:2]
        involved = annotated[a1:a2] or self._nearby(annotated, a1)
        if max(info[0] for info in involved) > destrev:
            return False
        ids = [info[:2] for info in annotated[a1:a2]]
        if len(ids) < 2:
            return True
        top = (len(self.fctxs) - 1) * 2 + 1
        return all(self._adjacent(ids, rev) for rev in range(destrev, top, 2))

    def _adjacent(self, ids, rev):
        """Whether the lines ``ids`` are next to each other, in order, in
        linelog revision ``rev``"""
        lines, index = self._linesat(rev)
        start = index.get(ids[0])
        return start is not None and lines[start : start + len(ids)] == ids

    def _linesat(self, rev):
        """The ``(rev, linenum)`` ids of the lines of linelog revision ``rev``,
        and the index of each"""
        cached = self._linescache.get(rev)
        if cached is None:
            lines = [info[:2] for info in self.linelog.checkout_lines(rev)]
            cached = (lines, {line: i for i, line in enumerate(lines)})
            self._linescache[rev] = cached
        return cached

    def _earliestdestination(self, chunk, annotated):
        """The linelog revision of the earliest commit in the stack that
        ``chunk`` can be amended into. The top of the stack always can.

        A commit fits if the chunk's lines all exist there and are next to
        each other there and in every later commit (see ``_fits``), so the
        commits that fit are the latest ones: walk down from the top until
        one does not.
        """
        top = (len(self.fctxs) - 1) * 2 + 1
        a1, a2 = chunk[:2]
        involved = annotated[a1:a2] or self._nearby(annotated, a1)
        newest = max(info[0] for info in involved)
        ids = [info[:2] for info in annotated[a1:a2]]
        earliest = top
        for rev in range(top - 2, 2, -2):
            if rev < newest or (len(ids) > 1 and not self._adjacent(ids, rev)):
                break
            earliest = rev
        return earliest

    def whynot(self, chunk):
        """Explain why ``chunk`` could not be applied"""
        a1, a2, b1, b2 = chunk
        annotated = self.annotated
        involved = annotated[a1:a2]
        insertion = not involved
        if insertion:
            involved = [info for info in self._nearby(annotated, a1) if info[0] != 1]
            if not involved:
                return _("inserted next to lines from outside the stack")
        revs = sorted({info[0] for info in involved})
        if revs == [1]:
            return _("changes lines from outside the stack")
        hint = _("; use --to %s") % self._revname(
            self._earliestdestination(chunk, annotated)
        )
        if len(revs) > 1:
            names = [self._revname(rev) for rev in revs if rev > 1]
            if 1 in revs:
                names.append(_("outside the stack"))
            names = ", ".join(names)
            if insertion:
                return (
                    _("inserted between lines from different commits (%s)") % names
                    + hint
                )
            return _("changes lines from several commits (%s)") % names + hint
        return _("other commits also changed these lines") + hint

    def _revname(self, rev):
        return node.short(self.fctxs[(rev - 1) // 2].changectx().node())

    @staticmethod
    def _alldiffchunks(a, b, alines, blines):
        """like mdiff.allblocks, but only care about differences"""
        blocks = mdiff.allblocks(a, b, lines1=alines, lines2=blines)
        for chunk, btype in blocks:
            if btype != "!":
                continue
            yield chunk

    def _buildlinelog(self):
        """calculate the initial linelog based on self.content{,line}s.
        this is similar to running a partial "annotate".
        """
        llog = bindings.linelog.IntLineLog()
        a, alines = b"", []
        for i in range(len(self.contents)):
            b, blines = self.contents[i], self.contentlines[i]
            # see filefixupstate docstring for linelog revs used here
            prev_rev = llog.max_rev()
            llrev = i * 2 + 1
            assert llrev > prev_rev
            fixup_rev = llrev + 1
            llog = llog.with_dag_edge(prev_rev, llrev).with_dag_edge(llrev, fixup_rev)
            chunks = self._alldiffchunks(a, b, alines, blines)
            for a1, a2, b1, b2 in reversed(list(chunks)):
                llog = llog.edit_chunk(llrev, a1, a2, llrev, b1, b2)
            a, alines = b, blines
        return llog

    def _checkoutlinelog(self):
        """() -> [str]. check out file contents from linelog"""
        contents = []
        for i in range(len(self.contents)):
            rev = (i + 1) * 2
            annotated = self.linelog.checkout_lines(rev)[:-1]
            content = b"".join(map(self._getline, annotated))
            contents.append(content)
        return contents

    def _checkoutlinelogwithedits(self):
        """() -> [str]. prompt all lines for edit"""
        max_rev = self.linelog.max_rev()
        # discard the "end" line
        alllines = self.linelog.checkout_revs_lines(
            self.linelog.nanodag().ancestors(max_rev)
        )[:-1]
        # header
        editortext = _(
            '{0}: editing {1}\n{0}: "y" means the line to the right '
            "exists in the changeset to the top\n{0}:\n"
        ).format(identity.tmplprefix(), self.fctxs[-1].path())
        # [(idx, fctx)]. hide the dummy emptyfilecontext
        visiblefctxs = [
            (i, f)
            for i, f in enumerate(self.fctxs)
            if not isinstance(f, emptyfilecontext)
        ]
        for i, (j, f) in enumerate(visiblefctxs):
            editortext += _("%s: %s/%s %s %s\n") % (
                identity.tmplprefix(),
                "|" * i,
                "-" * (len(visiblefctxs) - i + 1),
                node.short(f.node()),
                f.description().split("\n", 1)[0],
            )
        editortext += _("%s: %s\n") % (identity.tmplprefix(), "|" * len(visiblefctxs))
        # figure out the lifetime of a line, this is relatively inefficient,
        # but probably fine
        lineset = defaultdict(lambda: set())  # {(llrev, linenum): {llrev}}
        for i, f in visiblefctxs:
            annotated = self.linelog.checkout_lines((i + 1) * 2)
            for info in annotated:
                l = tuple(info[:2])
                lineset[l].add(i)
        # append lines
        for info in alllines:
            l = tuple(info[:2])
            editortext += "    %s : %s" % (
                "".join([("y" if i in lineset[l] else " ") for i, _f in visiblefctxs]),
                self._getline(l).decode(),
            )
        # run editor
        editedtext = self.ui.edit(editortext, "", action="absorb")
        if not editedtext:
            raise error.Abort(_("empty editor text"))
        # parse edited result
        contents = [b"" for i in self.fctxs]
        leftpadpos = 4
        colonpos = leftpadpos + len(visiblefctxs) + 1
        for l in editedtext.splitlines(True):
            if l.startswith(f"{identity.tmplprefix()}:"):
                continue
            if l[colonpos - 1 : colonpos + 2] != " : ":
                raise error.Abort(_("malformed line: %s") % l)
            linecontent = l[colonpos + 2 :].encode()
            for i, ch in enumerate(l[leftpadpos : colonpos - 1]):
                if ch == "y":
                    contents[visiblefctxs[i][0]] += linecontent
        # chunkstats is hard to calculate if anything changes, therefore
        # set them to just a simple value (1, 1).
        if editedtext != editortext:
            self.chunkstats = [1, 1]
        return contents

    def _getline(self, lineinfo):
        """((rev, linenum)) -> str. convert rev+line number to line content"""
        rev, linenum = lineinfo[:2]
        if rev & 1:  # odd: original line taken from fctxs
            return self.contentlines[rev // 2][linenum]
        else:  # even: fixup line from targetfctx
            return self.targetlines[linenum]

    def _iscontinuous(self, a1, a2):
        """(a1, a2 : int) -> bool

        check if these lines are continuous. i.e. no other insertions or
        deletions (from other revisions) among these lines.
        """
        if a1 >= a2:
            return True
        gap_index = bisect.bisect_left(self.gap_lines, a1)
        if gap_index >= len(self.gap_lines):
            return True
        gap = self.gap_lines[gap_index]
        return gap >= a2

    def _optimizefixups(self, fixups):
        """[(rev, a1, a2, b1, b2)] -> [(rev, a1, a2, b1, b2)].
        merge adjacent fixups to make them less fragmented.
        """
        result = []
        pcurrentchunk = [[-1, -1, -1, -1, -1]]

        def pushchunk():
            if pcurrentchunk[0][0] != -1:
                result.append(tuple(pcurrentchunk[0]))

        for i, chunk in enumerate(fixups):
            rev, a1, a2, b1, b2 = chunk
            lastrev = pcurrentchunk[0][0]
            lasta2 = pcurrentchunk[0][2]
            lastb2 = pcurrentchunk[0][4]
            if (
                a1 == lasta2
                and b1 == lastb2
                and rev == lastrev
                and self._iscontinuous(max(a1 - 1, 0), a1)
            ):
                # merge into currentchunk
                pcurrentchunk[0][2] = a2
                pcurrentchunk[0][4] = b2
            else:
                pushchunk()
                pcurrentchunk[0] = list(chunk)
        pushchunk()
        return result

    def _showchanges(self, fm, alines, blines, chunk, fixups):
        def trim(line):
            if line.endswith(b"\n"):
                line = line[:-1]
            return line

        # this is not optimized for perf but _showchanges only gets executed
        # with an extra command-line flag.
        a1, a2, b1, b2 = chunk
        aidxs, bidxs = [0] * (a2 - a1), [0] * (b2 - b1)
        for idx, fa1, fa2, fb1, fb2 in fixups:
            for i in range(fa1, fa2):
                aidxs[i - a1] = (max(idx, 1) - 1) // 2
            for i in range(fb1, fb2):
                bidxs[i - b1] = (max(idx, 1) - 1) // 2

        fm.startitem()
        fm.write(
            "hunk",
            "        %s\n",
            "@@ -%d,%d +%d,%d @@" % (a1, a2 - a1, b1, b2 - b1),
            label="diff.hunk",
        )
        fm.data(path=self.path, linetype="hunk")

        def writeline(idx, diffchar, line, linetype, linelabel):
            fm.startitem()
            node = ""
            if idx:
                ctx = self.fctxs[idx].changectx()
                fm.context(ctx=ctx)
                node = ctx.hex()
                self.ctxaffected.add(ctx)
            fm.write("node", "%-7.7s ", node, label="absorb.node")
            fm.writebytes(
                "diffchar " + linetype, b"%s%s\n", diffchar, line, label=linelabel
            )
            fm.data(path=self.path, linetype=linetype)

        for i in range(a1, a2):
            writeline(aidxs[i - a1], b"-", trim(alines[i]), "deleted", "diff.deleted")
        for i in range(b1, b2):
            writeline(bidxs[i - b1], b"+", trim(blines[i]), "inserted", "diff.inserted")


class fixupstate:
    """state needed to run absorb

    internally, it keeps paths and filefixupstates.

    a typical use is like filefixupstates:

        1. call diffwith, to calculate fixups
        2. (optionally), present fixups to the user, or edit fixups
        3. call apply, to apply changes to memory
        4. call commit, to commit changes to hg database
    """

    def __init__(self, stack, ui=None, opts=None):
        """([ctx], ui or None) -> None

        stack: should be linear, and sorted by topo order - oldest first.
        all commits in stack are considered mutable.
        """
        assert stack
        self.ui = ui or nullui()
        self.opts = opts or {}
        self.stack = stack
        self.repo = stack[-1].repo()
        self.checkoutidentifier = self.repo.dirstate.checkoutidentifier

        # following fields will be filled later
        self.paths = []  # [str]
        self.status = None  # ctx.status output
        self.fctxmap = {}  # {path: {ctx: fctx}}
        self.fixupmap = {}  # {path: filefixupstate}
        self.replacemap = {}  # {oldnode: newnode or None}
        self.finalnode = None  # head after all fixups
        self.ctxaffected = set()  # ctx that will be absorbed into
        # absorb --to: {path: chooser(chunk, ctx2fctx)}
        self.choosers = {}
        # hunk patterns: {path: the selected changes' chunks}
        self.chunks = {}

    def diffwith(self, targetctx, match=None, fm=None):
        """diff and prepare fixups. update self.fixupmap, self.paths"""
        # only care about modified files
        self.status = self.stack[-1].status(targetctx, match)
        self.paths = []
        # but if --edit-lines is used, the user may want to edit files
        # even if they are not modified
        editopt = self.opts.get("edit_lines")
        if not self.status.modified and editopt and match:
            interestingpaths = match.files()
        else:
            interestingpaths = self.status.modified
        # prepare the filefixupstate
        seenfctxs = set()
        # sorting is necessary to eliminate ambiguity for the "double move"
        # case: "hg cp A B; hg cp A C; hg rm A", then only "B" can affect "A".
        for path in sorted(interestingpaths):
            if self.ui.debugflag:
                self.ui.write(_("calculating fixups for %s\n") % path)
            targetfctx = targetctx[path]
            fctxs, ctx2fctx = getfilestack(self.stack, path, seenfctxs)
            # ignore symbolic links or binary, or unchanged files
            if any(
                f.islink() or util.binary(f.data())
                for f in [targetfctx] + fctxs
                if not isinstance(f, emptyfilecontext)
            ):
                continue
            if targetfctx.data() == fctxs[-1].data() and not editopt:
                continue
            seenfctxs.update(fctxs[1:])
            self.fctxmap[path] = ctx2fctx
            fstate = filefixupstate(fctxs, path, ui=self.ui, opts=self.opts)
            if fm is not None:
                fm.startitem()
                fm.plain("showing changes for ")
                fm.write("path", "%s\n", path, label="absorb.path")
                fm.data(linetype="path")
            chooser = self.choosers.get(path)
            if chooser is not None:
                chooser = functools.partial(chooser, ctx2fctx=ctx2fctx)
            fstate.diffwith(
                targetfctx, fm, chooser=chooser, chunks=self.chunks.get(path)
            )
            self.fixupmap[path] = fstate
            self.paths.append(path)
            self.ctxaffected.update(fstate.ctxaffected)

    def apply(self):
        """apply fixups to individual filefixupstates"""
        for path, state in self.fixupmap.items():
            if self.ui.debugflag:
                self.ui.write(_("applying fixups to %s\n") % path)
            state.apply()

    @property
    def chunkstats(self):
        """-> {path: chunkstats}. collect chunkstats from filefixupstates"""
        return dict((path, state.chunkstats) for path, state in self.fixupmap.items())

    def commit(self):
        """commit changes. update self.finalnode, self.replacemap"""
        with self.repo.wlock(), self.repo.lock():
            with self.repo.transaction("absorb"):
                self._commitstack()
                replacements = {
                    old: [new] if new else [] for old, new in self.replacemap.items()
                }
                moves = scmutil.cleanupnodes(self.repo, replacements, "absorb")
                newwd = moves.get(self.repo["."].node())
                if newwd is not None:
                    self._moveworkingdirectoryparent(newwd)
        return self.finalnode

    def printchunkstats(self):
        """print things like '1 of 2 chunk(s) applied'"""
        ui = self.ui
        chunkstats = self.chunkstats
        if ui.verbose:
            # chunkstats for each file
            for path, stat in chunkstats.items():
                if stat[0]:
                    ui.write(
                        _n(
                            "%s: %d of %d chunk applied\n",
                            "%s: %d of %d chunks applied\n",
                            stat[1],
                        )
                        % (path, stat[0], stat[1])
                    )
        elif not ui.quiet:
            # a summary for all files
            stats = chunkstats.values()
            applied, total = (sum(s[i] for s in stats) for i in (0, 1))
            if applied == 0:
                ui.write(_("nothing applied\n"))
            else:
                ui.write(
                    _n("%d of %d chunk applied\n", "%d of %d chunks applied\n", total)
                    % (applied, total)
                )

    def _commitstack(self):
        """make new commits. update self.finalnode, self.replacemap.
        it is split from "commit" to avoid too much indentation.
        """
        # last node (20-char) committed by us
        lastcommitted = None
        # p1 which overrides the parent of the next commit, "None" means use
        # the original parent unchanged
        nextp1 = None
        for ctx in self.stack:
            memworkingcopy = self._getnewfilecontents(ctx)
            if not memworkingcopy and not lastcommitted:
                # nothing changed, nothing committed
                nextp1 = ctx
                continue
            msg = ""
            if self._willbecomenoop(memworkingcopy, ctx, nextp1):
                # changeset is no longer necessary
                self.replacemap[ctx.node()] = None
                msg = _("became empty and was dropped")
            else:
                # changeset needs re-commit
                nodestr = self._commitsingle(memworkingcopy, ctx, p1=nextp1)
                lastcommitted = self.repo[nodestr]
                nextp1 = lastcommitted
                self.replacemap[ctx.node()] = lastcommitted.node()
                if memworkingcopy:
                    msg = _("%d file(s) changed, became %s") % (
                        len(memworkingcopy),
                        self._ctx2str(lastcommitted),
                    )
                else:
                    msg = _("became %s") % self._ctx2str(lastcommitted)
            if self.ui.verbose and msg:
                self.ui.write(_("%s: %s\n") % (self._ctx2str(ctx), msg))
        self.finalnode = lastcommitted and lastcommitted.node()

    def _ctx2str(self, ctx):
        if self.ui.debugflag:
            return ctx.hex()
        else:
            return node.short(ctx.node())

    def _getnewfilecontents(self, ctx):
        """(ctx) -> {path: str}

        fetch file contents from filefixupstates.
        return the working copy overrides - files different from ctx.
        """
        result = {}
        for path in self.paths:
            ctx2fctx = self.fctxmap[path]  # {ctx: fctx}
            if ctx not in ctx2fctx:
                continue
            fctx = ctx2fctx[ctx]
            content = fctx.data()
            newcontent = self.fixupmap[path].getfinalcontent(fctx)
            if content != newcontent:
                result[fctx.path()] = newcontent
        return result

    def _moveworkingdirectoryparent(self, node):
        dirstate = self.repo.dirstate
        ctx = self.repo[node]
        with dirstate.parentchange():
            dirstate.rebuild(node, ctx.manifest(), self.paths, exact=True)

    @staticmethod
    def _willbecomenoop(memworkingcopy, ctx, pctx=None):
        """({path: content}, ctx, ctx) -> bool. test if a commit will be noop

        if it will become an empty commit (does not change anything, after the
        memworkingcopy overrides), return True. otherwise return False.
        """
        if not pctx:
            parents = ctx.parents()
            if len(parents) != 1:
                return False
            pctx = parents[0]
        # ctx changes more files (not a subset of memworkingcopy)
        if not set(ctx.files()).issubset(set(memworkingcopy.keys())):
            return False
        for path, content in memworkingcopy.items():
            if path not in pctx or path not in ctx:
                return False
            fctx = ctx[path]
            pfctx = pctx[path]
            if pfctx.flags() != fctx.flags():
                return False
            if pfctx.data() != content:
                return False
        return True

    def _commitsingle(self, memworkingcopy, ctx, p1=None):
        """(ctx, {path: content}, node) -> node. make a single commit

        the commit is a clone from ctx, with a (optionally) different p1, and
        different file contents replaced by memworkingcopy.
        """
        parents = p1 and [self.repo[p1]]

        mctx = overlaycontext(
            memworkingcopy,
            ctx,
            parents,
            date=self.opts["date"],
        )
        # preserve phase
        with mctx.repo().ui.configoverride({("phases", "new-commit"): ctx.phase()}):
            return mctx.commit()


def _parsechunk(hunk):
    """(crecord.uihunk or patch.recordhunk) -> (path, (a1, a2, [bline]))"""
    if type(hunk) not in (crecord.uihunk, patch.recordhunk):
        return None, None
    path = hunk.header.filename()
    a1 = hunk.fromline + len(hunk.before) - 1
    # remove before and after context
    hunk.before = hunk.after = []
    buf = io.BytesIO()
    hunk.write(buf)
    patchlines = mdiff.splitnewlines(buf.getvalue())
    # hunk.prettystr() will update hunk.removed
    a2 = a1 + hunk.removed
    blines = [l[1:] for l in patchlines[1:] if l[0:1] != b"-"]
    return path, (a1, a2, blines)


def overlaydiffcontext(ctx, chunks):
    """(ctx, [crecord.uihunk]) -> memctx

    return a memctx with some [1] patches (chunks) applied to ctx.
    [1]: modifications are handled. renames, mode changes, etc. are ignored.
    """
    # sadly the applying-patch logic is hardly reusable, and messy:
    # 1. the core logic "_applydiff" is too heavy - it writes .rej files, it
    #    needs a file stream of a patch and will re-parse it, while we have
    #    structured hunk objects at hand.
    # 2. a lot of different implementations about "chunk" (patch.hunk,
    #    patch.recordhunk, crecord.uihunk)
    # as we only care about applying changes to modified files, no mode
    # change, no binary diff, and no renames, it's probably okay to
    # re-invent the logic using much simpler code here.
    memworkingcopy = {}  # {path: content}
    patchmap = defaultdict(lambda: [])  # {path: [(a1, a2, [bline])]}
    for path, info in map(_parsechunk, chunks):
        if not path or not info:
            continue
        patchmap[path].append(info)
    for path, patches in patchmap.items():
        if path not in ctx or not patches:
            continue
        patches.sort(reverse=True)
        lines = mdiff.splitnewlines(ctx[path].data())
        for a1, a2, blines in patches:
            lines[a1:a2] = blines
        memworkingcopy[path] = b"".join(lines)
    return overlaycontext(memworkingcopy, ctx)


def _preparestack(ui, repo, stack, opts):
    """Check that absorb can run, and return the stack it changes: ``stack``,
    or by default the draft stack up to the working copy parent. Parses
    ``opts["date"]`` in place."""
    cmdutil.checkunfinished(repo)
    if stack is None:
        limit = ui.configint("absorb", "maxstacksize", 50)
        stack = getdraftstack(repo["."], limit, opts.get("immutable"))
        if limit and len(stack) >= limit:
            ui.warn(
                _("absorb: only the recent %d changesets will be analysed\n") % limit
            )
    if not stack:
        raise error.Abort(_("no changeset to change"))
    date = opts.get("date")
    opts["date"] = util.parsedate(date) if date else None
    return stack


def absorb(ui, repo, stack=None, targetctx=None, pats=None, opts=None):
    """pick fixup chunks from targetctx, apply them to stack.

    if targetctx is None, the working copy context will be used.
    if stack is None, the current draft stack will be used.
    return fixupstate.
    """
    if opts is None:
        opts = {}
    stack = _preparestack(ui, repo, stack, opts)
    if targetctx is None:  # default to working copy
        targetctx = repo[None]
    if pats is None:
        pats = ()

    state = fixupstate(stack, ui=ui, opts=opts)
    matcher = scmutil.match(targetctx, pats, opts)
    if opts.get("interactive"):
        diff = patch.diff(repo, stack[-1], targetctx, matcher)
        origchunks = patch.parsepatch(diff)
        chunks = cmdutil.recordfilter(ui, origchunks)[0]
        targetctx = overlaydiffcontext(stack[-1], chunks)
    fm = None
    if not (ui.quiet and opts.get("apply_changes")) and not opts.get("edit_lines"):
        fm = ui.formatter("absorb", opts)
    state.diffwith(targetctx, matcher, fm)
    if fm is not None and state.ctxaffected:
        fm.startitem()
        count = len(state.ctxaffected)
        fm.write(
            "count",
            _n("\n%d changeset affected\n", "\n%d changesets affected\n", count),
            count,
        )
        fm.data(linetype="summary")
        for ctx in reversed(stack):
            if ctx not in state.ctxaffected:
                continue
            fm.startitem()
            fm.context(ctx=ctx)
            fm.data(linetype="changeset")
            fm.write("node", "%-7.7s ", ctx.hex(), label="absorb.node")
            descfirstline = ctx.description().splitlines()[0]
            fm.write("descfirstline", "%s\n", descfirstline, label="absorb.description")
        fm.end()
    if not opts.get("edit_lines") and not any(
        f.fixups for f in state.fixupmap.values()
    ):
        ui.write(_("nothing to absorb\n"))
    elif not opts.get("dry_run"):
        if not opts.get("apply_changes"):
            if ui.promptchoice("apply changes (yn)? $$ &Yes $$ &No", default=0):
                raise error.Abort(_("absorb cancelled\n"))
        state.apply()
        state.commit()
        state.printchunkstats()
    return state


@dataclass
class _Entry:
    """What became of one selected change, for ``absorb``'s report"""

    label: str
    path: str
    added: int | None = None
    removed: int | None = None
    # (removed line indexes, insertion points) in the working copy parent,
    # for a change absorb can move
    positions: tuple | None = None
    # The change's runs of lines there, as (first, end, its first added row
    # in the block, lines added)
    spans: list = field(default_factory=list)
    applied: list = field(default_factory=list)
    # The commits the change went into that became empty and were dropped
    dropped: list = field(default_factory=list)
    reason: str | None = None
    fstate: object = None
    # The commit to absorb into (``--to``), or None to infer it
    dest: object = None


def absorbhunkpatterns(ui, repo, pats, opts):
    """Implement ``absorb`` with hunk patterns, ``--to`` or ``--plan``:
    absorb only the selected changes.

    Selected changes absorb cannot place cleanly are left in the working
    copy, and every selected change is reported with where it went or why it
    did not. Unlike plain absorb, a change touching lines from several
    commits is never split line by line by guessing.
    """
    hunkpatternutil.rejectopts(
        opts,
        ("edit_lines", "interactive"),
        _("%s cannot be used with hunk patterns, --to or --plan"),
    )
    groups, tos = _parseparts(ui, pats, opts)
    patterns = [pattern for group in groups for pattern in group]

    with repo.wlock(), repo.lock():
        # As rewriteutil.precheck does for other commands: the rewritten
        # commits would lose the merge's second parent.
        if len(repo.working_parent_nodes()) > 1:
            raise error.Abort(_("cannot absorb while merging"))
        stack = _preparestack(ui, repo, None, opts)
        resolved = {
            to: _resolvedestination(repo, stack, to) for to in dict.fromkeys(tos)
        }
        dests = [resolved[to] for to in tos]
        wctx = repo[None]
        p1 = wctx.p1()
        match = scmutil.match(wctx, [pattern.path for pattern in patterns], opts)
        changes = hunkpatternutil.selectable(ui, repo, p1, wctx, match)
        parts = hunkpatterns.selectparts(
            changes, groups, hunkpatternutil.filematcher(wctx)
        )
        entries = []
        for dest, partentries in zip(dests, _selectedentries(changes, parts)):
            for entry in partentries:
                entry.dest = dest
            entries += partentries
        selection = hunkpatterns.Selection(set().union(*(p.units for p in parts)))
        state = _analyseselected(ui, repo, stack, changes, selection, entries, opts)
        applied = any(entry.applied for entry in entries)
        if applied and not opts.get("dry_run"):
            ui.metrics.inc("absorb.hunkpatterns", 1)
            jsonreport = opts.get("template") == "json"
            committed = False
            try:
                # Keep standard output for the JSON report alone.
                with _outputtostderr(repo.ui if jsonreport else None):
                    descendants = _outsidedescendants(repo, stack)
                    state.apply()
                    state.commit()
                    _usecommitted(repo, state, entries)
                    committed = True
                    if not jsonreport:
                        _report(ui, entries, opts)
                    if descendants:
                        rewriteutil.restackdescendants(
                            ui, repo, stack[-1].node(), descendants, "absorb"
                        )
            finally:
                # The commits are rewritten even if restacking fails.
                if jsonreport and committed:
                    _report(ui, entries, opts)
        else:
            _report(ui, entries, opts)
    return 0 if applied else 1


def _selectedentries(changes, parts):
    """For each of ``parts``, which select distinct changes, a report entry
    for each change block it selects, and one for each file whose changes
    absorb cannot move. The entries of blocks absorb can move have
    ``positions``, so absorb's own chunks can be mapped back to them.

    One pass over the selected blocks finds every part's entries, so the
    work does not grow with the number of parts times the number of blocks.
    A block whose rows several parts select gives each of them an entry."""
    owner = {unit: k for k, part in enumerate(parts) for unit in part.units}
    entries = [[] for _part in parts]
    unmovable = set()
    selection = hunkpatterns.Selection(set(owner))
    for header, block, _rows in changes.selectedblocks(selection):
        path = header.filename()
        partrows = {}
        for unit in block.units():
            if unit in owner:
                partrows.setdefault(owner[unit], set()).add(unit[1])
        movable = not (
            isinstance(block, hunkpatterns.WholeFile)
            or hunkpatterns.filestatus(header)[0] == "A"
        )
        for k, rows in sorted(partrows.items()):
            if movable:
                whole = None in rows or len(rows) == block.rows
                entries[k].append(_blockentry(block, None if whole else rows))
            elif (k, path) not in unmovable:
                unmovable.add((k, path))
                reason = _(
                    "absorb only moves edits to existing text files; use amend --to"
                )
                entries[k].append(_Entry(label=path, path=path, reason=reason))
    return entries


def _blockentry(block, rows):
    removed, added = len(block.removed), len(block.added)
    if rows is None:
        deleted = list(range(block.old, block.old + removed))
        inserted = [block.old + removed] * added
        spans = [(block.old, block.old + removed, 0, added)]
    else:
        deleted = [block.old + row for row in sorted(rows) if row < removed]
        inserted = [
            block.old + min(row, removed) for row in sorted(rows) if row < added
        ]
        spans = _rowspans(block, rows)
    return _Entry(
        block.location(rows),
        block.path,
        len(inserted),
        len(deleted),
        positions=(deleted, inserted),
        spans=spans,
    )


def _rowspans(block, rows):
    """The runs of rows ``rows`` of a paired block: ``(first, end, first row,
    lines added)``, with the lines they change in the old content.

    The rows of a block that only adds lines all go in at one place, so each
    run keeps its first row, which orders it among the others there.

    >>> from sapling import patch
    >>> def block(*lines):
    ...     return hunkpatterns.Block("f", patch.recordhunk(None, 3, 3, "", [b" x\\n"],
    ...         [b"%s\\n" % l.encode() for l in lines], []))
    >>> _rowspans(block("-a", "-b", "-c", "+A", "+B", "+C"), {0, 1, 2})
    [(3, 6, 0, 3)]
    >>> _rowspans(block("-a", "-b", "-c", "+A", "+B", "+C"), {0, 2})
    [(3, 4, 0, 1), (5, 6, 2, 1)]
    >>> _rowspans(block("+A", "+B", "+C"), {0, 2}), _rowspans(block("-a", "-b"), {1})
    ([(3, 3, 0, 1), (3, 3, 2, 1)], [(4, 5, 1, 0)])
    """
    runs = []  # [first row, end row)
    for row in sorted(rows):
        if runs and runs[-1][1] == row:
            runs[-1][1] = row + 1
        else:
            runs.append([row, row + 1])
    if not block.removed:
        return [(block.old, block.old, first, end - first) for first, end in runs]
    # Each row removes a line, and in a block that also adds lines, adds one.
    count = 1 if block.added else 0
    return [
        (block.old + first, block.old + end, first, (end - first) * count)
        for first, end in runs
    ]


def _analyseselected(ui, repo, stack, changes, selection, entries, opts):
    """Run absorb's analysis with only the selected changes absorb can move
    applied, and fill in each entry's outcome. Return the fixupstate, or
    None if there is nothing to analyse."""
    movable = [entry for entry in entries if entry.positions is not None]
    if not movable:
        return None
    paths = {entry.path for entry in movable}
    units = {
        unit
        for header in changes.headers
        if header.filename() in paths
        for unit in changes.units(header)
    }
    target = cmdutil.applyselected(
        ui,
        repo,
        changes.patch(hunkpatterns.Selection(units & selection.units)),
        stack[-1],
        quiet=True,
    )
    state = fixupstate(stack, ui=ui, opts={**opts, "_select": True})
    groups = _bypath(movable)
    indexes = {}
    for path, pathentries in groups.items():
        state.chunks[path], indexes[path] = _selectedchunks(pathentries)
    if any(entry.dest is not None for entry in movable):
        for path, pathentries in groups.items():
            state.choosers[path] = _chooser(pathentries, indexes[path])
    state.diffwith(target, scmutil.matchfiles(repo, sorted(paths)))
    for path, pathentries in groups.items():
        fstate = state.fixupmap.get(path)
        results = [[] for _entry in pathentries]
        if fstate is not None:
            results = _matchchunks(
                path, pathentries, fstate.chunkresults, indexes[path]
            )
        for entry, entryresults in zip(pathentries, results):
            entry.fstate = fstate
            _settleentry(entry, entryresults)
    return state


def _bypath(entries):
    """``entries`` grouped by path, in order"""
    groups = {}
    for entry in entries:
        groups.setdefault(entry.path, []).append(entry)
    return groups


def _selectedchunks(entries):
    """The chunks ``(a1, a2, b1, b2)`` of one file's selected changes, in
    order, where the selection put them, and a function giving the indexes in
    ``entries`` of the entry each chunk is from.

    Absorb analyses these chunks instead of diffing the selected content,
    which could put a change elsewhere among identical lines. Runs of added
    rows that go in at one place keep the order of their rows, as the
    selected content has them, whichever entry they are from:

    >>> entries = [_Entry("a", "f", spans=[(4, 4, 0, 1)]),
    ...            _Entry("b", "f", spans=[(0, 1, 0, 0)])]
    >>> chunks, within = _selectedchunks(entries)
    >>> chunks, [within(c) for c in chunks], within((9, 9, 9, 9))
    ([(0, 1, 0, 0), (4, 4, 3, 4)], [[1], [0]], [])
    >>> entries = [_Entry("a", "f", spans=[(2, 2, 1, 1)]),
    ...            _Entry("b", "f", spans=[(2, 2, 0, 1), (2, 2, 2, 1)])]
    >>> chunks, within = _selectedchunks(entries)
    >>> chunks, [within(c) for c in chunks]
    ([(2, 2, 2, 3), (2, 2, 3, 4), (2, 2, 4, 5)], [[1], [0], [1]])
    """
    ordered = sorted(
        (span, k) for k, entry in enumerate(entries) for span in entry.spans
    )
    chunks = []
    owners = {}
    delta = 0
    for (a1, a2, _row, added), k in ordered:
        chunk = (a1, a2, a1 + delta, a1 + delta + added)
        delta += added - (a2 - a1)
        chunks.append(chunk)
        owners[chunk] = k

    def within(chunk):
        return [owners[chunk]] if chunk in owners else []

    return chunks, within


def _matchchunks(path, entries, chunkresults, within):
    """The results of absorb's chunks of ``path`` that contain each entry's
    lines, given ``within`` (see ``_selectedchunks``).

    Each chunk is from one entry. If a chunk or an entry is left unmatched,
    nothing could report its outcome, so this aborts.

    >>> entries = [_Entry("a", "f", spans=[(0, 1, 0, 1)]),
    ...            _Entry("b", "f", spans=[(5, 5, 0, 1)])]
    >>> chunks, within = _selectedchunks(entries)
    >>> chunks = [(chunk, []) for chunk in chunks]
    >>> [[r[0] for r in rs] for rs in _matchchunks("f", entries, chunks, within)]
    [[(0, 1, 0, 1)], [(5, 5, 5, 6)]]
    >>> _matchchunks("f", entries, chunks[:1], within)
    Traceback (most recent call last):
      ...
    sapling.error.Abort: cannot match absorb's changes to f with the selected changes
    >>> _matchchunks("f", entries, chunks + [((3, 4, 3, 4), [])], within)
    Traceback (most recent call last):
      ...
    sapling.error.Abort: cannot match absorb's changes to f with the selected changes
    """
    results = [[] for _entry in entries]
    unmatched = False
    for result in chunkresults:
        hits = within(result[0])
        unmatched = unmatched or not hits
        for k in hits:
            results[k].append(result)
    if unmatched or not all(results):
        raise error.Abort(
            _("cannot match absorb's changes to %s with the selected changes") % path,
            hint=_("select its changes with other patterns, or absorb it whole"),
        )
    return results


def _parseparts(ui, pats, opts):
    """The file patterns of each group of selected changes, and the commit
    each group goes into (``inferred`` or a revision): one group from the
    arguments and ``--to``, or the parts of ``--plan``"""
    planpath = opts.get("plan")
    if planpath:
        if pats or opts.get("to"):
            raise error.Abort(
                _("give file patterns and --to in the plan or as arguments, not both")
            )
        plan = hunkpatterns.readplan(ui, planpath, "absorb", keys=("to",))
        return [part.patterns for part in plan.parts], [
            part.to or "inferred" for part in plan.parts
        ]
    patterns = hunkpatterns.parseall(pats)
    hunkpatterns.rejectcontent(patterns, "absorb")
    return [patterns], [opts.get("to") or "inferred"]


def _resolvedestination(repo, stack, to):
    if to == "inferred":
        return None
    ctx = scmutil.revsingle(repo, to)
    for stackctx in stack:
        if stackctx.node() == ctx.node():
            return stackctx
    raise error.Abort(
        _("--to %s is not in the stack absorb can change") % to,
        hint=_(
            "use a draft commit between the stack base and the working copy "
            "parent, or 'inferred'"
        ),
    )


def _chooser(entries, within):
    """Pick the destination of each absorb chunk of one file: that of the
    entry it is from, which ``within`` gives (see ``_selectedchunks``)"""

    def choose(chunk, ctx2fctx):
        dest = next((entries[k].dest for k in within(chunk)), None)
        if dest is None:
            return None
        fctx = ctx2fctx.get(dest)
        if fctx is None:
            return _("%s does not have this file") % dest
        return fctx

    return choose


def _settleentry(entry, results):
    """Fill in where the entry's lines went, or why they did not, from the
    results of absorb's chunks that contain them"""
    fstate = entry.fstate
    if fstate is None:
        entry.reason = _("absorb does not move changes to symlinks or binary files")
        return
    reasons = []
    for chunk, fixups, reason in results:
        if not fixups:
            reasons.append(reason or fstate.whynot(chunk))
            continue
        for rev, *_rest in fixups:
            ctx = fstate.fctxs[(rev - 1) // 2].changectx()
            if ctx not in entry.applied:
                entry.applied.append(ctx)
        left = _uncovered(entry, chunk, fixups)
        if left:
            # Absorb leaves out the removed lines that no commit in the stack
            # added.
            if {fstate.annotated[i][0] for i in left} == {1}:
                reasons.append(_("changes lines from outside the stack"))
            else:
                reasons.append(fstate.whynot(chunk))
    if reasons:
        entry.reason = reasons[0]
        if entry.applied:
            entry.reason = _("partly applied; the rest ") + reasons[0]


def _uncovered(entry, chunk, fixups):
    """The entry's removed lines in ``chunk`` that ``fixups`` leave out

    >>> entry = _Entry("a", "f", positions=([0, 1, 2, 3, 4, 5], []))
    >>> _uncovered(entry, (1, 5, 0, 0), [(3, 1, 2, 0, 0), (5, 3, 4, 0, 0)])
    [2, 4]
    """
    a1, a2 = chunk[:2]
    deleted = entry.positions[0]
    lo, hi = bisect.bisect_left(deleted, a1), bisect.bisect_left(deleted, a2)
    # Walk the sorted lines and the sorted fixup ranges together.
    spans = []
    for start, end in sorted((f[1], f[2]) for f in fixups):
        if spans and start <= spans[-1][1]:
            spans[-1][1] = max(spans[-1][1], end)
        else:
            spans.append([start, end])
    left = []
    k = 0
    for i in deleted[lo:hi]:
        while k < len(spans) and spans[k][1] <= i:
            k += 1
        if k == len(spans) or i < spans[k][0]:
            left.append(i)
    return left


@contextlib.contextmanager
def _outputtostderr(ui):
    """Send what ``ui`` writes to standard output to standard error instead;
    with None, change nothing"""
    if ui is None:
        yield
        return
    ui.pushbuffer()
    try:
        yield
    finally:
        ui.write_err(ui.popbuffer())


def _usecommitted(repo, state, entries):
    """Point entries at the new versions of the commits they went into, and
    move the commits that became empty and were dropped to ``dropped``"""
    for entry in entries:
        applied = []
        for ctx in entry.applied:
            node = ctx.node()
            if node in state.replacemap and state.replacemap[node] is None:
                entry.dropped.append(ctx)
            else:
                applied.append(repo[state.replacemap.get(node) or node])
        entry.applied = applied


def _outsidedescendants(repo, stack):
    """Descendants of the stack that absorb does not rewrite"""
    nodes = [ctx.node() for ctx in stack]
    return list(repo.nodes("descendants(%ln) - %ln", nodes, nodes))


def _report(ui, entries, opts):
    """Print where each selected change went, or why it stayed"""
    went = [entry for entry in entries if entry.applied or entry.dropped]
    applied = len(went)
    partly = sum(1 for entry in went if entry.reason)
    left = sum(1 for entry in entries if entry.reason)
    if opts.get("template") == "json":
        data = [
            {
                "label": entry.label,
                "path": entry.path,
                "added": entry.added,
                "removed": entry.removed,
                "applied": [
                    {"node": ctx.hex(), "description": ctx.description()}
                    for ctx in entry.applied
                ],
                "dropped": [
                    {"node": ctx.hex(), "description": ctx.description()}
                    for ctx in entry.dropped
                ],
                "reason": entry.reason,
            }
            for entry in entries
        ]
        ui.write(json.dumps(data, indent=2) + "\n")
        return
    rows = []
    for entry in entries:
        counts = ""
        if entry.added is not None:
            counts = "+%d -%d" % (entry.added, entry.removed)
        outcome = []
        if entry.applied:
            outcome.append("-> " + _commitnames(entry.applied))
        if entry.dropped:
            outcome.append(
                "-> "
                + _commitnames(entry.dropped)
                + _(" (became empty and was dropped)")
            )
        if entry.reason:
            if entry.applied or entry.dropped:
                outcome.append("(%s)" % entry.reason)
            else:
                outcome.append(_("not applied: %s") % entry.reason)
        rows.append((entry.label, entry.path, counts, " ".join(outcome)))
    widths = [max(len(row[col]) for row in rows) for col in range(3)]
    for row in rows:
        ui.write(
            "%s  %s  %s  %s\n"
            % tuple([row[col].ljust(widths[col]) for col in range(3)] + [row[3]])
        )
    if opts.get("dry_run"):
        msg = _("%d of %d selected changes would be applied") % (applied, len(entries))
    else:
        msg = _("%d of %d selected changes applied") % (applied, len(entries))
    if partly:
        msg += _(" (%d only in part)") % partly
    if left:
        msg += _("; %d left in the working copy") % left
    ui.write(msg + "\n")


def _commitnames(ctxs):
    return ", ".join(
        "%s %s" % (ctx, ctx.description().split("\n", 1)[0]) for ctx in ctxs
    )


@command(
    "absorb|ab||sf",
    [
        (
            "a",
            "apply-changes",
            None,
            _("apply changes without prompting for confirmation"),
        ),
        (
            "p",
            "print-changes",
            None,
            _("print which commits are modified by which changes (DEPRECATED)"),
        ),
        (
            "i",
            "interactive",
            None,
            _("interactively select which chunks to apply (EXPERIMENTAL)"),
        ),
        (
            "e",
            "edit-lines",
            None,
            _("edit what lines belong to which commits before commit (EXPERIMENTAL)"),
        ),
        ("d", "date", "", _("record the specified date as commit date"), _("DATE")),
        ("P", "immutable", [], _("consider REV as immutable"), _("REV")),
        (
            "",
            "to",
            "",
            _("absorb the selected changes into REV ('inferred' to infer it)"),
            _("REV"),
        ),
        (
            "",
            "plan",
            "",
            _(
                "read groups of file patterns and where each goes from a JSON file ('-' for stdin)"
            ),
            _("FILE"),
        ),
    ]
    + commands.dryrunopts
    + commands.templateopts
    + commands.walkopts,
    _("@prog@ absorb [OPTION] [FILE]..."),
    legacyaliases=["abs", "abso", "absor"],
)
def absorbcmd(ui, repo, *pats, **opts):
    """intelligently integrate pending changes into current stack

    Attempt to amend each pending change to the proper commit in your
    stack. Absorb does not write to the working copy.

    If absorb cannot find an unambiguous commit to amend for a change, that
    change will be left in the working copy, untouched. The unabsorbed
    changes can be observed by :prog:`status` or :prog:`diff` afterwards.

    Commits outside the revset
    ``. % (public() | merge() | immutable)`` will not be changed.

    Commits that become empty after applying the changes will be deleted.

    By default, absorb will show what it plans to do and prompt for
    confirmation.  If you are confident that the changes will be absorbed
    to the correct place, run :prog:`absorb -a` to apply the changes
    immediately.

    To absorb only part of a file's changes, without prompting, name it with
    a hunk pattern such as ``FILE@@-10,2+10,2``, with line numbers from
    :prog:`diff` (see :prog:`help patterns`). Each selected change is then
    reported with the commit it went into, or why absorb could not place it;
    those changes are left in the working copy. A change touching lines
    from several commits is never split between them by guessing.
    ``--dry-run`` prints the report without changing anything, and
    descendants of the rewritten commits are restacked as :prog:`amend`
    restacks them (see ``amend.autorestack``).

    ``--to REV`` absorbs the selected changes into ``REV`` instead of the
    commit absorb infers. To send groups of changes to different commits,
    give ``--plan FILE`` (``-`` for standard input), a JSON plan with each
    group's file patterns and an optional ``to`` (a group without one, or
    with ``"inferred"``, goes where absorb infers)::

        {"version": 1,
         "parts": [{"hunks": ["src/a.py@@-3+3"], "to": ".^"},
                   {"hunks": ["src/b.py"]}]}

    ``REV`` must already contain the lines a change touches (for an
    insertion, the lines around it), and the lines it changes must be next
    to each other there and in every later commit. A change that cannot go
    to ``REV`` is left in the working copy, and the report names the
    earliest commit that can take it. Without patterns, ``--to REV`` selects
    every pending change.

    .. container:: agent

       Absorb only selected changes, and always check first: run the
       command with ``--dry-run`` to see which commit each change would go
       into, then without it. Changes reported as not applied stay in the
       working copy.

    Returns 0 if anything was absorbed, 1 if nothing was absorbed.
    """
    if not opts.get("plan"):
        # With --plan, the plan has the patterns.
        pats = hunkpatternutil.expandlistfiles(ui, pats, opts)
    if hunkpatternutil.used(ui, pats, opts, ("to", "plan")):
        return absorbhunkpatterns(ui, repo, pats, opts)
    state = absorb(ui, repo, pats=pats, opts=opts)
    if sum(s[0] for s in state.chunkstats.values()) == 0:
        return 1


def _wrapamend(flag):
    """add flag to amend, which will be a shortcut to the absorb command"""
    if not flag:
        return
    amendcmd = extensions.bind(_amendcmd, flag)
    # the amend command can exist in amend, or evolve
    for extname in ["amend", None]:
        try:
            if extname is None:
                cmdtable = commands.table
            else:
                ext = extensions.find(extname)
                cmdtable = ext.cmdtable
        except (KeyError, AttributeError):
            continue
        try:
            entry = extensions.wrapcommand(cmdtable, "amend", amendcmd)
            options = entry[1]
            msg = _(
                "incorporate corrections into stack. "
                "see '@prog@ help absorb' for details"
            )
            options.append(("", flag, None, msg))
            return
        except error.UnknownCommand:
            pass


def _amendcmd(flag, orig, ui, repo, *pats, **opts):
    if not opts.get(flag):
        return orig(ui, repo, *pats, **opts)
    # use absorb
    for k, v in opts.items():  # check unsupported flags
        if v and k not in ["interactive", flag]:
            raise error.Abort(
                _("--%s does not support --%s") % (flag, k.replace("_", "-"))
            )
    state = absorb(ui, repo, pats=pats, opts=opts)
    # different from the original absorb, tell users what chunks were
    # ignored and were left. it's because users usually expect "amend" to
    # take all of their changes and will feel strange otherwise.
    # the original "absorb" command faces more-advanced users knowing
    # what's going on and is less verbose.
    adoptedsum = 0
    messages = []
    for path, (adopted, total) in state.chunkstats.items():
        adoptedsum += adopted
        if adopted == total:
            continue
        reason = _("%d modified chunks were ignored") % (total - adopted)
        messages.append(("M", "modified", path, reason))
    for idx, word, symbol in [
        (0, "modified", "M"),
        (1, "added", "A"),
        (2, "removed", "R"),
        (3, "deleted", "!"),
    ]:
        paths = set(state.status[idx]) - set(state.paths)
        for path in sorted(paths):
            if word == "modified":
                reason = _("unsupported file type (ex. binary or link)")
            else:
                reason = _("%s files were ignored") % word
            messages.append((symbol, word, path, reason))
    if messages:
        ui.write(_("\n# changes not applied and left in working copy:\n"))
        for symbol, word, path, reason in messages:
            ui.write(
                _("# %s %s : %s\n")
                % (
                    ui.label(symbol, "status." + word),
                    ui.label(path, "status." + word),
                    reason,
                )
            )

    if adoptedsum == 0:
        return 1


def _calculate_gap_lines(linelog, rev=None):
    if rev is None:
        rev = linelog.max_rev()
    all_lines = linelog.checkout_revs_lines(linelog.nanodag().ancestors(rev))
    gap_lines = []
    lineno = -1
    last_gap_line = -1
    for _rev, _lineno, _pc, deleted in all_lines:
        if deleted and lineno != last_gap_line and lineno >= 0:
            last_gap_line = lineno
            gap_lines.append(lineno + 0.5)
        else:
            lineno += 1
    return gap_lines


def extsetup(ui):
    _wrapamend(ui.config("absorb", "amendflag"))
