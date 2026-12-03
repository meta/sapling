#require no-eden

revert can discard part of a file's changes with hunk patterns.

  $ eagerepo
  $ setconfig diff.git=true

  $ newclientrepo repo
  $ printf 'a1\na2\na3\na4\na5\na6\na7\na8\n' > a
  $ echo b > b
  $ sl commit -qAm base
  $ printf 'A1\na2\na3\na4\na5\na6\nA7\na8\n' > a
  $ echo B > b
  $ echo new > c
  $ sl add -q c

Discard one of the two changes to a, and all of b. a keeps its other change,
with a backup of what it had; b is reverted as usual.

  $ sl revert 'a@@-7+7' b --dry-run
  M a  +1 -1  (1 of 2 hunks)
  M b  +1 -1
  $ sl revert 'a@@-7+7' --dry-run -v
  diff --git a/a b/a
  --- a/a
  +++ b/a
  @@ -2,7 +2,7 @@
   a2
   a3
   a4
   a5
   a6
  -a7
  +A7
   a8
  $ sl revert 'a@@-7+7' b
  M a  +1 -1  (1 of 2 hunks)
  M b  +1 -1
  $ cat a
  A1
  a2
  a3
  a4
  a5
  a6
  a7
  a8
  $ cat a.orig
  A1
  a2
  a3
  a4
  a5
  a6
  A7
  a8
  $ sl status
  M a
  A c
  ? a.orig
  ? b.orig
  $ rm a.orig b.orig

Lines can be discarded one by one in blocks that remove as many lines as they
add, or that only add or only remove lines.

  $ printf 'one\ntwo\nthree\n' > c
  $ sl revert 'c@@+2' --no-backup
  A c  +1 -0  (1 of 1 hunk, 1 partial)
  $ cat c
  one
  three
  $ printf 'X1\nX2\na2\na3\na4\na5\na6\nA7\na8\n' > a
  $ sl diff a
  diff --git a/a b/a
  --- a/a
  +++ b/a
  @@ -1,8 +1,9 @@
  -a1
  +X1
  +X2
   a2
   a3
   a4
   a5
   a6
  -a7
  +A7
   a8
  $ sl revert 'a@@-1,1+1,2' --no-backup
  M a  +2 -1  (1 of 2 hunks)

With -r REV, the changes are those since REV, numbered as 'sl diff -r REV'
numbers them, and the working copy parent does not move.

  $ sl commit -qAm second
  $ printf 'A1\na2\na3\na4\na5\na6\nA7\nA8\n' > a
  $ sl diff -r 'desc(base)' a
  diff --git a/a b/a
  --- a/a
  +++ b/a
  @@ -1,8 +1,8 @@
  -a1
  +A1
   a2
   a3
   a4
   a5
   a6
  -a7
  -a8
  +A7
  +A8
  $ sl revert -r 'desc(base)' 'a@@-1+1' --no-backup
  M a  +1 -1  (1 of 2 hunks)
  $ cat a
  a1
  a2
  a3
  a4
  a5
  a6
  A7
  A8
  $ sl log -r . -T '{desc}\n'
  second

Reverting a copy reverts only the copy, not an edit of its source.

  $ newclientrepo copy
  $ printf 'old\nkeep\n' > src
  $ printf 'o1\nkeep\no2\n' > other
  $ sl commit -qAm base
  $ sl cp src dst
  $ printf 'new\nkeep\n' > src
  $ printf 'O1\nkeep\nO2\n' > other
  $ sl revert dst 'other@@-1+1' --no-backup
  C dst (from src)  +0 -0
  M other           +1 -1  (1 of 2 hunks)
  $ sl status --copies
  M other
  M src
  ? dst
  $ cat src
  new
  keep

Hunks with no context between them (diff.unified=0) are separate changes, so
reverting one keeps the other.

  $ newclientrepo zerocontext
  $ printf 'a\nkeep\nb\n' > f
  $ sl commit -qAm base
  $ printf 'A\nkeep\nB\n' > f
  $ sl revert 'f@@-3+3' --no-backup --config diff.unified=0
  M f  +1 -1  (1 of 2 hunks)
  $ cat f
  A
  keep
  b

Diff options that hide whitespace changes do not hide them from revert: an
unselected whitespace change is kept, whether or not it is the file's only
other change.

  $ newclientrepo whitespace
  $ printf 'old\nkeep\nwhite space\nlast\n' > f
  $ sl commit -qAm base
  $ printf 'new\nkeep\nwhite  space\nlast\n' > f
  $ sl revert -q 'f@@-1+1' --no-backup --config diff.ignorews=true
  $ cat f
  old
  keep
  white  space
  last
  $ printf 'new\nkeep\nwhite  space\nLAST\n' > f
  $ sl revert -q 'f@@-1+1' --no-backup --config diff.ignorews=true
  $ cat f
  old
  keep
  white  space
  LAST

A pattern that selects all of a file's changes reverts the file as plain revert
does, with a backup.

  $ newclientrepo whole
  $ printf 'a\nb\n' > f
  $ sl commit -qAm base
  $ printf 'A\nb\n' > f
  $ sl revert 'f@@-1+1'
  M f  +1 -1
  $ cat f
  a
  b
  $ cat f.orig
  A
  b
  $ sl status
  ? f.orig

Errors.

  $ sl revert 'a@@-1+1' --all
  abort: --all cannot be used with hunk patterns
  [255]
  $ sl revert 'a@@-1+1=>"x"'
  abort: a@@-1+1=>"x": revert takes no new content ('=>')
  [255]
  $ sl revert 'a@@-4+4'
  abort: a@@-4+4 matches no changed file
  [255]
  $ sl revert -i 'a@@-1+1'
  abort: --interactive cannot be used with hunk patterns
  [255]
