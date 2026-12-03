#require no-eden

uncommit can move part of a commit's changes back to the working copy, named
with file patterns.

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

A commit with descendants is restacked, and uncommitting all of it needs
--keep.

  $ enable rebase
  $ setconfig amend.autorestack=no-conflict rebase.experimental.inmemory=true
  $ sl amend -q
  $ echo child > child
  $ sl commit -qAm child
  $ sl prev -q
  [7016e3] work
  $ sl uncommit 'a@@-1+1'
  M a  +1 -1  (1 of 2 hunks)
  restacking children automatically (unless they conflict)
  rebasing bdc55431a9df "child"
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
