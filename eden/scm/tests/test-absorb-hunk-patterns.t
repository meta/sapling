#require no-eden

absorb can take only some changes, named with hunk patterns.

  $ eagerepo
  $ enable absorb amend rebase
  $ setconfig rebase.experimental.inmemory=True diff.git=true amend.autorestack=no-conflict
  $ newclientrepo repo

A stack where each commit owns some lines of one file, plus a second file.

  $ printf 'p1\np2\np3\np4\np5\np6\np7\np8\np9\n' > a
  $ echo base > b
  $ sl commit -Aqm base
  $ sl debugmakepublic .
  $ printf 'X1\np2\np3\np4\np5\np6\np7\np8\np9\n' > a
  $ sl commit -qm 'Change line 1'
  $ printf 'X1\np2\np3\np4\np5\np6\np7\np8\nY9\n' > a
  $ echo b2 > b
  $ sl commit -qm 'Change line 9 and b'

Fix both changed lines, an untouched public line, add a file, and edit b.

  $ printf 'x1\np2\np3\np4\nq5\np6\np7\np8\ny9\n' > a
  $ echo b3 > b
  $ echo new > new
  $ sl add -q new

--dry-run reports where each selected change would go, and why the others
cannot, without changing anything.

  $ sl absorb 'a@@-1+1' 'a@@{5}' 'a@@-9+9' new --dry-run
  a@@-1,1+1,1  a    +1 -1  -> e3f5efd4e578 Change line 1
  a@@-5,1+5,1  a    +1 -1  not applied: changes lines from outside the stack
  a@@-9,1+9,1  a    +1 -1  -> a5301c52a3cb Change line 9 and b
  new          new         not applied: absorb only moves edits to existing text files; use amend --to
  2 of 4 selected changes would be applied; 2 left in the working copy
  $ sl status
  M a
  M b
  A new

Absorb only the first line. Everything else stays in the working copy.

  $ sl absorb 'a@@-1+1'
  a@@-1,1+1,1  a  +1 -1  -> f519bd53df37 Change line 1
  1 of 1 selected changes applied
  $ sl log -r 'draft()' -T '{desc}: {files}\n'
  Change line 1: a
  Change line 9 and b: a b
  $ sl cat -r 'desc("Change line 1")' a | head -1
  x1
  $ sl diff a | grep '^[-+][^-+]'
  -p5
  +q5
  -Y9
  +y9

A change that touches lines from two commits is not split between them by
guessing; it is left in the working copy.

  $ sl revert -q --all --no-backup
  $ rm new
  $ printf 'z1\nz2\np3\np4\np5\np6\np7\np8\nY9\n' > a
  $ sl absorb 'a@@-1,2+1,2'
  a@@-1,2+1,2  a  +2 -2  not applied: changes lines from several commits (f519bd53df37, outside the stack)
  0 of 1 selected changes applied; 1 left in the working copy
  [1]

Lines of a block that removes as many lines as it adds can be absorbed one by
one.

  $ sl absorb 'a@@-1+1' --dry-run
  a@@-1,1+1,1  a  +1 -1  -> f519bd53df37 Change line 1
  1 of 1 selected changes would be applied

Descendants of the rewritten commits are restacked as amend.autorestack says.

  $ sl revert -q --all --no-backup
  $ sl goto -q 'desc("Change line 1")'
  $ printf 'w1\np2\np3\np4\np5\np6\np7\np8\np9\n' > a
  $ sl absorb 'a@@-1+1'
  a@@-1,1+1,1  a  +1 -1  -> d34611a14021 Change line 1
  1 of 1 selected changes applied
  restacking children automatically (unless they conflict)
  rebasing e7fd550fdf59 "Change line 9 and b"
  merging a
  $ sl log -G -r 'all()' -T '{desc}\n'
  o  Change line 9 and b
  │
  @  Change line 1
  │
  o  base
  $ sl status

With -Tjson, standard output has only the report, which names the new
versions of the commits; other output goes to standard error.

  $ printf 'u1\np2\np3\np4\np5\np6\np7\np8\np9\n' > a
  $ sl absorb 'a@@-1+1' -Tjson > $TESTTMP/report.json
  restacking children automatically (unless they conflict)
  rebasing 0dc2510b5ae6 "Change line 9 and b"
  merging a
  >>> import json, os
  >>> report = json.load(open(os.path.join(os.environ["TESTTMP"], "report.json")))
  >>> [(e["label"], [c["description"] for c in e["applied"]], e["reason"]) for e in report]
  [('a@@-1,1+1,1', ['Change line 1'], None)]
  $ sl log -r . -T '{node}\n' > $TESTTMP/node
  >>> report[0]["applied"][0]["node"] == open(os.path.join(os.environ["TESTTMP"], "node")).read().strip()
  True

The JSON report is written even if restacking fails after the commits are
rewritten.

  $ cat > $TESTTMP/failrestack.py << 'EOF'
  > from sapling import error, extensions, rewriteutil
  > def uisetup(ui):
  >     def fail(orig, *args, **kwargs):
  >         raise error.Abort("restack failed")
  >     extensions.wrapfunction(rewriteutil, "restackdescendants", fail)
  > EOF
  $ newclientrepo restackfail
  $ printf 'l1\nl2\n' > f
  $ sl commit -Aqm base
  $ sl debugmakepublic .
  $ printf 'L1\nl2\n' > f
  $ sl commit -qm 'Change line 1'
  $ echo other > g
  $ sl commit -Aqm 'Add g'
  $ sl prev -q
  [d84c9d] Change line 1
  $ printf 'M1\nl2\n' > f
  $ sl absorb 'f@@-1+1' -Tjson --config extensions.failrestack=$TESTTMP/failrestack.py > $TESTTMP/report2.json
  abort: restack failed
  [255]
  >>> report = json.load(open(os.path.join(os.environ["TESTTMP"], "report2.json")))
  >>> [(e["label"], [c["description"] for c in e["applied"]]) for e in report]
  [('f@@-1,1+1,1', ['Change line 1'])]
  $ sl cat -r 'desc("Change line 1") & .' f
  M1
  l2
  $ cd $TESTTMP/repo

Errors are reported before anything changes.

  $ printf 'v1\np2\np3\np4\np5\np6\np7\np8\np9\n' > a
  $ sl absorb 'a@@-1+1' -e
  abort: --edit-lines cannot be used with hunk patterns
  [255]
  $ sl absorb 'a@@-1+1=>"x"'
  abort: a@@-1+1=>"x": absorb takes no new content ('=>')
  [255]
  $ sl status
  M a

If restacking a descendant would conflict, it is left behind, as amend leaves
it.

  $ newclientrepo repo2
  $ printf 'l1\nl2\nl3\n' > c
  $ sl commit -Aqm base
  $ sl debugmakepublic .
  $ printf 'A\nl2\nl3\n' > c
  $ sl commit -qm 'Change c line 1'
  $ printf 'A\nB\nl3\n' > c
  $ sl commit -qm 'Change c line 2'
  $ sl prev -q
  [d611d0] Change c line 1
  $ printf 'AA\nl2\nl3\n' > c
  $ sl absorb 'c@@-1+1'
  c@@-1,1+1,1  c  +1 -1  -> 2cad57f96eb6 Change c line 1
  1 of 1 selected changes applied
  restacking children automatically (unless they conflict)
  rebasing 5c97a4c215f4 "Change c line 2"
  merging c
  restacking would create conflicts (hit merge conflicts in c), so you must run it manually
  (run `sl restack` manually to restack this commit's children)
  $ sl log -G -r 'all()' -T '{desc}\n'
  @  Change c line 1
  │
  │ o  Change c line 2
  │ │
  │ x  Change c line 1
  ├─╯
  o  base

A deletion of lines from the stack and from outside it is absorbed in part:
the lines from outside the stack stay removed in the working copy.

  $ newclientrepo partial
  $ printf 'a\nb\nc\n' > f
  $ sl commit -Aqm base
  $ sl debugmakepublic .
  $ printf 'A\nb\nc\n' > f
  $ sl commit -qm 'Change line 1'
  $ printf 'c\n' > f
  $ sl absorb 'f@@-1,2' --dry-run
  f@@-1,2+0,0  f  +0 -2  -> c3737c4cf665 Change line 1 (partly applied; the rest changes lines from outside the stack)
  1 of 1 selected changes would be applied (1 only in part); 1 left in the working copy
  $ sl absorb 'f@@-1,2'
  f@@-1,2+0,0  f  +0 -2  -> a3573703204e Change line 1 (partly applied; the rest changes lines from outside the stack)
  1 of 1 selected changes applied (1 only in part); 1 left in the working copy
  $ sl diff | grep '^[-+][^-+]'
  -b

An insertion at the end of a file is next to the file's last line: it goes to
the commit that changed that line, and stays if that line is from outside the
stack.

  $ newclientrepo eof
  $ printf 'e1\ne2\n' > e
  $ printf 'f1\nf2\n' > f
  $ sl commit -Aqm base
  $ sl debugmakepublic .
  $ printf 'e1\nE2\n' > e
  $ printf 'F1\nf2\n' > f
  $ sl commit -qm 'Change line 2 of e and line 1 of f'
  $ printf 'e1\nE2\nE3\n' > e
  $ printf 'F1\nf2\nF3\n' > f
  $ sl absorb 'e@@+3' 'f@@+3' --dry-run
  e@@-2,0+3,1  e  +1 -0  -> 689c46d525d3 Change line 2 of e and line 1 of f
  f@@-2,0+3,1  f  +1 -0  not applied: inserted next to lines from outside the stack
  1 of 2 selected changes would be applied; 1 left in the working copy

Absorbing only the change absorb can place leaves the other pending.

  $ sl absorb 'e@@+3'
  e@@-2,0+3,1  e  +1 -0  -> e99eaedf9c01 Change line 2 of e and line 1 of f
  1 of 1 selected changes applied
  $ sl cat -r . e
  e1
  E2
  E3

A commit that the absorbed change leaves empty is dropped, and the report says
so instead of naming it as the destination.

  $ newclientrepo dropped
  $ echo keep > f
  $ sl commit -Aqm base
  $ sl debugmakepublic .
  $ printf 'keep\nx\n' > f
  $ sl commit -qm 'Add x'
  $ echo keep > f
  $ sl absorb 'f@@-2' -Tjson > $TESTTMP/dropped.json
  >>> [e] = json.load(open(os.path.join(os.environ["TESTTMP"], "dropped.json")))
  >>> e["applied"], [c["description"] for c in e["dropped"]], e["reason"]
  ([], ['Add x'], None)
  $ sl log -r 'draft()' -T '{desc}\n'
  $ sl log -r . -T '{desc}\n'
  base
  $ sl status
  $ printf 'keep\ny\n' > f
  $ sl commit -qm 'Add y'
  $ echo keep > f
  $ sl absorb 'f@@-2'
  f@@-2,1+1,0  f  +0 -1  -> 8ebe5b6e4c3b Add y (became empty and was dropped)
  1 of 1 selected changes applied

A selected change is absorbed where the selection puts it, even among identical
lines that a new diff of the selected content could match differently.

  $ newclientrepo dups
  $ echo base > f
  $ sl commit -qAm base
  $ sl debugmakepublic .
  $ printf 'dup\ndup\nbase\n' > f
  $ sl commit -qm 'Add dups'
  $ echo base > f
  $ sl absorb 'f@@-1'
  f@@-1,1+0,0  f  +0 -1  -> 03a147e1f3ca Add dups
  1 of 1 selected changes applied
  $ sl cat -r . f
  dup
  base
  $ sl diff
  diff --git a/f b/f
  --- a/f
  +++ b/f
  @@ -1,2 +1,1 @@
  -dup
   base

An uncommitted merge aborts: rewriting the commits under it would lose its
second parent.

  $ newclientrepo absorbmerge
  $ echo base > f
  $ sl commit -qAm base
  $ sl debugmakepublic .
  $ echo other > g
  $ sl commit -qAm other
  $ sl goto -q 'desc(base)'
  $ printf 'base\nx\n' > f
  $ sl commit -qm 'Add x'
  $ sl merge -q 'desc(other)'
  $ printf 'base\nX\n' > f
  $ sl absorb 'f@@-2+2' --dry-run
  abort: cannot absorb while merging
  [255]
