# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""select part of a change with hunk patterns

A hunk pattern is a file pattern that ends in ``@@`` and a selection of
the changes to the files it matches:

- ``PATH@@-10,2+10,3`` takes the changes within line ranges copied from a
  hunk header (the whole header, ``PATH@@ -10,2 +10,3 @@ def f():``, also
  works). Ranges for both
  sides must line up as they do in the diff. ``PATH@@+12`` or
  ``PATH@@-5,2`` give one side only. Several ranges can follow one ``@@``.
- ``PATH@@{REGEX}`` takes every change block with a removed or added line
  that matches ``REGEX``.
- ``=>BODY`` after either gives the one change block it selects new content
  instead: ``@FILE``, ``@-`` for standard input, or a JSON string.

A change block is a run of removed and added lines. In a block that removes
as many lines as it adds, the k-th removed line pairs with the k-th added
line, so selecting some lines leaves the others in place; a block that only
adds or only removes lines can be selected line by line too. Any other
block can only be selected whole, or given new content with ``=>``.
"""

from __future__ import annotations

import bisect
import io
import json
import re
from dataclasses import dataclass, field
from typing import Callable, Iterable

from . import error, patch, util
from .i18n import _

# A selection starts at the first "@@" that is followed by a range, a regular
# expression, white space or nothing, so other file names can contain "@@".
_SELECTIONSTART = re.compile(r"@@(?=[-+{\s]|$)")
_RANGE = re.compile(r"([-+])(\d+)(?:,(\d+))?")

# How many change blocks an error message lists
_MAXLISTED = 10


@dataclass(frozen=True)
class Range:
    """``START,COUNT`` lines on one side of a diff, as in a hunk header"""

    start: int
    count: int

    def __contains__(self, line: int) -> bool:
        return self.start <= line < self.start + self.count

    def gaps(self) -> tuple[int, int]:
        """The positions where the range starts and ends.

        Position ``n`` is just after line ``n``. An empty range is one
        position, as in hunk headers: ``5,0`` is just after line 5.

        >>> Range(3, 2).gaps(), Range(5, 0).gaps()
        ((2, 4), (5, 5))
        """
        if self.count:
            return self.start - 1, self.start - 1 + self.count
        return self.start, self.start


@dataclass(frozen=True)
class Window:
    """Line ranges on the old side, the new side, or both"""

    old: Range | None
    new: Range | None

    def __str__(self) -> str:
        return "".join(
            f"{sign}{r.start},{r.count}"
            for sign, r in (("-", self.old), ("+", self.new))
            if r is not None
        )


@dataclass(frozen=True)
class Pattern:
    """A file pattern, with the selection after ``@@`` if it has one"""

    text: str
    path: str
    windows: tuple[Window, ...] = ()
    regex: str | None = None
    body: str | None = None

    @property
    def partial(self) -> bool:
        return bool(self.windows) or self.regex is not None


def parse(text: str) -> Pattern:
    """Parse a file pattern that may end in a selection.

    >>> parse("src/a.py")
    Pattern(text='src/a.py', path='src/a.py', windows=(), regex=None, body=None)
    >>> [str(w) for w in parse("a.py@@-10,2+10,3-20+21").windows]
    ['-10,2+10,3', '-20,1+21,1']
    >>> parse("a.py@@ -10,2 +10,3 @@").windows == parse("a.py@@-10,2+10,3").windows
    True
    >>> parse("a.py@@ -10,2 +10,3 @@ def f(x):").windows == parse("a.py@@-10,2+10,3").windows
    True
    >>> [str(w) for w in parse("a.py@@+7 -0,0").windows]
    ['+7,1', '-0,0']
    >>> parse("odd@@name").partial
    False
    >>> parse("glob:*.cfg@@{time(out)?}").regex
    'time(out)?'
    >>> p = parse('a.py@@{def f}=>"def f(x):"')
    >>> p.regex, p.body
    ('def f', '"def f(x):"')
    >>> parse("a.py@@-3=>@-").body
    '@-'
    >>> parse("a.py@@-3:5")
    Traceback (most recent call last):
    ...
    sapling.error.Abort: a.py@@-3:5: expected -START[,COUNT] or +START[,COUNT] at ':5'
    >>> parse("a.py@@-0+1")
    Traceback (most recent call last):
    ...
    sapling.error.Abort: a.py@@-0+1: line numbers start at 1 (-0,0 is before the first line)
    """
    match = _SELECTIONSTART.search(text)
    if match is None:
        return Pattern(text, text)
    path, selection = text[: match.start()], text[match.end() :]
    if not path:
        raise error.Abort(_("%s: no file pattern before '@@'") % text)
    stripped = selection.lstrip()
    if stripped.startswith("{"):
        end = stripped.find("}=>")
        if end >= 0:
            regex, body = stripped[1:end], stripped[end + 3 :]
        elif stripped.endswith("}"):
            regex, body = stripped[1:-1], None
        else:
            raise error.Abort(
                _("%s: a regular expression after '@@' must end with '}'") % text
            )
        if not regex:
            raise error.Abort(_("%s: empty regular expression") % text)
        try:
            re.compile(regex)
        except re.error as ex:
            raise error.Abort(_("%s: invalid regular expression: %s") % (text, ex))
        return Pattern(text, path, regex=regex, body=_checkbody(text, body))
    ranges, sep, body = selection.partition("=>")
    windows = _parsewindows(text, ranges)
    return Pattern(text, path, windows, body=_checkbody(text, body if sep else None))


def _parsewindows(text: str, ranges: str) -> tuple[Window, ...]:
    windows = []
    pending = None  # an old-side range that a new-side range may follow
    pos = 0
    # Whether ranges came after the last "@@", and whether that "@@" closed a
    # hunk header, after which any other text is the header's function context
    seen = closed = False
    while pos < len(ranges):
        if ranges[pos].isspace():
            pos += 1
            continue
        if ranges.startswith("@@", pos):
            closed, seen = seen, False
            pos += 2
            continue
        match = _RANGE.match(ranges, pos)
        if match is None and closed:
            break
        if match is None:
            raise error.Abort(
                _("%s: expected -START[,COUNT] or +START[,COUNT] at '%s'")
                % (text, ranges[pos:]),
                hint=_("copy the line numbers of a hunk header, such as -10,2+10,3"),
            )
        start = int(match[2])
        count = 1 if match[3] is None else int(match[3])
        if start == 0 and count != 0:
            raise error.Abort(
                _("%s: line numbers start at 1 (-0,0 is before the first line)") % text
            )
        current = Range(start, count)
        if match[1] == "-":
            if pending is not None:
                windows.append(Window(pending, None))
            pending = current
        else:
            windows.append(Window(pending, current))
            pending = None
        seen, closed = True, False
        pos = match.end()
    if pending is not None:
        windows.append(Window(pending, None))
    if not windows:
        raise error.Abort(
            _("%s: no line ranges after '@@'") % text,
            hint=_("give ranges such as -10,2+10,3, or {REGEX}"),
        )
    return tuple(windows)


def _checkbody(text: str, body: str | None) -> str | None:
    if body is None:
        return None
    if body.startswith("@") and len(body) > 1:
        return body
    if body.startswith('"'):
        try:
            value = json.loads(body)
        except ValueError as ex:
            raise error.Abort(_("%s: invalid JSON string after '=>': %s") % (text, ex))
        if isinstance(value, str):
            return body
    raise error.Abort(
        _("%s: after '=>', give @FILE, @- for standard input, or a JSON string") % text
    )


def parseall(pats: Iterable[str]) -> list[Pattern]:
    return [parse(pat) for pat in pats]


def haspartial(pats: Iterable[str]) -> bool:
    """Whether any of ``pats`` selects part of a file"""
    return any(parse(pat).partial for pat in pats)


def readbodies(ui, patterns: Iterable[Pattern]) -> dict[Pattern, list[str]]:
    """Read the content given with ``=>`` for each pattern that has one"""
    patterns = [p for p in patterns if p.body is not None]
    stdin = [p.text for p in patterns if p.body == "@-"]
    if len(stdin) > 1:
        raise error.Abort(
            _("only one pattern can read its content from standard input (%s)")
            % ", ".join(stdin)
        )
    bodies = {}
    for pattern in patterns:
        body = pattern.body
        if body == "@-":
            text = ui.fin.read().decode("utf-8", "surrogateescape")
        elif body.startswith("@"):
            try:
                data = util.readfile(body[1:])
            except IOError as ex:
                raise error.Abort(
                    _("%s: cannot read %s: %s") % (pattern.text, body[1:], ex.strerror)
                )
            text = data.decode("utf-8", "surrogateescape")
        else:
            text = json.loads(body)
        bodies[pattern] = bodylines(pattern.text, text)
    return bodies


def bodylines(where: str, text: str) -> list[str]:
    """Split new content into lines; a final newline is optional.

    >>> bodylines("x", "a\\nb\\n"), bodylines("x", "a\\nb"), bodylines("x", "")
    (['a', 'b'], ['a', 'b'], [])
    """
    if "\r" in text or "\0" in text:
        raise error.Abort(
            _("%s: new content must be text with LF line endings") % where,
            hint=_("the file's own line endings are used"),
        )
    if not text:
        return []
    if text.endswith("\n"):
        text = text[:-1]
    return text.split("\n")


@dataclass
class Part:
    """One part of a ``--plan``: patterns and a message, or ``rest`` for the
    changes no other part selects"""

    patterns: list[Pattern]
    message: str | None = None
    rest: bool = False
    to: str | None = None


@dataclass
class Plan:
    """A ``--plan``: its parts, the new content their patterns give, and the
    commit it rewrites, if it names one"""

    parts: list[Part]
    bodies: dict[Pattern, list[str]] = field(default_factory=dict)
    rev: str | None = None


_PLANKEYS = {"version", "parts", "rev"}
_PARTKEYS = {"hunks", "replace", "message", "to"}


def readplan(
    ui,
    path: str,
    command: str,
    keys: Iterable[str] = ("replace", "message"),
    rest: bool = False,
    plankeys: Iterable[str] = (),
) -> Plan:
    """Read a ``--plan`` for ``command`` from a file (``-`` for stdin).

    ``keys`` are the part keys besides ``hunks`` that ``command`` takes;
    without ``replace``, patterns cannot give new content either. With
    ``rest``, the last of several parts can select the changes no other part
    selects. ``plankeys`` are the keys besides ``version`` and ``parts`` that
    the plan can have, such as ``rev``, the commit to rewrite. A plan looks
    like::

      {"version": 1,
       "rev": ".^",
       "parts": [{"hunks": ["src/a.py@@-10,2+10,2", "tests"],
                  "replace": [{"hunk": "src/b.py@@{TIMEOUT}",
                               "lines": ["TIMEOUT = 30"]}],
                  "message": "Fix the timeout"},
                 {"hunks": "rest", "message": "Log more"}]}

    ``replace`` gives the one block a pattern selects new content, like
    ``=>``, and ``to`` names the commit absorb puts a part's changes into.
    """
    try:
        data = ui.fin.read() if path == "-" else util.readfile(path)
    except IOError as ex:
        raise error.Abort(_("cannot read %s: %s") % (path, ex.strerror))
    try:
        plan = json.loads(data)
    except ValueError as ex:
        raise error.Abort(_("invalid JSON in %s: %s") % (path, ex))
    parsed = parseplan(plan, command, keys, rest, plankeys)
    patterns = [pattern for part in parsed.parts for pattern in part.patterns]
    if "replace" not in keys:
        rejectcontent(patterns, command)
    if path == "-" and any(pattern.body == "@-" for pattern in patterns):
        raise error.Abort(
            _("'=>@-' cannot be used when the plan is read from standard input")
        )
    parsed.bodies = readbodies(ui, patterns)
    return parsed


def parseplan(
    plan,
    command: str,
    keys: Iterable[str] = ("replace", "message"),
    rest: bool = False,
    plankeys: Iterable[str] = (),
) -> Plan:
    """Parse a ``--plan`` (see ``readplan``); the new content is read later

    >>> parsed = parseplan({"version": 1, "rev": ".^", "parts": [
    ...     {"hunks": "a.py@@-1+1", "replace": [{"hunk": "b@@{x}", "lines": ["y"]}],
    ...      "message": "m"}]}, "split", plankeys=("rev",))
    >>> [p.text for p in parsed.parts[0].patterns], parsed.parts[0].message, parsed.rev
    (['a.py@@-1+1', 'b@@{x}=>"y\\\\n"'], 'm', '.^')
    >>> parseplan({"version": 1, "diff_hash": "abc", "parts": []}, "split")
    Traceback (most recent call last):
    ...
    sapling.error.Abort: unknown key in the plan: diff_hash
    >>> parseplan({"version": 1, "rev": ".", "parts": []}, "absorb")
    Traceback (most recent call last):
    ...
    sapling.error.Abort: the plan for absorb takes no "rev"
    >>> parseplan({"version": 1, "parts": [{"hunks": "a", "message": "m"}]},
    ...           "split", keys=())
    Traceback (most recent call last):
    ...
    sapling.error.Abort: part 1: split does not take "message"
    """
    if not isinstance(plan, dict):
        raise error.Abort(_("the plan must be a JSON object"))
    unknown = sorted(set(plan) - _PLANKEYS)
    if unknown:
        raise error.Abort(_("unknown key in the plan: %s") % unknown[0])
    refused = sorted(set(plan) - {"version", "parts", *plankeys})
    if refused:
        raise error.Abort(_('the plan for %s takes no "%s"') % (command, refused[0]))
    if plan.get("version") != 1:
        raise error.Abort(_('the plan must have "version": 1'))
    rev = plan.get("rev")
    if rev is not None and (not isinstance(rev, str) or not rev.strip()):
        raise error.Abort(_('"rev" in the plan must be a revision'))
    rawparts = plan.get("parts")
    if not isinstance(rawparts, list) or not rawparts:
        raise error.Abort(_('"parts" must be a non-empty list'))
    parts = []
    for partno, raw in enumerate(rawparts, 1):
        if not isinstance(raw, dict):
            raise error.Abort(_("part %d must be a JSON object") % partno)
        unknown = sorted(set(raw) - _PARTKEYS)
        if unknown:
            raise error.Abort(_("unknown key in part %d: %s") % (partno, unknown[0]))
        refused = sorted(set(raw) - {"hunks", *keys})
        if refused:
            raise error.Abort(
                _('part %d: %s does not take "%s"') % (partno, command, refused[0])
            )
        message = raw.get("message")
        if message is not None and not isinstance(message, str):
            raise error.Abort(_('"message" of part %d must be a string') % partno)
        to = raw.get("to")
        if to is not None and (not isinstance(to, str) or not to.strip()):
            raise error.Abort(
                _('"to" of part %d must be a revision, or "inferred"') % partno
            )
        hunks = raw.get("hunks", [])
        if hunks == "rest":
            if not rest:
                raise error.Abort(_('%s takes no "rest" part') % command)
            if partno != len(rawparts) or partno == 1:
                raise error.Abort(_('only the last of several parts can be "rest"'))
            if "replace" in raw:
                raise error.Abort(_('the "rest" part cannot replace content'))
            parts.append(Part([], message, rest=True))
            continue
        if isinstance(hunks, str):
            hunks = [hunks]
        if not isinstance(hunks, list) or not all(isinstance(h, str) for h in hunks):
            raise error.Abort(
                _('"hunks" of part %d must be a string or a list of strings') % partno
            )
        patterns = parseall(hunks)
        patterns += _replacepatterns(raw.get("replace"), partno)
        if not patterns:
            raise error.Abort(_("part %d selects nothing") % partno)
        parts.append(Part(patterns, message, to=to))
    return Plan(parts, rev=rev)


def _replacepatterns(value, partno: int) -> list[Pattern]:
    """Patterns with new content for a part's ``"replace"`` list"""
    if value is None:
        return []
    where = _("part %d") % partno
    if not isinstance(value, list) or not value:
        raise error.Abort(_('%s: "replace" must be a non-empty list') % where)
    result = []
    for item in value:
        if not isinstance(item, dict) or sorted(item) != ["hunk", "lines"]:
            raise error.Abort(
                _('%s: each "replace" entry must have exactly "hunk" and "lines"')
                % where
            )
        hunk, lines = item["hunk"], item["lines"]
        if not isinstance(hunk, str):
            raise error.Abort(_('%s: "hunk" must be a string') % where)
        if not isinstance(lines, list) or not all(isinstance(l, str) for l in lines):
            raise error.Abort(
                _('%s: "lines" for %s must be a list of strings') % (where, hunk)
            )
        if any("\n" in line or "\r" in line for line in lines):
            raise error.Abort(
                _('%s: "lines" for %s must not contain line breaks') % (where, hunk)
            )
        pattern = parse(hunk)
        if not pattern.partial or pattern.body is not None:
            raise error.Abort(
                _(
                    '%s: "hunk" must be a pattern that selects one change, such as '
                    "a.py@@{def f} (without '=>'), not %s"
                )
                % (where, hunk)
            )
        body = json.dumps("".join(line + "\n" for line in lines))
        result.append(
            Pattern(
                f"{hunk}=>{body}", pattern.path, pattern.windows, pattern.regex, body
            )
        )
    return result


def rejectcontent(patterns: Iterable[Pattern], command: str) -> None:
    """Abort if any of ``patterns`` gives new content, which ``command``
    does not take"""
    for pattern in patterns:
        if pattern.body is not None:
            raise error.Abort(
                _("%s: %s takes no new content ('=>')") % (pattern.text, command)
            )


class Block:
    """A change block: the run of removed and added lines of one hunk"""

    def __init__(self, path: str, hunk) -> None:
        self.path = path
        self.hunk = hunk
        self.key = id(hunk)
        removed: list[bytes] = []
        added: list[bytes] = []
        last = None
        signs = []
        for line in hunk.hunk:
            if line.startswith(b"\\"):
                # The previous line has no newline in the file.
                if last and last[-1].endswith(b"\n"):
                    last[-1] = last[-1][:-1]
            elif line.startswith(b"-"):
                removed.append(line[1:])
                last = removed
                signs.append("-")
            elif line.startswith(b"+"):
                added.append(line[1:])
                last = added
                signs.append("+")
        self.removed = removed
        self.added = added
        before = len(hunk.before)
        after = sum(1 for line in hunk.after if not line.startswith(b"\\"))
        self.context = before + after
        # Lines before the block on each side. A side with no lines in the
        # hunk is numbered from the line before it, as in hunk headers.
        self.old = hunk.fromline + before - (1 if before + len(removed) + after else 0)
        self.new = hunk.toline + before - (1 if before + len(added) + after else 0)
        r, a = len(removed), len(added)
        ordered = "+-" not in "".join(signs)
        self.paired = ordered and (r == a or not r or not a)
        self.rows = max(r, a) if self.paired else 0

    def location(self, rows: Iterable[int] | None = None) -> str:
        """The pattern that selects exactly this block, e.g. ``a.py@@-3,2+3,1``,
        or with ``rows``, exactly those rows of it"""
        r, a = len(self.removed), len(self.added)
        if rows is None:
            runs = [(0, max(r, a))]
        else:
            runs = []
            for row in sorted(rows):
                if runs and runs[-1][1] == row:
                    runs[-1] = (runs[-1][0], row + 1)
                else:
                    runs.append((row, row + 1))
        windows = []
        for first, end in runs:
            oldcount = max(0, min(end, r) - first)
            newcount = max(0, min(end, a) - first)
            oldstart = self.old + 1 + first if oldcount else self.old + min(first, r)
            newstart = self.new + 1 + first if newcount else self.new + min(first, a)
            windows.append(f"-{oldstart},{oldcount}+{newstart},{newcount}")
        return f"{self.path}@@{''.join(windows)}"

    def units(self) -> list[tuple]:
        """The keys of the parts that can be selected separately"""
        if self.paired:
            return [(self.key, row) for row in range(self.rows)]
        return [(self.key, None)]

    def touches(self, window: Window) -> tuple[range, range]:
        """The indexes of the removed and added lines in ``window``

        >>> b = Block("a", patch.recordhunk(None, 1, 1, "", [b" x\\n"],
        ...     [b"-o1\\n", b"-o2\\n", b"+n1\\n", b"+n2\\n", b"+n3\\n"], []))
        >>> [tuple(map(list, b.touches(parse(p).windows[0])))
        ...  for p in ["a@@-3+4,5", "a@@+1", "a@@-1,9", "a@@-4,0+5,0"]]
        [([1], [2]), ([], []), ([0, 1], []), ([], [])]
        """
        return (
            _overlap(window.old, self.old + 1, len(self.removed)),
            _overlap(window.new, self.new + 1, len(self.added)),
        )

    def covered(self, window: Window) -> bool:
        """Whether ``window`` covers all of the block's lines on each side it
        gives

        >>> b = Block("a", patch.recordhunk(None, 1, 1, "", [b" x\\n"],
        ...     [b"-o1\\n", b"-o2\\n", b"+n1\\n", b"+n2\\n", b"+n3\\n"], []))
        >>> [b.covered(parse(p).windows[0])
        ...  for p in ["a@@-2,2+2,3", "a@@+2,3", "a@@-2,2", "a@@+2,2", "a@@-2,2+2,2"]]
        [True, True, True, False, False]
        """
        removed, added = self.touches(window)
        return (window.old is None or len(removed) == len(self.removed)) and (
            window.new is None or len(added) == len(self.added)
        )

    def matches(self, regex: re.Pattern) -> bool:
        return any(
            regex.search(line.decode("utf-8", "surrogateescape").rstrip("\r\n"))
            for line in self.removed + self.added
        )

    def encode(self, where: str, lines: list[str]) -> list[bytes]:
        """New content for the block, with the file's line endings"""
        sample = self.removed + self.added + self.hunk.before + self.hunk.after
        eol = b"\r\n" if any(line.endswith(b"\r\n") for line in sample) else b"\n"
        result = [line.encode("utf-8", "surrogateescape") + eol for line in lines]
        if result and self.added and not self.added[-1].endswith(b"\n"):
            # The block ends the file, which has no final newline.
            result[-1] = result[-1][: -len(eol)]
        if result == self.removed:
            raise error.Abort(
                _("%s gives %s its old content, which changes nothing")
                % (where, self.location()),
                hint=_("to leave that change out, do not select it"),
            )
        return result


class WholeFile:
    """A file's change that can only be selected whole, such as a rename or
    a binary file"""

    paired = False
    rows = 0

    def __init__(self, header, reason: str) -> None:
        self.header = header
        self.reason = reason
        self.key = id(header)

    def location(self, rows: Iterable[int] | None = None) -> str:
        return self.header.filename()

    def units(self) -> list[tuple]:
        return [(self.key, None)]


def _covers(block: Block, windows: Iterable[Window]) -> bool:
    """Whether ``windows`` together cover all of ``block``: one covers it, or
    they touch every row of a block whose rows can be selected separately

    >>> b = Block("a", patch.recordhunk(None, 1, 1, "", [],
    ...     [b"-a\\n", b"-b\\n", b"+A\\n", b"+B\\n"], []))
    >>> [_covers(b, parse(p).windows) for p in ["a@@-1,2+1,2", "a@@-1+1-2+2", "a@@-2+2"]]
    [True, True, False]
    """
    windows = list(windows)
    if any(block.covered(window) for window in windows):
        return True
    if not block.paired:
        return False
    rows = set()
    for window in windows:
        removed, added = block.touches(window)
        rows.update(removed)
        rows.update(added)
    return len(rows) == block.rows


def _spans(paths: list[str], root: str) -> tuple[slice, slice]:
    """The slices of the sorted ``paths`` that are ``root`` and under it"""
    exact = slice(bisect.bisect_left(paths, root), bisect.bisect_right(paths, root))
    # The paths under root sort from root + "/" to just before root + "0".
    under = slice(
        bisect.bisect_left(paths, root + "/"), bisect.bisect_left(paths, root + "0")
    )
    return exact, under


def _count(paths: list[str], root: str) -> int:
    """How many of the sorted ``paths`` are ``root`` or under it"""
    exact, under = _spans(paths, root)
    return exact.stop - exact.start + max(0, under.stop - under.start)


def _overlap(r: Range | None, first: int, count: int) -> range:
    """The indexes, from 0, of the lines ``first`` to ``first + count - 1``
    that ``r`` covers"""
    if r is None:
        return range(0)
    return range(max(0, r.start - first), min(count, r.start + r.count - first))


def _aligned(
    blocks: list[Block], old: int, new: int, start: int = 0, offset: int = 0
) -> bool:
    """Whether positions ``old`` and ``new`` correspond in a file's diff.

    ``blocks`` are all the change blocks of the file, in order. Unchanged
    lines correspond one to one, as do the paired lines of a block that
    removes as many lines as it adds; other blocks only line up at their
    ends. The blocks before ``start``, which end before ``old``, are skipped:
    ``offset`` is how many lines they add, net (see ``_BlockIndex``).

    >>> b = Block("a", patch.recordhunk(None, 1, 1, "", [b" x\\n"],
    ...     [b"-o1\\n", b"-o2\\n", b"+n1\\n", b"+n2\\n", b"+n3\\n"], []))
    >>> [_aligned([b], o, n) for o, n in [(0, 0), (1, 1), (3, 4), (2, 2), (4, 5)]]
    [True, True, True, False, True]
    >>> b.location(), b.location([1])
    ('a@@-2,2+2,3', 'a@@-3,1+3,1')
    >>> p = Block("a", patch.recordhunk(None, 1, 1, "", [],
    ...     [b"-o1\\n", b"-o2\\n", b"-o3\\n", b"+n1\\n", b"+n2\\n", b"+n3\\n"], []))
    >>> p.location([0, 2]), Block("a", patch.recordhunk(None, 3, 3, "", [b" x\\n"],
    ...     [b"+n1\\n", b"+n2\\n"], [])).location([1])
    ('a@@-1,1+1,1-3,1+3,1', 'a@@-3,0+5,1')
    """
    for k in range(start, len(blocks)):
        block = blocks[k]
        removed, added = len(block.removed), len(block.added)
        if old <= block.old:
            if new == old + offset:
                return True
            if old < block.old:
                return False
        if old <= block.old + removed:
            row = old - block.old
            if removed == added:
                inblock = new == block.new + row
            elif not removed:
                inblock = block.new <= new <= block.new + added
            elif not added:
                inblock = new == block.new
            else:
                inblock = (row, new) in ((0, block.new), (removed, block.new + added))
            if inblock:
                return True
            if old < block.old + removed:
                return False
        offset = block.new + added - block.old - removed
    return new == old + offset


class _BlockIndex:
    """A file's change blocks by position, to find the ones a window touches
    without testing every block"""

    def __init__(self, blocks: list[Block]) -> None:
        self.blocks = blocks
        # The last line of each block on each side. Blocks are in order and
        # apart, so these never decrease, and nor do their first lines.
        self.oldends = [b.old + len(b.removed) for b in blocks]
        self.newends = [b.new + len(b.added) for b in blocks]

    def touched(self, window: Window) -> list[Block]:
        """The blocks ``window`` touches, in order

        >>> blocks = [Block("a", patch.recordhunk(None, s, s, "", [b" x\\n"],
        ...     [b"-o\\n", b"+n\\n"], [])) for s in (1, 5, 9)]
        >>> index = _BlockIndex(blocks)
        >>> [[b.old + 1 for b in index.touched(parse(p).windows[0])]
        ...  for p in ["a@@-6", "a@@-1,20", "a@@+10", "a@@-3,2", "a@@-6,0+6,0"]]
        [[6], [2, 6, 10], [10], [], []]
        """
        found = set()
        for r, ends, side in (
            (window.old, self.oldends, "old"),
            (window.new, self.newends, "new"),
        ):
            if r is None or not r.count:
                continue
            k = bisect.bisect_left(ends, r.start)
            while k < len(self.blocks) and getattr(self.blocks[k], side) < (
                r.start + r.count - 1
            ):
                found.add(k)
                k += 1
        return [
            self.blocks[k] for k in sorted(found) if any(self.blocks[k].touches(window))
        ]

    def aligned(self, old: int, new: int) -> bool:
        """``_aligned`` for the file, from the first block that does not end
        before ``old``"""
        k = bisect.bisect_left(self.oldends, old)
        offset = 0
        if k:
            offset = self.newends[k - 1] - self.oldends[k - 1]
        return _aligned(self.blocks, old, new, k, offset)


def _headerinfo(header) -> tuple[str, str | None, bool]:
    """(status letter, copy or rename source, whether the mode changed) of a
    patch header"""
    status, source, modechanged = "M", None, False
    for line in header.header:
        line = line.decode(errors="replace").rstrip("\n")
        if line.startswith(("rename from ", "copy from ")):
            status = "R" if line.startswith("rename") else "C"
            source = line.split(" from ", 1)[1]
        elif line.startswith("new file mode") and status == "M":
            status = "A"
        elif line.startswith("deleted file mode"):
            status = "D"
        elif line.startswith("old mode"):
            modechanged = True
    return status, source, modechanged


def selectpaths(header) -> list[str]:
    """The paths a patch header's change belongs to: a copy only changes its
    destination, while a rename also removes its source

    >>> selectpaths(patch.header([b"diff --git a/s b/d\\n", b"copy from s\\n"]))
    ['d']
    >>> selectpaths(patch.header([b"diff --git a/s b/d\\n", b"rename from s\\n"]))
    ['s', 'd']
    """
    if _headerinfo(header)[0] == "C":
        return [header.filename()]
    return header.files()


def filestatus(header) -> tuple[str, str | None]:
    """(status letter, copy or rename source) of a patch header"""
    status, source, _modechanged = _headerinfo(header)
    return status, source


def _wholereason(header, islink: Callable[[str], bool]) -> str | None:
    """Why a file's change can only be selected whole, or None"""
    if header.binary():
        return _("a binary file")
    status, _source, modechanged = _headerinfo(header)
    reason = {
        "R": _("a renamed file"),
        "C": _("a copied file"),
        "D": _("a deleted file"),
    }.get(status)
    if reason is not None:
        return reason
    if modechanged:
        return _("a mode change")
    if header.special():
        return _("an empty new file")
    if any(islink(path) for path in header.files()):
        return _("a symlink")
    return None


@dataclass
class Selection:
    """Selected changes: the keys of selected units, and new content for
    blocks given it with ``=>``, by block"""

    units: set = field(default_factory=set)
    replaced: dict[int, list[bytes]] = field(default_factory=dict)

    def __nonzero__(self) -> bool:
        return bool(self.units or self.replaced)

    __bool__ = __nonzero__


class Changes:
    """The changes between two versions of some files, for selecting from.

    Each file's changes are its change blocks, or one ``WholeFile`` if they
    can only be selected whole. ``blocks`` maps the key of each to it.
    """

    def __init__(self, headers: list, islink: Callable[[str], bool]) -> None:
        self.headers = headers
        self.blocks: dict[int, Block | WholeFile] = {}
        self._fileblocks: dict[int, list] = {}
        self._blockindex: dict[int, _BlockIndex] = {}
        self._paths: dict[int, list[str]] = {}
        index = []
        for position, header in enumerate(headers):
            reason = _wholereason(header, islink)
            if reason is not None:
                blocks = [WholeFile(header, reason)]
                self._blockindex[id(header)] = _BlockIndex([])
            else:
                blocks = [Block(header.filename(), hunk) for hunk in header.hunks]
                self._blockindex[id(header)] = _BlockIndex(blocks)
            self._fileblocks[id(header)] = blocks
            for block in blocks:
                self.blocks[block.key] = block
            paths = selectpaths(header)
            self._paths[id(header)] = paths
            index.extend((path, position) for path in paths)
        index.sort()
        self._indexpaths = [path for path, _position in index]
        self._indexpositions = [position for _path, position in index]
        # The same paths in lower case, to tell when a root could also match
        # paths that differ from it only in case
        self._lowerpaths = sorted(path.lower() for path in self._indexpaths)

    def wholefile(self, header) -> WholeFile | None:
        """The file's change if it can only be selected whole, or None"""
        blocks = self._fileblocks[id(header)]
        return blocks[0] if blocks and isinstance(blocks[0], WholeFile) else None

    def fileblocks(self, header) -> list[Block]:
        """The change blocks of a file, or none if it can only be selected
        whole"""
        if self.wholefile(header):
            return []
        return self._fileblocks[id(header)]

    def units(self, header) -> list[tuple]:
        return [
            unit for block in self._fileblocks[id(header)] for unit in block.units()
        ]

    def allunits(self) -> set[tuple]:
        return {unit for header in self.headers for unit in self.units(header)}

    def everything(self) -> Selection:
        return Selection(self.allunits())

    def matching(self, match: Callable[[str], bool]) -> list:
        """The headers with a path ``match`` matches, in order.

        A matcher whose ``prefix()`` is true matches only the paths in its
        ``files()`` and everything under them, so those are looked up in a
        sorted index of the paths instead of testing every header:

        >>> text = b"".join(
        ...     b"diff --git a/%s b/%s\\nnew file mode 100644\\n" % (p, p)
        ...     for p in [b"d.txt", b"d/a", b"d/b/c", b"d2/x", b"e"])
        >>> changes = Changes(patch.parsepatch([text]), lambda path: False)
        >>> class prefixmatcher:
        ...     def __init__(self, *roots):
        ...         self.roots = roots
        ...     def __call__(self, path):
        ...         return any(path == r or path.startswith(r + "/") for r in self.roots)
        ...     def prefix(self):
        ...         return True
        ...     def files(self):
        ...         return self.roots
        >>> def matching(match):
        ...     return [h.filename() for h in changes.matching(match)]
        >>> matching(prefixmatcher("d"))
        ['d/a', 'd/b/c']
        >>> matching(prefixmatcher("e", "d/b", "e"))
        ['d/b/c', 'e']
        >>> len(matching(prefixmatcher("")))
        5

        A matcher that ignores case can also match paths that differ from a
        root in case, so when the index has no path for a root, or has other
        paths that differ from one only in case, every header is tested:

        >>> class icasematcher(prefixmatcher):
        ...     def __call__(self, path):
        ...         path = path.lower()
        ...         roots = [r.lower() for r in self.roots]
        ...         return any(path == r or path.startswith(r + "/") for r in roots)
        >>> matching(icasematcher("e", "D/A"))
        ['d/a', 'e']
        >>> text = b"".join(
        ...     b"diff --git a/%s b/%s\\nnew file mode 100644\\n" % (p, p)
        ...     for p in [b"README", b"readme", b"x"])
        >>> changes = Changes(patch.parsepatch([text]), lambda path: False)
        >>> matching(icasematcher("readme")), matching(prefixmatcher("readme"))
        (['README', 'readme'], ['readme'])
        >>> matching(lambda path: path.endswith("x"))
        ['x']
        """
        prefix = getattr(match, "prefix", None)
        if prefix is not None and prefix():
            if "" in match.files():
                return list(self.headers)
            found = [self._under(root) for root in match.files()]
            if all(
                under and _count(self._lowerpaths, root.lower()) == len(under)
                for root, under in zip(match.files(), found)
            ):
                positions = {p for under in found for p in under}
                return [self.headers[p] for p in sorted(positions)]
        return [h for h in self.headers if any(match(p) for p in self._paths[id(h)])]

    def _under(self, root: str) -> list[int]:
        """The positions of the headers with the path ``root`` or one under it"""
        exact, under = _spans(self._indexpaths, root)
        return self._indexpositions[exact] + self._indexpositions[under]

    def select(
        self,
        patterns: list[Pattern],
        matcher: Callable[[str], Callable[[str], bool]],
        bodies: dict[Pattern, list[str]] | None = None,
        nomatchhint: str | None = None,
    ) -> Selection:
        """The changes ``patterns`` select.

        ``matcher(path)`` returns a function telling whether a file matches
        the file pattern ``path`` (see ``matching``). ``bodies`` has the
        content given with ``=>`` (see ``readbodies``). ``nomatchhint`` is the
        hint for a pattern that matches no changed file.
        """
        selection = Selection()
        for pattern in patterns:
            headers = self.matching(matcher(pattern.path))
            if not headers:
                raise error.Abort(
                    _("%s matches no changed file") % pattern.text, hint=nomatchhint
                )
            if not pattern.partial:
                for header in headers:
                    selection.units.update(self.units(header))
                continue
            for header in headers:
                whole = self.wholefile(header)
                if whole is not None:
                    raise error.Abort(
                        _("%s: cannot select part of %s, %s")
                        % (pattern.text, header.filename(), whole.reason),
                        hint=_("name the whole file, without '@@'"),
                    )
            if pattern.body is not None:
                block = self._target(pattern, headers)
                if block.key in selection.replaced:
                    raise error.Abort(
                        _("%s is given new content twice") % block.location()
                    )
                body = (bodies or {}).get(pattern)
                if body is None:
                    raise error.ProgrammingError("content of %s not read" % pattern)
                selection.replaced[block.key] = block.encode(pattern.text, body)
            elif pattern.regex is not None:
                for block in self._regexblocks(pattern, headers):
                    selection.units.update(block.units())
            else:
                selection.units.update(self._choosewindows(pattern, headers))
        selectedkeys = {unit[0] for unit in selection.units}
        for key in selection.replaced:
            if key in selectedkeys:
                raise error.Abort(
                    _("%s is both selected and given new content")
                    % self.blocks[key].location()
                )
        return selection

    def _listing(self, headers) -> str:
        locations = [b.location() for h in headers for b in self.fileblocks(h)]
        listed = ", ".join(locations[:_MAXLISTED])
        if len(locations) > _MAXLISTED:
            listed += _(" and %d more") % (len(locations) - _MAXLISTED)
        return _("the changes are %s") % listed

    def _windowblocks(self, pattern, window, headers, cuts=True) -> list[Block]:
        """The blocks ``window`` touches, checking that it lines up, and
        unless ``cuts``, that it covers every block it cannot select part of"""
        touched = []
        for header in headers:
            index = self._blockindex[id(header)]
            hit = index.touched(window)
            for block in hit:
                if not cuts and not block.paired and not block.covered(window):
                    location = block.location()
                    raise error.Abort(
                        _("%s selects part of %s, which can only be selected whole")
                        % (pattern.text, location),
                        hint=_(
                            "it removes %d lines and adds %d; select all of it with "
                            "%s, or give the lines it should have with %s=>@FILE"
                        )
                        % (len(block.removed), len(block.added), location, location),
                    )
            if hit and window.old is not None and window.new is not None:
                oldgaps, newgaps = window.old.gaps(), window.new.gaps()
                if not all(index.aligned(o, n) for o, n in zip(oldgaps, newgaps)):
                    raise error.Abort(
                        _("%s: %s does not line up with the changes to %s")
                        % (pattern.text, window, header.filename()),
                        hint=_(
                            "copy both ranges from the same hunk header of a "
                            "current '@prog@ diff'; %s"
                        )
                        % self._listing([header]),
                    )
            touched += hit
        if not touched:
            raise error.Abort(
                _("%s: %s selects no change") % (pattern.text, window),
                hint=self._listing(headers),
            )
        return touched

    def _choosewindows(self, pattern, headers) -> set[tuple]:
        chosen = set()
        for window in pattern.windows:
            for block in self._windowblocks(pattern, window, headers, cuts=False):
                if block.covered(window):
                    chosen.update(block.units())
                else:
                    removed, added = block.touches(window)
                    chosen.update((block.key, row) for row in set(removed) | set(added))
        return chosen

    def _regexblocks(self, pattern, headers) -> list[Block]:
        """The blocks with a changed line that matches the pattern's regex"""
        regex = re.compile(pattern.regex)
        blocks = [b for h in headers for b in self.fileblocks(h) if b.matches(regex)]
        if not blocks:
            raise error.Abort(
                _("%s matches no changed line") % pattern.text,
                hint=self._listing(headers),
            )
        return blocks

    def _target(self, pattern, headers) -> Block:
        """The one block a pattern with ``=>`` gives new content"""
        if pattern.regex is not None:
            candidates = self._regexblocks(pattern, headers)
        else:
            found = {}
            for window in pattern.windows:
                for block in self._windowblocks(pattern, window, headers):
                    found.setdefault(block.key, block)
            candidates = list(found.values())
        if len(candidates) > 1:
            raise error.Abort(
                _("%s matches %d changes, but '=>' gives one change new content")
                % (pattern.text, len(candidates)),
                hint=_("name one of %s")
                % ", ".join(b.location() for b in candidates[:_MAXLISTED]),
            )
        block = candidates[0]
        if pattern.windows and not _covers(block, pattern.windows):
            raise error.Abort(
                _("%s selects part of %s, but '=>' gives a whole change new content")
                % (pattern.text, block.location()),
                hint=_("name all of it: %s") % block.location(),
            )
        return block

    def isselected(self, block, selection: Selection) -> bool:
        """Whether ``selection`` selects any of ``block``"""
        return block.key in selection.replaced or any(
            unit in selection.units for unit in block.units()
        )

    def _rows(self, block, selection: Selection) -> set[int]:
        return {row for row in range(block.rows) if (block.key, row) in selection.units}

    def headerof(self, key: int):
        """The header of the file the block with ``key`` changes"""
        block = self.blocks[key]
        return block.header if isinstance(block, WholeFile) else block.hunk.header

    def selectedblocks(self, selection: Selection, headers=None) -> list[tuple]:
        """``(header, block, rows)`` for each block ``selection`` selects, in
        order. ``rows`` are the selected rows of a block selected in part,
        or None. A file that can only be selected whole is one ``WholeFile``
        block. ``headers``, in order, limits this to those files."""
        result = []
        for header in self.headers if headers is None else headers:
            for block in self._fileblocks[id(header)]:
                if not self.isselected(block, selection):
                    continue
                rows = None
                if block.paired and block.key not in selection.replaced:
                    rows = self._rows(block, selection)
                    if len(rows) == block.rows:
                        rows = None
                result.append((header, block, rows))
        return result

    def _ops(self, block: Block, selection: Selection) -> list[tuple[bytes, bytes]]:
        """The hunk lines (sign, line) that change the block as selected"""
        replaced = selection.replaced.get(block.key)
        removed = [(b"-", line) for line in block.removed]
        if replaced is not None:
            return removed + [(b"+", line) for line in replaced]
        if not block.paired:
            return removed + [(b"+", line) for line in block.added]
        rows = self._rows(block, selection)
        # Rows that are not selected keep their old line, as context.
        ops: list[tuple[bytes, bytes]] = []
        minus: list[tuple[bytes, bytes]] = []
        plus: list[tuple[bytes, bytes]] = []
        for row in range(block.rows):
            old = block.removed[row] if row < len(block.removed) else None
            if row in rows:
                if old is not None:
                    minus.append((b"-", old))
                if row < len(block.added):
                    plus.append((b"+", block.added[row]))
            elif old is not None:
                ops += minus + plus + [(b" ", old)]
                minus, plus = [], []
        return ops + minus + plus

    def chunks(self, selection: Selection, headers=None) -> list:
        """Patch headers and hunks for ``selection``, in the files of
        ``headers`` if given"""
        chunks = []
        current = None
        delta = 0
        for header, block, _rows in self.selectedblocks(selection, headers):
            if header is not current:
                chunks.append(header)
                current, delta = header, 0
            if isinstance(block, WholeFile):
                chunks.extend(header.hunks)
                continue
            ops = self._ops(block, selection)
            chunks.append(_buildhunk(block, ops, delta))
            delta += sum(sign == b"+" for sign, _line in ops)
            delta -= sum(sign == b"-" for sign, _line in ops)
        return chunks

    def patch(self, selection: Selection, headers=None) -> bytes:
        """The patch for ``selection``, in the files of ``headers`` if given

        Rows of a block that are not selected stay as context, and each hunk
        is numbered after what the selected hunks before it add or remove:

        >>> def selected(text, *pats):
        ...     changes = Changes(patch.parsepatch([text]), lambda path: False)
        ...     sel = changes.select(parseall(pats), lambda p: lambda f: f == p)
        ...     out = changes.patch(sel).decode().replace("\\r", "<CR>")
        ...     out = out.replace("\\\\ No newline at end of file", "<no newline>")
        ...     print("\\n".join(out.splitlines()[3:]))
        >>> selected(b'''diff --git a/f b/f
        ... --- a/f
        ... +++ b/f
        ... @@ -1,4 +1,4 @@
        ... -a
        ... -b
        ... -c
        ... +A
        ... +B
        ... +C
        ...  d
        ... @@ -7,2 +7,3 @@
        ...  g
        ... +h2
        ...  h
        ... ''', "f@@-1+1", "f@@-3+3", "f@@+8")
        @@ -1,4 +1,4 @@
        -a
        +A
         b
        -c
        +C
         d
        @@ -7,2 +7,3 @@
         g
        +h2
         h
        >>> selected(b'''diff --git a/f b/f
        ... --- a/f
        ... +++ b/f
        ... @@ -1,2 +0,0 @@
        ... -a
        ... -b
        ... @@ -5,2 +3,3 @@
        ...  e
        ... -f
        ... +F
        ... +G
        ... ''', "f@@-2", "f@@{F}")
        @@ -1,2 +1,1 @@
         a
        -b
        @@ -5,2 +4,3 @@
         e
        -f
        +F
        +G
        >>> selected(b'''diff --git a/f b/f
        ... --- a/f
        ... +++ b/f
        ... @@ -1,2 +1,2 @@
        ... -a\\r
        ... -b\\r
        ... +A\\r
        ... +B\\r
        ... ''', "f@@-2+2")
        @@ -1,2 +1,2 @@
         a<CR>
        -b<CR>
        +B<CR>
        >>> selected(b'''diff --git a/f b/f
        ... --- a/f
        ... +++ b/f
        ... @@ -1,2 +1,2 @@
        ...  a
        ... -b
        ... \\\\ No newline at end of file
        ... +B
        ... \\\\ No newline at end of file
        ... ''', "f@@-2+2")
        @@ -1,2 +1,2 @@
         a
        -b
        <no newline>
        +B
        <no newline>
        """
        fp = io.BytesIO()
        for chunk in self.chunks(selection, headers):
            chunk.write(fp)
        return fp.getvalue()

    def statlines(self, selection: Selection, indent: str = "") -> list[str]:
        """One aligned line per file with selected changes: status, path, line
        counts, and how much of the file is selected, e.g. ``(1 of 2 hunks)``"""
        byfile: dict[int, list] = {}
        for header, block, rows in self.selectedblocks(selection):
            byfile.setdefault(id(header), []).append((block, rows))
        lines = []
        for header in self.headers:
            selected = byfile.get(id(header))
            if not selected:
                continue
            status, source = filestatus(header)
            path = header.filename() + (f" (from {source})" if source else "")
            added = removed = partial = replaced = 0
            for block, rows in selected:
                if isinstance(block, WholeFile):
                    added += sum(h.added for h in header.hunks)
                    removed += sum(h.removed for h in header.hunks)
                elif block.key in selection.replaced:
                    replaced += 1
                    added += len(selection.replaced[block.key])
                    removed += len(block.removed)
                elif rows is not None:
                    partial += 1
                    added += sum(row < len(block.added) for row in rows)
                    removed += sum(row < len(block.removed) for row in rows)
                else:
                    added += len(block.added)
                    removed += len(block.removed)
            note = ""
            if not self.wholefile(header):
                total = len(self.fileblocks(header))
                note = _hunknote(len(selected), total, partial, replaced)
            lines.append((status, path, f"+{added} -{removed}", note))
        if not lines:
            return []
        pathwidth = max(len(line[1]) for line in lines)
        countwidth = max(len(line[2]) for line in lines)
        return [
            f"{indent}{status} {path:<{pathwidth}}  {counts:<{countwidth}}  {note}".rstrip()
            for status, path, counts, note in lines
        ]

    def remainder(self, selection: Selection) -> tuple[list, list, Selection]:
        """``(whole, partial, rest)``: the files ``selection`` selects all of,
        the files it selects part of, and the changes to the latter that it
        leaves out.

        For commands that discard a selection, which give no new content:
        blocks in ``selection.replaced`` are ignored.
        """
        whole, partial, rest = [], [], set()
        for header in self.headers:
            units = set(self.units(header))
            left = units - selection.units
            if left == units:
                continue
            if left:
                partial.append(header)
                rest |= left
            else:
                whole.append(header)
        return whole, partial, Selection(rest)


def selectparts(
    changes: Changes,
    groups: list[list[Pattern]],
    matcher: Callable[[str], Callable[[str], bool]],
    bodies: dict[Pattern, list[str]] | None = None,
    nomatchhint: str | None = None,
) -> list[Selection]:
    """The changes each group of patterns selects, as for ``Changes.select``;
    an empty group selects every change. No change can be selected, or given
    new content, by two groups."""
    owner: dict[tuple, int] = {}
    replacedby: dict[int, int] = {}
    parts = []
    for partno, group in enumerate(groups, 1):
        if group:
            part = changes.select(group, matcher, bodies, nomatchhint)
        else:
            part = changes.everything()
        if not part:
            raise error.Abort(_("part %d selects no changes") % partno)
        for unit in part.units:
            previous = owner.setdefault(unit, partno)
            if previous != partno:
                raise error.Abort(
                    _("%s is selected by part %d and part %d")
                    % (_unitname(changes, unit), previous, partno)
                )
        for key in part.replaced:
            previous = replacedby.setdefault(key, partno)
            if previous != partno:
                raise error.Abort(
                    _("%s is given new content by part %d and part %d")
                    % (changes.blocks[key].location(), previous, partno)
                )
        parts.append(part)
    return parts


@dataclass
class SplitStates:
    """The parts of a split, and what the commit has after each (see
    ``splitstates``)"""

    parts: list[Selection]
    # The part, from 1, that each unit is in
    owner: dict[tuple, int]
    # The new content given to each block, by key: (the part that gives it,
    # the later part that selects the block and so ends it, the lines)
    replacements: dict[int, tuple[int, int, list[bytes]]]
    # The position of each header in ``Changes.headers``, by id
    positions: dict[int, int]

    def changed(self, changes: Changes, partno: int) -> list:
        """The headers of the files part ``partno`` selects changes to or
        gives new content, in order: the only files whose content it changes"""
        part = self.parts[partno - 1]
        keys = {unit[0] for unit in part.units} | part.replaced.keys()
        found = {self.positions[id(changes.headerof(key))] for key in keys}
        return [changes.headers[position] for position in sorted(found)]

    def state(self, changes: Changes, partno: int, headers) -> Selection:
        """The changes to the files of ``headers`` that the parts up to
        ``partno`` contain, with the new content in effect then"""
        units = {
            unit
            for header in headers
            for unit in changes.units(header)
            if self.owner[unit] <= partno
        }
        keys = {block.key for header in headers for block in changes.fileblocks(header)}
        replaced = {}
        for key in keys & self.replacements.keys():
            first, end, lines = self.replacements[key]
            if first <= partno < end:
                replaced[key] = lines
        return Selection(units, replaced)


def splitstates(changes: Changes, parts: list[Selection]) -> SplitStates:
    """The parts of a split, and what the commit has after each.

    ``parts`` select distinct changes (see ``selectparts``). Changes no part
    selects form a last part, so the last part always ends with the
    commit's content. New content given to a block lasts until a later part
    selects the block, which must take it whole.
    """
    owner = {
        unit: partno for partno, part in enumerate(parts, 1) for unit in part.units
    }
    rest = changes.allunits() - set(owner)
    parts = list(parts)
    if rest:
        parts.append(Selection(rest))
        for unit in rest:
            owner[unit] = len(parts)

    for partno, part in enumerate(parts, 1):
        for key in part.replaced:
            block = changes.blocks[key]
            # Every unit has an owner here, and a part cannot select a block
            # it gives new content (see Changes.select).
            owners = {owner[unit] for unit in block.units()}
            earlier = sorted(o for o in owners if o < partno)
            if earlier:
                raise error.Abort(
                    _("%s is given new content in part %d after part %d selected it")
                    % (block.location(), partno, earlier[0])
                )
            if len(owners) > 1:
                raise error.Abort(
                    _(
                        "%s is given new content in part %d, so a later part must "
                        "select all of it"
                    )
                    % (block.location(), partno)
                )

    # Every unit has an owner, and the one later part that selects a block
    # given new content selects all of it (checked above).
    replacements = {
        key: (partno, owner[changes.blocks[key].units()[0]], lines)
        for partno, part in enumerate(parts, 1)
        for key, lines in part.replaced.items()
    }
    positions = {id(header): k for k, header in enumerate(changes.headers)}
    return SplitStates(parts, owner, replacements, positions)


def _unitname(changes: Changes, unit: tuple) -> str:
    block = changes.blocks[unit[0]]
    return block.location() if unit[1] is None else block.location([unit[1]])


class _selectedhunk(patch.recordhunk):
    """A hunk that changes one block as selected.

    Unlike other record hunks, its changed lines can include context, for
    lines of the block that are not selected, so it is given its lengths.
    """

    def __init__(self, *args, oldlen: int, newlen: int) -> None:
        super().__init__(*args)
        self.oldlen = oldlen
        self.newlen = newlen

    def write(self, fd):
        fd.write(
            b"@@ -%d,%d +%d,%d @@%s\n"
            % (
                self.fromline,
                self.oldlen,
                self.toline,
                self.newlen,
                self.proc and (b" " + self.proc),
            )
        )
        fd.write(b"".join(self.before + self.hunk + self.after))

    pretty = write


def _buildhunk(
    block: Block, ops: list[tuple[bytes, bytes]], delta: int
) -> _selectedhunk:
    """A hunk with the lines ``ops`` for ``block``, and the block's context.

    ``delta`` is how many lines the earlier hunks of the file add, net, to
    number the new side.
    """
    orig = block.hunk
    oldlen = block.context + sum(sign != b"+" for sign, _line in ops)
    newlen = block.context + sum(sign != b"-" for sign, _line in ops)
    oldbefore = block.old - len(orig.before)
    newbefore = oldbefore + delta
    return _selectedhunk(
        orig.header,
        oldbefore + (1 if oldlen else 0),
        newbefore + (1 if newlen else 0),
        orig.proc,
        list(orig.before),
        [marked for sign, line in ops for marked in _marked(sign, line)],
        list(orig.after),
        oldlen=oldlen,
        newlen=newlen,
    )


def _marked(sign: bytes, line: bytes) -> list[bytes]:
    if line.endswith(b"\n"):
        return [sign + line]
    return [sign + line + b"\n", b"\\ No newline at end of file\n"]


def _hunknote(touched: int, total: int, partial: int, replaced: int = 0) -> str:
    """Describe how much of a file's hunks a selection covers

    >>> _hunknote(2, 2, 0)
    ''
    >>> _hunknote(1, 2, 0)
    '(1 of 2 hunks)'
    >>> _hunknote(1, 1, 1)
    '(1 of 1 hunk, 1 partial)'
    >>> _hunknote(2, 2, 0, 1)
    '(2 of 2 hunks, 1 with new content)'
    """
    if touched == total and not partial and not replaced:
        return ""
    note = f"{touched} of {total} hunk{'s' if total != 1 else ''}"
    if partial:
        note += f", {partial} partial"
    if replaced:
        note += f", {replaced} with new content"
    return f"({note})"
