# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""'.t' test to Python code transformer

Parse and rewrite '.t' test code in Python.

Syntax rules:

  - Indented ">>>" and "$" blocks are Python or bash code,
    followed by output to test, similar to core `.t` features:

        $ echo 1
        1

        >>> 1 + 1
        2

  - Python code blocks are indented by 4 spaces:

        # This is comment:

            if True:  # This is Python code
                pass

  - Non-indented lines are comments.

        This is a comment.
        # This is another comment.

  - Python code block can embed "$" or ">>>" block:

        if True:
            $ echo 1
            1

  - `#include "path"` at column 0 inlines another `.t` file at transform
    time. The path is resolved relative to the including file and must
    stay inside the top-level test file's directory. The included lines
    run in the same environment (working directory, variables, running
    processes all carry over), and their output is matched as if written
    inline; mismatches are reported against the included file. Files
    that exist only to be included are named `lib-*.t` by convention.

The main function in this module is transform().
"""

from __future__ import annotations

import os
import re
import textwrap
from dataclasses import dataclass, field
from itertools import product
from typing import Callable, List, Optional, Tuple, Union


def transform(
    code: str,
    indent: int = 0,
    prefix: str = "",
    filename: str = "",
    hasfeature: Optional[Callable[[str], bool]] = None,
    registertestcase: Optional[Callable[[str], None]] = None,
    testroot: Optional[str] = None,
) -> str:
    r"""transform .t test code to Python code

    Example:

        >>> print(transform('''begin of .t test:
        ... shell code block with output test:
        ...   $ cat << EOF
        ...   > 1
        ...   > EOF
        ...   1
        ...
        ... python code block with output test:
        ...   >>> def f():
        ...   ...     print(2)
        ...   ... f()
        ...   2
        ...
        ... python code block without output test:
        ...     class A:
        ...         pass
        ...
        ... python code block with shell code block:
        ...     if True:
        ...         $ echo 2
        ...         2
        ...
        ... end of .t test''', filename='a.t'))
        # begin of .t test:
        # shell code block with output test:
        <BLANKLINE>
        checkoutput(sheval('cat << EOF\n1\nEOF\n'), '1\n', src='$ cat << EOF\n> 1\n> EOF\n', srcloc=2, outloc=5, endloc=6, indent=2, filename='a.t')
        <BLANKLINE>
        # python code block with output test:
        <BLANKLINE>
        checkoutput(pydoceval('def f():\n    print(2)\nf()\n') or '', '2\n', src='>>> def f():\n...     print(2)\n... f()\n', srcloc=8, outloc=11, endloc=12, indent=2, filename='a.t')
        <BLANKLINE>
        # python code block without output test:
        <BLANKLINE>
        class A:
            pass
        <BLANKLINE>
        # python code block with shell code block:
        <BLANKLINE>
        if True:
        <BLANKLINE>
            checkoutput(sheval('echo 2\n'), '2\n', src='$ echo 2\n', srcloc=19, outloc=20, endloc=21, indent=8, filename='a.t')
        <BLANKLINE>
        # end of .t test

    With indent:

        >>> print(transform('Foo bar', indent=2))
          # Foo bar

    With indent, prefix and filename:

        >>> print(transform(r'''
        ... #require foo
        ... #if foo
        ...     if True:
        ...         pass
        ...     $ echo 1
        ...     1
        ...     >>> print(2)
        ...     2
        ... #endif
        ... ''',
        ...     indent=4,
        ...     prefix='self.',
        ...     filename='a.py',
        ...     hasfeature=lambda f: True))
        <BLANKLINE>
            #if foo
        <BLANKLINE>
            if True:
                pass
        <BLANKLINE>
            self.checkoutput(self.sheval('echo 1\n'), '1\n', src='$ echo 1\n', srcloc=5, outloc=6, endloc=7, indent=4, filename='a.py')
            self.checkoutput(self.pydoceval('print(2)\n') or '', '2\n', src='>>> print(2)\n', srcloc=7, outloc=8, endloc=9, indent=4, filename='a.py')
        <BLANKLINE>
            #endif
        <BLANKLINE>
    """
    lineinfos = None
    if filename:
        lineinfos = expand_includes(
            code, filename, rootdir=os.path.realpath(testroot) if testroot else None
        )
    code = rewriteblocks(
        code,
        prefix=prefix,
        filename=filename,
        hasfeature=hasfeature,
        registertestcase=registertestcase,
        lineinfos=lineinfos,
    )
    if indent:
        code = textwrap.indent(code, " " * indent)
    return code


@dataclass
class LineInfo:
    line: str
    indent: int
    prompt: str
    # File the line came from, and its 0-based line number in that file.
    # Lines from the top-level test file match the `filename` passed to
    # rewriteblocks; lines pulled in by #include name the included file,
    # so mismatches and autofix point at (and edit) the right file.
    filename: str = field(default="")
    loc: int = field(default=0)

    @classmethod
    def fromline(cls, line: str, filename: str = "", loc: int = 0) -> LineInfo:
        """construct LineInfo from a plain line content"""
        stripped = line.lstrip(" ")
        indent = len(line) - len(stripped)
        prompt = stripped.split(" ", 1)[0]
        return cls(line, indent, prompt, filename, loc)

    def stripindent(self, info: LineInfo) -> str:
        """use self.indent to strip spaces of another LineInfo"""
        return info.line[self.indent :]

    def stripprompt(self, info: LineInfo) -> str:
        """line content without prompt ('  $')"""
        return info.line[self.indent + len(self.prompt) + 1 :]

    def isfollowprompt(self, info: LineInfo) -> bool:
        """test if self belongs to multi-line input starting from 'info'"""
        return info.indent == self.indent and (info.prompt, self.prompt) in (
            ("$", ">"),
            (">>>", "..."),
        )

    def isfollowoutput(self, info: LineInfo) -> bool:
        """test if self belongs to multi-line output matching 'info'"""
        return info.indent <= self.indent and (
            self.indent != info.indent or self.prompt not in ("$", ">>>")
        )


_INCLUDE_RE = re.compile(r'^#include "([^"]+)"\s*$')


def expand_includes(
    code: str,
    filename: str,
    rootdir: Optional[str] = None,
    stack: Optional[List[str]] = None,
    displayname: Optional[str] = None,
) -> List[LineInfo]:
    """Expand `#include "path"` directives into a flat list of LineInfos.

    The path is resolved relative to the directory of the file containing
    the directive (like C's quoted include form: local lookup first). The
    resolved file must stay inside the test root directory: by default the
    top-level test file's directory, widened with the test runner's
    --test-root for trees where nested tests share a setup with parents. Included files may include further files;
    cycles are rejected. Files that exist only to be included are named
    `lib-*.t` by convention; `test-*.t` files are runnable tests, and a
    `lib-*.t` fragment may still be run standalone if it is self-contained.
    """
    # Real paths: a test run through a symlink (a test runner's flat
    # directory of links) includes files next to the real file.
    abspath = os.path.realpath(filename)
    if displayname is None:
        displayname = filename
    if rootdir is None:
        rootdir = os.path.dirname(abspath)
    if stack is None:
        stack = []
    if abspath in stack:
        chain = " -> ".join(os.path.basename(p) for p in stack + [abspath])
        raise ValueError(f"#include cycle: {chain}")
    stack = stack + [abspath]
    result: List[LineInfo] = []
    for loc, line in enumerate(code.splitlines(True)):
        match = _INCLUDE_RE.match(line.rstrip("\n"))
        if match is None:
            result.append(LineInfo.fromline(line, displayname, loc))
            continue
        relpath = match.group(1)
        target = os.path.realpath(os.path.join(os.path.dirname(abspath), relpath))
        if os.path.commonpath([rootdir, target]) != rootdir:
            raise ValueError(
                f'#include "{relpath}" in {filename} escapes the test '
                f"root directory {rootdir}"
            )
        try:
            with open(target, encoding="utf-8") as f:
                included = f.read()
        except FileNotFoundError:
            raise ValueError(
                f'#include "{relpath}" in {filename}: no such file {target}'
            ) from None
        if included and not included.endswith("\n"):
            # The includer's next line must start a line of its own.
            included += "\n"
        result.extend(expand_includes(included, target, rootdir, stack))
    return result


def rewriteblocks(
    code: str,
    prefix: str = "",
    filename: str = "",
    hasfeature: Optional[Callable[[str], bool]] = None,
    registertestcase: Optional[Callable[[str], None]] = None,
    lineinfos: Optional[List[LineInfo]] = None,
) -> str:
    r"""rewrite "obvious" blocks (ex. '$', '>>>') to python code

    prefix is the Python code that resolves to an object with the following
    attributes: require, checkoutput, sheval, pydoceval.

    shell block ($) and python block (>>>) are rewritten:

        >>> print(rewriteblocks('''start
        ...   $ false
        ...   [1]
        ...   $ echo 1
        ...   > echo ' 2' '  $ 3'
        ...   1
        ...    2
        ...     $ 3
        ... inline python
        ...   >>> def f():
        ...   ...     return 3
        ...   >>> f()
        ...   3
        ...
        ...   >>> f() + 3
        ...   6
        ... end'''))
        # start
        <BLANKLINE>
        checkoutput(sheval('false\n'), '[1]\n', src='$ false\n', srcloc=1, outloc=2, endloc=3, indent=2, filename='')
        checkoutput(sheval("echo 1\necho ' 2' '  $ 3'\n"), '1\n 2\n  $ 3\n', src="$ echo 1\n> echo ' 2' '  $ 3'\n", srcloc=3, outloc=5, endloc=8, indent=2, filename='')
        <BLANKLINE>
        # inline python
        <BLANKLINE>
        checkoutput(pydoceval('def f():\n    return 3\n') or '', '', src='>>> def f():\n...     return 3\n', srcloc=9, outloc=11, endloc=11, indent=2, filename='')
        checkoutput(pydoceval('f()\n') or '', '3\n', src='>>> f()\n', srcloc=11, outloc=12, endloc=13, indent=2, filename='')
        <BLANKLINE>
        checkoutput(pydoceval('f() + 3\n') or '', '6\n', src='>>> f() + 3\n', srcloc=14, outloc=15, endloc=16, indent=2, filename='')
        <BLANKLINE>
        # end

    macros like #if and #require are evaluated at "compile" time:

        >>> print(rewriteblocks('''#require git no-windows
        ... #require fsmonitor
        ...
        ...   $ echo 1
        ...   1
        ... #if tar
        ...   $ echo 2
        ...   2
        ... #if foo
        ...   $ echo 3
        ...   3
        ... #endif
        ... #else
        ...   $ echo 4
        ...   4
        ... #endif
        ...   $ echo 5
        ...   5
        ... #if no-tar
        ...   $ echo 6
        ...   6
        ... #if foo
        ...   $ echo 7
        ...   7
        ... #endif
        ... #endif
        ... end''', hasfeature=lambda f: f in ['git', 'fsmonitor', 'tar']))
        raise __import__("unittest").SkipTest('missing feature: no-windows')
        <BLANKLINE>
        checkoutput(sheval('echo 1\n'), '1\n', src='$ echo 1\n', srcloc=3, outloc=4, endloc=5, indent=2, filename='')
        <BLANKLINE>
        #if tar
        <BLANKLINE>
        checkoutput(sheval('echo 2\n'), '2\n', src='$ echo 2\n', srcloc=6, outloc=7, endloc=8, indent=2, filename='')
        <BLANKLINE>
        #if foo
        <BLANKLINE>
        #endif
        <BLANKLINE>
        #endif
        <BLANKLINE>
        checkoutput(sheval('echo 5\n'), '5\n', src='$ echo 5\n', srcloc=16, outloc=17, endloc=18, indent=2, filename='')
        <BLANKLINE>
        #if no-tar
        <BLANKLINE>
        #endif
        <BLANKLINE>
        # end

    #testcases and associated #if macros are evaluated at runtime

        >>> print(rewriteblocks('''#testcases case1 case2
        ... #if case1
        ...   $ echo case1
        ... #else
        ...   $ echo not case1
        ... #endif
        ... #if case2
        ...   $ echo case2
        ... #endif
        ...   $ echo shared
        ... end''', registertestcase=lambda _case: None))
        #if case1
        <BLANKLINE>
        if all([t.hasfeature(f) for f in 'case1'.split()]):
        <BLANKLINE>
            checkoutput(sheval('echo case1\n'), '', src='$ echo case1\n', srcloc=2, outloc=3, endloc=3, indent=2, filename='')
        <BLANKLINE>
        #else
        else:
        <BLANKLINE>
            checkoutput(sheval('echo not case1\n'), '', src='$ echo not case1\n', srcloc=4, outloc=5, endloc=5, indent=2, filename='')
        <BLANKLINE>
        #endif
        #if case2
        <BLANKLINE>
        if all([t.hasfeature(f) for f in 'case2'.split()]):
        <BLANKLINE>
            checkoutput(sheval('echo case2\n'), '', src='$ echo case2\n', srcloc=7, outloc=8, endloc=8, indent=2, filename='')
        <BLANKLINE>
        #endif
        <BLANKLINE>
        checkoutput(sheval('echo shared\n'), '', src='$ echo shared\n', srcloc=9, outloc=10, endloc=10, indent=2, filename='')
        <BLANKLINE>
        # end

    """
    # preprocess - get indent and prompt ('$' or '>>>') info
    if lineinfos is None:
        lineinfos = [
            LineInfo.fromline(line, filename, i)
            for i, line in enumerate(code.splitlines(True))
        ]
    n = len(lineinfos)

    # translate '$', '>>>' blocks to python code
    newlines = []
    i = 0

    # push a blank line to between block types
    lastblocktype = None

    def maybeseparate(blocktype):
        nonlocal lastblocktype
        if lastblocktype != blocktype and newlines and newlines[-1] != "\n":
            newlines.append("\n")
        lastblocktype = blocktype

    # "#if" support:
    # conditionstack is used for keeping a stack of "#if" results.
    # Each element it contains has a pair of bools that shows the result of
    # evaluating the last "#if" value on the first part of the value and the
    # result of "and"ing all the first values on the stack on the second one.
    # The meaning of these values is as follow:
    # - True: lines should be taken until #else or #endif
    # - False: lines should be ignored until #else or #endif
    # If it's empty, it means there are no "#if"s.
    conditionstack: List[Tuple[bool, bool]] = []

    def conditionstacktopeval() -> bool:
        nonlocal conditionstack
        return conditionstack[-1][1] if conditionstack else True

    extraindent = 0

    def appendline(line):
        if conditionstacktopeval():
            if extraindent:
                line = " " * (4 * extraindent) + line
            newlines.append(line)

    ifstack = []

    testcases = []
    testcase_feature_names = set()

    def is_rawfeatures_for_testcases(rawfeatures):
        features = set(rawfeatures.replace("no-", "").split())
        return features.issubset(testcase_feature_names)

    def continues(k: int) -> bool:
        """whether line k directly follows line k - 1 in the same file"""
        prev, cur = lineinfos[k - 1], lineinfos[k]
        return cur.filename == prev.filename and cur.loc == prev.loc + 1

    while i < n:
        info = lineinfos[i]
        nexti = i + 1
        # convert "$" (sh) or ">>>" (py) block
        if info.indent >= 2 and info.prompt in {"$", ">>>"}:
            srcloc = i
            j = i + 1
            # A block never crosses a file boundary: lines from another
            # #include'd file, or from another copy of the same file, are
            # not this block's continuation or output.
            while j < n and continues(j) and lineinfos[j].isfollowprompt(info):
                j += 1
            outloc = j
            while j < n and continues(j) and lineinfos[j].isfollowoutput(info):
                j += 1
            endloc = j
            # source code with prompt, unindented
            src = "".join(info.stripindent(l) for l in lineinfos[srcloc:outloc])
            # source code without prompt
            code = "".join(info.stripprompt(l) for l in lineinfos[srcloc:outloc])
            # reference output
            out = "".join(info.stripindent(l) for l in lineinfos[outloc:endloc])
            if info.prompt == "$":
                code = f"{prefix}sheval({repr(code)})"
            else:
                code = f"{prefix}pydoceval({repr(code)}) or ''"
            # Line numbers and filename refer to the file the block came
            # from (the top-level test, or a file it #includes), so
            # mismatches and autofix edit that file.
            blockfile = info.filename or filename
            # The block is consecutive lines of its own file, so its
            # output's line numbers follow on from its source's.
            srcloc_v = info.loc
            outloc_v = srcloc_v + (outloc - srcloc)
            endloc_v = srcloc_v + (endloc - srcloc)
            # checkoutput with output
            code = f"{prefix}checkoutput({code}, {repr(out)}, src={repr(src)}, srcloc={srcloc_v}, outloc={outloc_v}, endloc={endloc_v}, indent={info.indent}, filename={repr(blockfile)})"
            assert "\n" not in code  # \n should be escaped

            maybeseparate("checkoutput")
            # -4 spaces to match indented python code
            appendline(f"{' ' * max(info.indent - 4, 0)}{code}\n")
            nexti = j
        elif info.indent >= 4:
            # indented Python code
            maybeseparate("python")
            appendline(info.line[4:])
        elif info.line.startswith("#require "):
            maybeseparate("require")
            features = info.line[9:].split()
            if hasfeature is None:
                missing = features
            else:
                missing = [f for f in features if not hasfeature(f)]
            if missing:
                msg = f"missing feature: {' '.join(missing)}"
                appendline(f'raise __import__("unittest").SkipTest({repr(msg)})\n')
        elif info.line.startswith("#testcases"):
            assert registertestcase is not None
            newcases = parse_testcases(info.line)
            for testcase in newcases:
                if isinstance(testcase, str):
                    testcase_feature_names.update([testcase])
                else:
                    testcase_feature_names.update(testcase)
                registertestcase(testcase)
            testcases.extend(newcases)
        elif info.line.startswith("#if "):
            maybeseparate("if")
            rawfeatures = info.line[4:].strip()
            features = rawfeatures.split()
            appendline(info.line)
            ifstack.append(rawfeatures)

            if is_rawfeatures_for_testcases(rawfeatures):
                maybeseparate("python")
                appendline(
                    f"if all([t.hasfeature(f) for f in '{rawfeatures}'.split()]):\n"
                )
                extraindent += 1
                condition = True
            elif hasfeature and all(hasfeature(f) for f in features):
                condition = True
            else:
                condition = False
            conditionstack.append((condition, condition and conditionstacktopeval()))
        elif info.line == "#else\n":
            maybeseparate("if")
            if is_rawfeatures_for_testcases(ifstack[-1]):
                maybeseparate("python")
                extraindent -= 1
                appendline(info.line)
                appendline(f"else:\n")
                extraindent += 1
            elif conditionstack:
                condition = not conditionstack[-1][0]
                conditionstack.pop()
                conditionstack.append(
                    (condition, condition and conditionstacktopeval())
                )
                appendline(info.line)
        elif info.line == "#endif\n":
            maybeseparate("if")
            try:
                conditionstack.pop()
            except IndexError as e:
                raise e

            if is_rawfeatures_for_testcases(ifstack.pop()):
                extraindent -= 1

            appendline(info.line)
        elif info.line.strip():
            where = f"{info.filename}:{info.loc + 1}" if info.filename else f"line {i}"
            assert info.indent < 2, (
                f"invalid indentation at {where} (2-space for $ or >>> blocks, 4-space for Python blocks): {info.line.strip()}"
            )
            # Otherwise, it's a comment.
            maybeseparate("comment")
            appendline(f"# {info.line}")
        else:
            # Empty line
            appendline(info.line)
        i = nexti

    return "".join(newlines)


def parse_testcases(testcases: str) -> List[Union[str, Tuple[str]]]:
    r"""Helper function to parse "#testcases " directive.

    Support of the previous syntax where a list of simple test cases are provided:

        >>> parse_testcases("#testcases CASE1 CASE2")
        ['CASE1', 'CASE2']

    Support of parsing the string as Python code when seeing "(":

        >>> parse_testcases("#testcases('FEATURE_1', 'FEATURE_2')")
        ['FEATURE_1', 'FEATURE_2']

    With Python code, we can combine different cases to get a mixed testcase consisting of
    independent features:

        >>> parse_testcases("#testcases(*product(['FEATURE_1', None], ['FEATURE_2', None]))")
        [('FEATURE_1', 'FEATURE_2'), ('FEATURE_1', None), (None, 'FEATURE_2'), (None, None)]

    """
    prefix = "#testcases "

    if testcases.startswith(prefix):
        return testcases[len(prefix) :].split()

    # treat it as a python expression to evaluate
    # ignore the leading "#"
    python_str = testcases[1:]

    res = eval(python_str, {"product": product, "testcases": lambda *args: args})

    return list(res)
