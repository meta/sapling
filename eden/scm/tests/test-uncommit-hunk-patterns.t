#require no-eden

uncommit can move part of a commit's changes back to the working copy, named
with hunk patterns or chosen with -i.

  $ eagerepo
  $ enable amend
  $ setconfig diff.git=true
  $ newclientrepo repo
  $ printf 'a1\na2\na3\na4\na5\na6\na7\na8\na9\n' > a
  $ echo k > keep
  $ echo d > del
  $ echo m > moveme
  $ sl commit -Aqm base
  $ printf 'A1\na2\na3\na4\na5\na6\na7\nA8\nA9\n' > a
  $ echo K >> keep
  $ sl rm -q del
  $ sl mv -q moveme moved
  $ echo n > new
  $ sl add new
  $ sl commit -qm work
  $ sl diff -c . a
  diff --git a/a b/a
  --- a/a
  +++ b/a
  @@ -1,9 +1,9 @@
  -a1
  +A1
   a2
   a3
   a4
   a5
   a6
   a7
  -a8
  -a9
  +A8
  +A9

--dry-run lists what would be uncommitted.

  $ sl uncommit 'a@@-8+8' moved --dry-run
  M a                    +1 -1  (1 of 2 hunks, 1 partial)
  R moved (from moveme)  +0 -0
  $ sl log -r . -T '{desc}: {files}\n'
  work: a del keep moved moveme new

Uncommit one line of a block, the first block and a rename. They become
pending changes; the files on disk are not modified, and the new commit
records the rewrite.

  $ sl uncommit 'a@@-9+9' 'a@@{A1}' moved
  M a                    +2 -2  (2 of 2 hunks, 1 partial)
  R moved (from moveme)  +0 -0
  $ sl log -r . -T '{desc}: {files}\n'
  work: a del keep new
  $ sl log -r . -T '{predecessors % "{node|short}"}\n'
  58caab23a595
  $ sl diff -r .^ -r . a
  diff --git a/a b/a
  --- a/a
  +++ b/a
  @@ -5,5 +5,5 @@
   a5
   a6
   a7
  -a8
  +A8
   a9
  $ sl status -C
  M a
  A moved
    moveme
  R moveme
  $ cat a
  A1
  a2
  a3
  a4
  a5
  a6
  a7
  A8
  A9

Pending changes are allowed.

  $ sl amend -q
  $ echo more >> keep
  $ sl uncommit 'a@@-8,2+8,2' new
  M a    +2 -2  (1 of 2 hunks)
  A new  +1 -0
  $ sl log -r . -T '{desc}: {files}\n'
  work: a del keep moved moveme
  $ sl status
  M a
  M keep
  A new

With experimental.uncommitondirtywdir=False, --dry-run without file names
refuses pending changes, as plain uncommit does.

  $ sl uncommit --dry-run --config experimental.uncommitondirtywdir=False
  abort: uncommitted changes
  [255]
  $ sl amend -q

Uncommitting every change removes the commit, as plain uncommit does, unless
--keep is given.

  $ sl uncommit 'a@@{.}' keep del moved new --keep
  M a                    +3 -3
  D del                  +0 -1
  M keep                 +2 -0
  R moved (from moveme)  +0 -0
  A new                  +1 -0
  $ sl log -r . -T '{desc}: [{files}]\n'
  work: []
  $ sl amend -q
  $ sl uncommit 'a@@{.}' keep del moved new
  M a                    +3 -3
  D del                  +0 -1
  M keep                 +2 -0
  R moved (from moveme)  +0 -0
  A new                  +1 -0
  $ sl log -r . -T '{desc}\n'
  base
  $ sl commit -qm work

Errors.

  $ sl uncommit 'a@@-5+5'
  abort: a@@-5+5: -5,1+5,1 selects no change
  (the changes are a@@-1,1+1,1, a@@-8,2+8,2)
  [255]
  $ sl uncommit 'a@@-1+1=>"x"'
  abort: a@@-1+1=>"x": uncommit takes no new content ('=>')
  [255]
  $ sl uncommit -i 'a@@-1+1'
  abort: cannot select part of a file with --interactive
  [255]
  $ sl uncommit -i --dry-run --config ui.interactive=true
  abort: --interactive cannot be used with --dry-run
  [255]
  $ sl uncommit -i --config ui.interface=text < /dev/null
  abort: running non-interactively
  (name the changes to uncommit with hunk patterns instead; see 'sl help uncommit')
  [255]
  $ HGPLAIN=1 sl uncommit -i < /dev/null
  abort: running non-interactively
  (name the changes to uncommit with hunk patterns instead; see 'sl help uncommit')
  [255]
  $ sl log -r . -T '{desc}\n'
  work

Uncommitting one block leaves it pending.

  $ sl uncommit 'a@@-8,2+8,2' --dry-run
  M a  +2 -2  (1 of 2 hunks)
  $ sl uncommit 'a@@-8,2+8,2'
  M a  +2 -2  (1 of 2 hunks)
  $ sl diff a | grep '^[-+][^-+]'
  -a8
  -a9
  +A8
  +A9
  $ sl amend -q
  $ sl status

-i chooses the changes interactively.

  $ sl uncommit -i --config ui.interactive=true --config ui.interface=text << EOF
  > y
  > n
  > y
  > n
  > n
  > n
  > n
  > n
  > EOF
  diff --git a/a b/a
  2 hunks, 3 lines changed
  examine changes to 'a'? [Ynesfdaq?] y
  
  @@ -1,7 +1,7 @@
  -a1
  +A1
   a2
   a3
   a4
   a5
   a6
   a7
  uncommit change 1/5 to 'a'? [Ynesfdaq?] n
  
  @@ -2,8 +2,8 @@
   a2
   a3
   a4
   a5
   a6
   a7
  -a8
  -a9
  +A8
  +A9
  uncommit change 2/5 to 'a'? [Ynesfdaq?] y
  
  diff --git a/del b/del
  deleted file mode 100644
  examine changes to 'del'? [Ynesfdaq?] n
  
  diff --git a/keep b/keep
  1 hunks, 2 lines changed
  examine changes to 'keep'? [Ynesfdaq?] n
  
  diff --git a/moveme b/moved
  rename from moveme
  rename to moved
  examine changes to 'moveme' and 'moved'? [Ynesfdaq?] n
  
  diff --git a/new b/new
  new file mode 100644
  examine changes to 'new'? [Ynesfdaq?] n
  
  M a  +2 -2  (1 of 2 hunks)
  $ sl log -r . -T '{desc}: {files}\n'
  work: a del keep moved moveme new
  $ sl diff -r .^ -r . a
  diff --git a/a b/a
  --- a/a
  +++ b/a
  @@ -1,4 +1,4 @@
  -a1
  +A1
   a2
   a3
   a4
  $ sl diff a
  diff --git a/a b/a
  --- a/a
  +++ b/a
  @@ -5,5 +5,5 @@
   a5
   a6
   a7
  -a8
  -a9
  +A8
  +A9

-i is not a hunk pattern feature, so it works with record.hunk-patterns=false.

  $ sl uncommit -i --config ui.interactive=true --config ui.interface=text --config record.hunk-patterns=false << EOF
  > q
  > EOF
  diff --git a/a b/a
  1 hunks, 1 lines changed
  examine changes to 'a'? [Ynesfdaq?] q
  
  abort: user quit
  [255]

A commit with descendants is restacked, and uncommitting all of it needs
--keep.

  $ enable rebase
  $ setconfig amend.autorestack=no-conflict rebase.experimental.inmemory=true
  $ sl amend -q
  $ echo child > child
  $ sl commit -qAm child
  $ sl prev -q
  [6f1cdd] work
  $ sl uncommit 'a@@-1+1'
  M a  +1 -1  (1 of 2 hunks)
  restacking children automatically (unless they conflict)
  rebasing 116174721d3d "child"
  $ sl log -G -r 'all()' -T '{desc}\n'
  o  child
  │
  @  work
  │
  o  base
  $ sl uncommit 'a@@{.}' keep del moved new --dry-run
  abort: cannot uncommit every change of a commit that has descendants
  (use --keep to leave the commit in the stack, empty)
  [255]

A copy belongs to its destination: uncommitting its source's change keeps the
copy in the commit.

  $ newclientrepo copy
  $ printf 'old\nkeep\n' > src
  $ sl commit -qAm base
  $ sl cp src dst
  $ printf 'new\nkeep\n' > src
  $ sl commit -qm 'Edit src and copy it'
  $ sl uncommit src --dry-run
  M src
  $ sl uncommit 'src@@-1+1'
  M src  +1 -1
  $ sl status --change . --copies
  A dst
    src
  $ sl status
  M src

Hunks with no context between them (diff.unified=0) are separate changes, so
uncommitting one keeps the other in the commit.

  $ newclientrepo zerocontext
  $ printf 'a\nkeep\nb\n' > f
  $ sl commit -qAm base
  $ printf 'A\nkeep\nB\n' > f
  $ sl commit -qm changes
  $ sl uncommit 'f@@-3+3' --config diff.unified=0
  M f  +1 -1  (1 of 2 hunks)
  $ sl cat -r . f
  A
  keep
  b
  $ sl diff | grep '^[-+][^-+]'
  -b
  +B

Diff options that hide whitespace changes do not hide them from uncommit: an
unselected whitespace change stays in the commit.

  $ newclientrepo whitespace
  $ printf 'old\nkeep\nwhite space\n' > f
  $ sl commit -qAm base
  $ printf 'new\nkeep\nwhite  space\n' > f
  $ sl commit -qm changes
  $ sl uncommit -q 'f@@-1+1' --config diff.ignorews=true
  $ sl cat -r . f
  old
  keep
  white  space
  $ sl diff | grep '^[-+][^-+]'
  -old
  +new

Without hunk patterns, --dry-run lists what plain uncommit takes out of the
commit: here only the rename's destination, as plain uncommit leaves the
removal of its source in the commit.

  $ newclientrepo plainpreview
  $ echo src > src
  $ echo keep > keep
  $ sl commit -qAm base
  $ sl mv -q src dst
  $ echo KEEP > keep
  $ sl commit -qm 'Rename src and edit keep'
  $ sl uncommit dst --dry-run
  A dst
  $ sl uncommit dst
  $ sl status --change .
  M keep
  R src
  $ sl status -C
  A dst

An empty commit is removed by plain uncommit; --dry-run has nothing to list, and
succeeds too.

  $ newclientrepo emptyhead
  $ echo a > a
  $ sl commit -qAm base
  $ echo A > a
  $ sl commit -qm edit
  $ sl uncommit -q --keep
  $ sl revert -q --all --no-backup
  $ sl uncommit --dry-run
  $ sl uncommit
  $ sl log -r . -T '{desc}\n'
  base

Uncommitting part of a commit under an uncommitted merge aborts: the new
commit would lose the merge's second parent.

  $ newclientrepo uncommitmerge
  $ echo base > f
  $ sl commit -qAm base
  $ echo other > g
  $ sl commit -qAm other
  $ sl goto -q 'desc(base)'
  $ printf 'base\nx\n' > f
  $ sl commit -qm 'Add x'
  $ sl merge -q 'desc(other)'
  $ sl uncommit 'f@@+2' --dry-run
  abort: cannot uncommit while merging
  [255]

The REPL and the screen interface work for -i too. Changes are chosen as file
patterns choose them: the removed and added line of a pair go together, so what
stays keeps its order, even at the end of a file with no final newline.

  $ newclientrepo uiselect
  $ printf 'a\nb\nc' > f
  $ echo g > g
  $ sl commit -qAm base
  $ printf 'A\nB\nC' > f
  $ echo G > g
  $ sl commit -qm change
  $ sl uncommit -i --config ui.interactive=true --config ui.interface.chunkselector=repl << 'EOF' > $TESTTMP/out
  > select F1.H1.L2
  > confirm
  > EOF
  abort: cannot uncommit only one side of f@@-2,1+2,1
  (choose its removed and added line together)
  [255]
  $ tail -2 $TESTTMP/out
  Selection: files 0/2 (+1 partial), hunks 0/2 (+1 partial), lines 1/8
  chunk-select> confirm
  $ sl uncommit -i --config ui.interactive=true --config ui.interface.chunkselector=repl << 'EOF' > $TESTTMP/out
  > select F1.H1.L2,F1.H1.L5,F1.H1.L3,F1.H1.L6
  > confirm
  > EOF
  $ tail -1 $TESTTMP/out
  M f  +2 -2  (1 of 1 hunk, 1 partial)
  $ sl cat -r . f
  A
  b
  c (no-eol)
  $ sl diff f
  diff --git a/f b/f
  --- a/f
  +++ b/f
  @@ -1,3 +1,3 @@
   A
  -b
  -c
  \ No newline at end of file
  +B
  +C
  \ No newline at end of file
#if tic
  $ cat > $TESTTMP/curses << 'EOF'
  > A
  > TOGGLE
  > X
  > EOF
  $ sl uncommit -i --config ui.interactive=true --config ui.interface=curses --config experimental.crecordtest=$TESTTMP/curses
  M f  +1 -1
  $ sl log -r . -T '{files}\n'
  g
  $ sl status
  M f
#endif

A rename is chosen whole, with its edits: declining one of its hunks aborts.

  $ newclientrepo uirename
  $ printf '1\n2\n3\n' > a
  $ sl commit -qAm base
  $ sl mv -q a b
  $ printf '1\nTWO\n3\n' > b
  $ sl commit -qm 'rename and edit'
  $ sl uncommit -i --config ui.interactive=true --config ui.interface=text << 'EOF'
  > y
  > n
  > EOF
  diff --git a/a b/b
  rename from a
  rename to b
  1 hunks, 1 lines changed
  examine changes to 'a' and 'b'? [Ynesfdaq?] y
  
  @@ -1,3 +1,3 @@
   1
  -2
  +TWO
   3
  uncommit this change to 'b'? [Ynesfdaq?] n
  
  abort: cannot uncommit part of b, a renamed file
  (choose all of its changes or none)
  [255]
  $ sl log -r . -T '{files}\n'
  a b
#if tic
  $ cat > $TESTTMP/curses << 'EOF'
  > l
  > j
  > TOGGLE
  > X
  > EOF
  $ sl uncommit -i --config ui.interactive=true --config ui.interface=curses --config experimental.crecordtest=$TESTTMP/curses
  abort: cannot uncommit part of b, a renamed file
  (choose all of its changes or none)
  [255]
#endif

Naming a rename's destination offers the whole rename, so uncommitting it
takes both sides out of the commit.

  $ newclientrepo uirenamedst
  $ echo src > src
  $ echo keep > keep
  $ sl commit -qAm base
  $ sl mv -q src dst
  $ echo KEEP > keep
  $ sl commit -qm 'Rename src and edit keep'
  $ sl uncommit -i dst --config ui.interactive=true --config ui.interface=text << 'EOF'
  > y
  > EOF
  diff --git a/src b/dst
  rename from src
  rename to dst
  examine changes to 'src' and 'dst'? [Ynesfdaq?] y
  
  R dst (from src)  +0 -0
  $ sl status --change .
  M keep
  $ sl status -C
  A dst
    src
  R src

An edited hunk cannot be expressed as a choice of changes, so it aborts and
the commit is left alone.

  $ newclientrepo uiedit
  $ echo g > g
  $ sl commit -qAm base
  $ echo G > g
  $ sl commit -qm change
  $ cat > $TESTTMP/editor.py << 'EOF'
  > import sys
  > path = sys.argv[1]
  > with open(path, "rb") as f:
  >     data = f.read().replace(b"+G\n", b"+H\n")
  > with open(path, "wb") as f:
  >     f.write(data)
  > EOF
  $ HGEDITOR="python \"$TESTTMP/editor.py\"" sl uncommit -i --config ui.interactive=true --config ui.interface=text << 'EOF'
  > y
  > e
  > EOF
  diff --git a/g b/g
  1 hunks, 1 lines changed
  examine changes to 'g'? [Ynesfdaq?] y
  
  @@ -1,1 +1,1 @@
  -g
  +G
  uncommit this change to 'g'? [Ynesfdaq?] e
  
  abort: edited hunks cannot be used here
  (select the changes without editing them)
  [255]
  $ sl log -r . -T '{files}\n'
  g
