#require no-eden

absorb can take only some changes, named with hunk patterns, and send them to a
chosen commit with --to, or groups of them to chosen commits with --plan.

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
  a@@-1,2+1,2  a  +2 -2  not applied: changes lines from several commits (f519bd53df37, outside the stack); use --to f519bd53df37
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
  abort: --edit-lines cannot be used with hunk patterns, --to or --plan
  [255]
  $ sl absorb 'a@@-1+1=>"x"'
  abort: a@@-1+1=>"x": absorb takes no new content ('=>')
  [255]
  $ echo '{"version": 1, "parts": [{"hunks": "a@@-1+1"}, {"hunks": "a@@{v}"}]}' | sl absorb --plan -
  abort: a@@-1,1+1,1 is selected by part 1 and part 2
  [255]
  $ echo '{"version": 1, "parts": [{"hunks": "a@@-1+1", "to": ""}]}' | sl absorb --plan -
  abort: "to" of part 1 must be a revision, or "inferred"
  [255]
  $ echo '{"version": 1, "parts": [{"hunks": "a@@-1+1", "message": "m"}]}' | sl absorb --plan -
  abort: part 1: absorb does not take "message"
  [255]
  $ echo '{"version": 1, "parts": [{"hunks": "a@@-1+1"}, {"hunks": "rest"}]}' | sl absorb --plan -
  abort: absorb takes no "rest" part
  [255]
  $ echo '{"version": 1, "rev": ".", "parts": [{"hunks": "a@@-1+1"}]}' | sl absorb --plan -
  abort: the plan for absorb takes no "rev"
  [255]
  $ echo '{"version": 1, "parts": [{"hunks": "a@@-1+1"}]}' | sl absorb --plan - 'a@@-1+1'
  abort: give file patterns and --to in the plan or as arguments, not both
  [255]
  $ echo '{"version": 1, "parts": [{"hunks": "a@@-1+1"}]}' | sl absorb --plan - --to .
  abort: give file patterns and --to in the plan or as arguments, not both
  [255]
  $ sl absorb 'a@@-1+1' --to 'desc(base)'
  abort: --to desc(base) is not in the stack absorb can change
  (use a draft commit between the stack base and the working copy parent, or 'inferred')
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
--to picks the destination, and a plan picks one for each group of patterns.
It can be the inferred commit or any later one in the stack (even one that does
not change the file), but not an earlier one. 'inferred', or a part without
"to", keeps absorb's choice.

  $ newclientrepo repo3
  $ printf 'l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\n' > a
  $ echo base > b
  $ sl commit -Aqm base
  $ sl debugmakepublic .
  $ printf 'A1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\n' > a
  $ sl commit -qm C1
  $ printf 'A1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nA9\n' > a
  $ sl commit -qm C2
  $ echo b2 > b
  $ sl commit -qm C3
  $ printf 'x1\nl2\nl3\nl4\nx5\nl6\nl7\nl8\nx9\n' > a
  $ cat > $TESTTMP/to.json << 'EOF'
  > {"version": 1,
  >  "parts": [{"hunks": "a@@-1+1", "to": "desc(C2)"},
  >            {"hunks": "a@@-5+5", "to": "desc(C1)"},
  >            {"hunks": "a@@-9+9"}]}
  > EOF
  $ sl absorb --plan $TESTTMP/to.json --dry-run
  a@@-1,1+1,1  a  +1 -1  -> eb74c25a2f42 C2
  a@@-5,1+5,1  a  +1 -1  -> 06d3d51abf31 C1
  a@@-9,1+9,1  a  +1 -1  -> eb74c25a2f42 C2
  3 of 3 selected changes would be applied
  $ sl absorb 'a@@-9+9' --to 'desc(C1)' --dry-run
  a@@-9,1+9,1  a  +1 -1  not applied: lines are newer than 06d3d51abf31; the earliest valid destination is eb74c25a2f42
  0 of 1 selected changes would be applied; 1 left in the working copy
  [1]

A commit that does not change the file gets the change alone.

  $ sl absorb 'a@@-1+1' --to 'desc(C3)'
  a@@-1,1+1,1  a  +1 -1  -> 87bc7aaf9355 C3
  1 of 1 selected changes applied
  $ sl cat -r 'desc(C2)' a | head -1
  A1
  $ sl cat -r 'desc(C3)' a | head -1
  x1
  $ sl log -G -r 'all()' -T '{desc} {files}\n'
  @  C3 a b
  │
  o  C2 a
  │
  o  C1 a
  │
  o  base a b

Without patterns, --to selects every pending change. A change the commit
cannot take, here to a file it does not have, stays in the working copy.

  $ newclientrepo nopatterns
  $ echo base > g
  $ sl commit -Aqm base
  $ sl debugmakepublic .
  $ printf '1\n2\n' > f
  $ sl commit -Aqm C1
  $ echo x > h
  $ sl commit -Aqm C2
  $ printf 'ONE\n2\n' > f
  $ echo X > h
  $ sl absorb --to 'desc(C1)'
  f@@-1,1+1,1  f  +1 -1  -> e98ea2db857a C1
  h@@-1,1+1,1  h  +1 -1  not applied: eb5b9cf1f2dc does not have this file
  1 of 2 selected changes applied; 1 left in the working copy
  $ sl cat -r 'desc(C1)' f
  ONE
  2
  $ sl status
  M h

An insertion at the end of a file can go to a commit after the one that changed
the line before it, here when that line is from outside the stack.

  $ cd $TESTTMP/eof
  $ sl absorb 'f@@+3' --to .
  f@@-2,0+3,1  f  +1 -0  -> 154f32239397 Change line 2 of e and line 1 of f
  1 of 1 selected changes applied
  $ sl cat -r . f
  F1
  f2
  F3

--to accepts a commit after an older commit removed lines among those a change
touches, as long as no later commit removed any. The hint for a change that
inference cannot place names the earliest commit that can take it.

  $ newclientrepo removed
  $ printf 'a\nx\nb\n' > f
  $ sl commit -Aqm base
  $ sl debugmakepublic .
  $ printf 'A\nx\nb\n' > f
  $ sl commit -qm 'Change line 1'
  $ printf 'A\nb\n' > f
  $ sl commit -qm 'Remove line 2'
  $ printf 'AA\nBB\n' > f
  $ sl absorb 'f@@-1,2+1,2' --dry-run
  f@@-1,2+1,2  f  +2 -2  not applied: changes lines from several commits (686cd3b85ee8, outside the stack); use --to ddac09c891e1
  0 of 1 selected changes would be applied; 1 left in the working copy
  [1]
  $ sl absorb 'f@@-1,2+1,2' --to 'desc("Change line 1")' --dry-run
  f@@-1,2+1,2  f  +2 -2  not applied: 686cd3b85ee8 or a later commit has other lines among these; the earliest valid destination is ddac09c891e1
  0 of 1 selected changes would be applied; 1 left in the working copy
  [1]
  $ sl absorb 'f@@-1,2+1,2' --to .
  f@@-1,2+1,2  f  +2 -2  -> e7e7ed53345e Remove line 2
  1 of 1 selected changes applied
  $ sl cat -r 'desc("Change line 1")' f
  A
  x
  b
  $ sl cat -r . f
  AA
  BB

--to also refuses a commit when a later commit added lines among those a change
touches, even if another commit removed them again: amending the change there
would take those lines out of the later commits.

  $ newclientrepo addedremoved
  $ echo base > g
  $ sl commit -Aqm base
  $ sl debugmakepublic .
  $ printf 'A\nb\n' > f
  $ sl commit -Aqm 'Add f'
  $ printf 'A\nx\nb\n' > f
  $ sl commit -qm 'Add x'
  $ printf 'A\nb\n' > f
  $ sl commit -qm 'Remove x'
  $ printf 'AA\nBB\n' > f
  $ sl absorb 'f@@-1,2+1,2' --to 'desc("Add f")' --dry-run
  f@@-1,2+1,2  f  +2 -2  not applied: 1d0a3bd39722 or a later commit has other lines among these; the earliest valid destination is 7ec636464874
  0 of 1 selected changes would be applied; 1 left in the working copy
  [1]
  $ sl absorb 'f@@-1,2+1,2' --to 'desc("Add x")' --dry-run
  f@@-1,2+1,2  f  +2 -2  not applied: 80a0950e51cd or a later commit has other lines among these; the earliest valid destination is 7ec636464874
  0 of 1 selected changes would be applied; 1 left in the working copy
  [1]
  $ sl absorb 'f@@-1,2+1,2' --to .
  f@@-1,2+1,2  f  +2 -2  -> cc30b6848cb6 Remove x
  1 of 1 selected changes applied
  $ sl cat -r 'desc("Add x")' f
  A
  x
  b
  $ sl cat -r . f
  AA
  BB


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

--to sends a change among identical lines to the commit it names, and only
there.

  $ newclientrepo dupsto
  $ echo base > f
  $ echo old > g
  $ sl commit -qAm base
  $ sl debugmakepublic .
  $ printf 'dup\ndup\nbase\n' > f
  $ sl commit -qm C1
  $ echo h > h
  $ sl commit -qAm C2
  $ echo base > f
  $ echo new > g
  $ sl absorb 'f@@-1' g --to . -Tjson | grep -E '"(label|description)"'
      "label": "f@@-1,1+0,0",
          "description": "C2"
      "label": "g@@-1,1+1,1",
          "description": "C2"
  $ sl cat -r 'desc(C1)' f
  dup
  dup
  base
  $ sl cat -r 'desc(C2)' f
  dup
  base
  $ sl cat -r 'desc(C2)' g
  new

Plan parts can send different lines of one insertion to different commits,
in either order or interleaved, and each commit gets the lines it was sent.

  $ newclientrepo rows
  $ echo base > f
  $ sl commit -qAm base
  $ sl debugmakepublic .
  $ echo 1 > g
  $ sl commit -qAm C1
  $ echo 2 > h
  $ sl commit -qAm C2
  $ printf 'first\nsecond\nbase\n' > f
  $ cat > $TESTTMP/reversed.json << 'EOF'
  > {"version": 1,
  >  "parts": [{"hunks": "f@@+2", "to": "desc(C1)"},
  >            {"hunks": "f@@+1", "to": "desc(C2)"}]}
  > EOF
  $ sl absorb --plan $TESTTMP/reversed.json
  f@@-0,0+2,1  f  +1 -0  -> 987221fb3a71 C1
  f@@-0,0+1,1  f  +1 -0  -> 9ad0c99b3ff9 C2
  2 of 2 selected changes applied
  $ sl cat -r 'desc(C1)' f
  second
  base
  $ sl cat -r 'desc(C2)' f
  first
  second
  base
  $ sl status
  $ printf 'first\nsecond\na\nb\nc\nbase\n' > f
  $ cat > $TESTTMP/interleaved.json << 'EOF'
  > {"version": 1,
  >  "parts": [{"hunks": ["f@@+3", "f@@+5"], "to": "desc(C1)"},
  >            {"hunks": "f@@+4", "to": "desc(C2)"}]}
  > EOF
  $ sl absorb --plan $TESTTMP/interleaved.json
  f@@-2,0+3,1-2,0+5,1  f  +2 -0  -> fcbe96f8021f C1
  f@@-2,0+4,1          f  +1 -0  -> 8556595ea7bc C2
  2 of 2 selected changes applied
  $ sl cat -r 'desc(C1)' f
  second
  a
  c
  base
  $ sl cat -r 'desc(C2)' f
  first
  second
  a
  b
  c
  base
  $ sl status

With --plan, absorb takes its patterns from the plan, as split does, and the
arguments are not list files.

  $ echo '{"version": 1, "parts": [{"hunks": "f"}]}' > $TESTTMP/fplan.json
  $ sl absorb --plan $TESTTMP/fplan.json listfile:$TESTTMP/missing.txt
  abort: give file patterns and --to in the plan or as arguments, not both
  [255]
