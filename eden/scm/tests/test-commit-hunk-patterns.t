#require no-eden

Hunk patterns can select part of a file's changes (see 'sl help patterns').

  $ eagerepo
  $ enable amend
  $ setconfig diff.git=true

In a block that removes as many lines as it adds, the k-th removed line pairs
with the k-th added line, so lines can be selected without reordering.

  $ newclientrepo pairs
  $ printf 'old1\nold2\nold3\nold4\n' > a
  $ sl commit -qAm base
  $ printf 'new1\nnew2\nnew3\nnew4\n' > a
  $ cp a $TESTTMP/pairs-wc
  $ sl commit 'a@@-1+1' 'a@@-3+3' -m pairs --dry-run
  M a  +2 -2  (1 of 1 hunk, 1 partial)
  $ sl commit 'a@@-1+1-3+3' -m pairs --dry-run -v
  diff --git a/a b/a
  --- a/a
  +++ b/a
  @@ -1,4 +1,4 @@
  -old1
  +new1
   old2
  -old3
  +new3
   old4
  $ sl commit 'a@@-1+1-3+3' -m pairs
  $ sl cat -r . a
  new1
  old2
  new3
  old4
  $ cmp a $TESTTMP/pairs-wc
  $ sl amend 'a@@ -2,1 +2,1 @@'
  $ sl cat -r . a
  new1
  new2
  new3
  old4
  $ sl status
  M a

A block that removes and adds different numbers of lines can only be taken
whole, for example with its hunk header.

  $ newclientrepo unequal
  $ printf 'before\nold1\nold2\nafter\n' > a
  $ sl commit -qAm base
  $ printf 'before\nnew1\nnew2\nnew3\nafter\n' > a
  $ sl commit 'a@@-2+2' -m no
  abort: a@@-2+2 selects part of a@@-2,2+2,3, which can only be selected whole
  (it removes 2 lines and adds 3; select all of it with a@@-2,2+2,3, or give the lines it should have with a@@-2,2+2,3=>@FILE)
  [255]
  $ sl commit 'a@@-2,2+2,1' -m no
  abort: a@@-2,2+2,1 selects part of a@@-2,2+2,3, which can only be selected whole
  (it removes 2 lines and adds 3; select all of it with a@@-2,2+2,3, or give the lines it should have with a@@-2,2+2,3=>@FILE)
  [255]
  $ sl commit 'a@@ -1,4 +1,5 @@' -m whole
  $ sl status

Lines a block only adds or only removes can be taken one at a time, with
either side's line numbers.

  $ newclientrepo inserts
  $ printf 'top\nold\nkeep\nend\n' > a
  $ sl commit -qAm base
  $ printf 'insert1\ninsert2\ntop\nnew\nkeep\nend\n' > a
  $ cp a $TESTTMP/inserts-wc
  $ sl commit 'a@@-2+4' -m replacement
  $ sl cat -r . a
  top
  new
  keep
  end
  $ sl commit 'a@@+2' -m insertion
  $ sl cat -r . a
  insert2
  top
  new
  keep
  end
  $ cmp a $TESTTMP/inserts-wc
  $ printf 'one\ntwo\nthree\n' > added
  $ sl add -q added
  $ sl commit 'added@@-0,0+2' -m 'middle line of a new file'
  $ sl cat -r . added
  two
  $ cat added
  one
  two
  three
  $ sl commit -qm rest
  $ printf 'top\nend\n' > a
  $ sl commit 'a@@-4' -m 'delete one line'
  $ sl cat -r . a
  insert1
  insert2
  top
  keep
  end

Ranges for both sides must line up as they do in the current diff, so line
numbers copied before the file changed again are rejected. A range must
select some change.

  $ newclientrepo stale
  $ printf 'a\nb\nc\nd\ne\n' > f
  $ sl commit -qAm base
  $ printf 'a\nb\nC\nd\ne\n' > f
  $ sl commit 'f@@-3+3' -m ok --dry-run
  M f  +1 -1
  $ printf 'a0\na\nb\nC\nd\ne\n' > f
  $ sl commit 'f@@-3+3' -m stale
  abort: f@@-3+3: -3,1+3,1 does not line up with the changes to f
  (copy both ranges from the same hunk header of a current 'sl diff'; the changes are f@@-0,0+1,1, f@@-3,1+4,1)
  [255]
  $ sl commit 'f@@-5+6' -m nothing
  abort: f@@-5+6: -5,1+6,1 selects no change
  (the changes are f@@-0,0+1,1, f@@-3,1+4,1)
  [255]
  $ sl commit 'f@@-3+4' -m current --dry-run
  M f  +1 -1  (1 of 2 hunks)

Patterns without '@@' select whole files, including with globs, and a
regular expression after '@@' selects the blocks with a matching changed line,
never context.

  $ newclientrepo paths
  $ mkdir batch
  $ printf 'timeout = old\nkeep timeout-context\nlogging = old\n' > batch/a.cfg
  $ cp batch/a.cfg batch/b.cfg
  $ echo old > 'space name.txt'
  $ echo old > 'odd@@name'
  $ sl commit -qAm base
  $ printf 'timeout = new\nkeep timeout-context\nlogging = new\n' > batch/a.cfg
  $ cp batch/a.cfg batch/b.cfg
  $ echo new > 'space name.txt'
  $ echo new > 'odd@@name'
  $ sl commit 'glob:batch/*.cfg@@{timeout-context}' -m no
  abort: glob:batch/*.cfg@@{timeout-context} matches no changed line
  (the changes are batch/a.cfg@@-1,1+1,1, batch/a.cfg@@-3,1+3,1, batch/b.cfg@@-1,1+1,1, batch/b.cfg@@-3,1+3,1)
  [255]
  $ sl commit 'glob:batch/*.cfg@@{^timeout}' 'space name.txt' 'odd@@name' -m selected --dry-run
  M batch/a.cfg     +1 -1  (1 of 2 hunks)
  M batch/b.cfg     +1 -1  (1 of 2 hunks)
  M odd@@name       +1 -1
  M space name.txt  +1 -1
  $ sl commit 'glob:batch/*.cfg@@{^timeout}' 'space name.txt' 'odd@@name' -m selected
  $ sl cat -r . batch/a.cfg
  timeout = new
  keep timeout-context
  logging = old
  $ sl status
  M batch/a.cfg
  M batch/b.cfg
  $ sl commit 'batch/a.cfg@@-3+3' batch/a.cfg -m 'whole file wins' --dry-run
  M batch/a.cfg  +1 -1
  $ sl commit -qm rest

Errors are reported before anything changes.

  $ newclientrepo errors
  $ printf 'old\ncontext\n' > a
  $ sl commit -qAm base
  $ printf 'new\ncontext\n' > a
  $ sl commit 'a@@-1:2+1:2' -m no
  abort: a@@-1:2+1:2: expected -START[,COUNT] or +START[,COUNT] at ':2+1:2'
  (copy the line numbers of a hunk header, such as -10,2+10,3)
  [255]
  $ sl commit 'a@@-0+1' -m no
  abort: a@@-0+1: line numbers start at 1 (-0,0 is before the first line)
  [255]
  $ sl commit 'a@@-1+1junk' -m no
  abort: a@@-1+1junk: expected -START[,COUNT] or +START[,COUNT] at 'junk'
  (copy the line numbers of a hunk header, such as -10,2+10,3)
  [255]
  $ sl commit 'a@@' -m no
  abort: a@@: no line ranges after '@@'
  (give ranges such as -10,2+10,3, or {REGEX})
  [255]
  $ sl commit 'a@@{unterminated' -m no
  abort: a@@{unterminated: a regular expression after '@@' must end with '}'
  [255]
  $ sl commit 'missing@@-1+1' -m no
  missing: $ENOENT$
  abort: missing: $ENOENT$
  [255]
  $ sl commit -i 'a@@-1+1' -m no
  abort: cannot select part of a file with --interactive
  [255]
  $ sl status
  M a
  $ sl log -r . -T '{desc}\n'
  base

Binary files and symlinks can only be selected whole.

  $ newclientrepo atoms
  $ printf 'old\0binary\n' > binary
  $ sl commit -qAm base
  $ printf 'new\0binary\n' > binary
  $ sl commit 'binary@@{new}' -m no
  abort: binary@@{new}: cannot select part of binary, a binary file
  (name the whole file, without '@@')
  [255]
  $ sl commit binary -m whole
  $ sl status

#if symlink
  $ echo target > target
  $ ln -s target link
  $ sl commit -qAm link
  $ ln -sf elsewhere link
  $ sl commit 'link@@-1+1' -m no
  abort: link@@-1+1: cannot select part of link, a symlink
  (name the whole file, without '@@')
  [255]
  $ sl commit link -m whole
  $ sl status
#endif

A copy belongs to its destination: naming its source selects only the
source's own change.

  $ newclientrepo copies
  $ printf 'old\nkeep\n' > src
  $ sl commit -qAm base
  $ sl cp src dst
  $ printf 'new\nkeep\n' > src
  $ sl commit 'src@@-1+1' -m source --dry-run
  M src  +1 -1
  $ sl commit 'src@@-1+1' -m source
  $ sl status --copies
  A dst
    src
  $ sl commit dst -m copy --dry-run
  C dst (from src)  +1 -1

Hunks with no context between them (diff.unified=0) are separate changes.

  $ newclientrepo zerocontext
  $ printf 'a\nkeep\nb\n' > f
  $ sl commit -qAm base
  $ printf 'A\nkeep\nB\n' > f
  $ sl commit 'f@@-3+3' -m last --config diff.unified=0
  $ sl cat -r . f
  a
  keep
  B
  $ sl diff | grep '^[-+][^-+]'
  -a
  +A

--dry-run selects from the changes the commit would see, after --addremove
marks new files, and changes nothing.

  $ newclientrepo addremove
  $ printf 'a\nb\n' > f
  $ sl commit -qAm base
  $ printf 'A\nb\n' > f
  $ echo new > added
  $ sl commit -A 'f@@-1+1' added -m chosen --dry-run
  A added  +1 -0
  M f      +1 -1
  $ sl status
  M f
  ? added
  $ sl commit -A 'f@@-1+1' added -m chosen
  $ sl status

'=>' gives the one block a pattern selects new content to commit, from a
file, standard input or a JSON string. The working copy keeps its content.

  $ newclientrepo authored
  $ printf 'def f(attempts, retries):\n    keep()\n    TIMEOUT = 5\n' > a.py
  $ sl commit -qAm base
  $ printf 'def f(max_attempts, max_retries):\n    keep()\n    TIMEOUT = 30\n' > a.py
  $ cp a.py $TESTTMP/authored-wc
  $ printf 'def f(max_attempts, retries):\n' > $TESTTMP/body
  $ sl commit "a.py@@-1=>@$TESTTMP/body" -m intermediate --dry-run -v
  diff --git a/a.py b/a.py
  --- a/a.py
  +++ b/a.py
  @@ -1,2 +1,2 @@
  -def f(attempts, retries):
  +def f(max_attempts, retries):
       keep()
  $ sl commit "a.py@@-1=>@$TESTTMP/body" -m intermediate
  $ sl cat -r . a.py
  def f(max_attempts, retries):
      keep()
      TIMEOUT = 5
  $ sl amend 'a.py@@{TIMEOUT}=>"    TIMEOUT = 10"'
  $ sl cat -r . a.py
  def f(max_attempts, retries):
      keep()
      TIMEOUT = 10
  $ sl amend 'a.py@@{.}=>"x"'
  abort: a.py@@{.}=>"x" matches 2 changes, but '=>' gives one change new content
  (name one of a.py@@-1,1+1,1, a.py@@-3,1+3,1)
  [255]
  $ sl amend 'a.py@@{TIMEOUT}=>"    TIMEOUT = 10"'
  abort: a.py@@{TIMEOUT}=>"    TIMEOUT = 10" gives a.py@@-3,1+3,1 its old content, which changes nothing
  (to leave that change out, do not select it)
  [255]
  $ sl amend 'a.py@@{TIMEOUT}=>"x"' 'a.py@@{TIMEOUT}'
  abort: a.py@@-3,1+3,1 is both selected and given new content
  [255]
  $ sl amend 'a.py@@{TIMEOUT}=>@-' 'a.py@@{def}=>@-'
  abort: only one pattern can read its content from standard input (a.py@@{TIMEOUT}=>@-, a.py@@{def}=>@-)
  [255]
  $ sl amend 'a.py@@{def f}=>@-' << 'EOF'
  > def f(max_attempts, max_retries):
  > EOF
  $ sl diff
  diff --git a/a.py b/a.py
  --- a/a.py
  +++ b/a.py
  @@ -1,3 +1,3 @@
   def f(max_attempts, max_retries):
       keep()
  -    TIMEOUT = 10
  +    TIMEOUT = 30
  $ cmp a.py $TESTTMP/authored-wc

'=>' replaces the whole change, so ranges given with it must cover all of it.

  $ newclientrepo partialbody
  $ printf 'a\nb\n' > f
  $ sl commit -qAm base
  $ printf 'A\nB\n' > f
  $ sl commit 'f@@-2+2=>"X"' -m x
  abort: f@@-2+2=>"X" selects part of f@@-1,2+1,2, but '=>' gives a whole change new content
  (name all of it: f@@-1,2+1,2)
  [255]
  $ sl commit 'f@@-1+1-2+2=>"X"' -m x
  $ sl cat -r . f
  X

amend --to takes patterns too. --dry-run shows the selected pending changes;
it does not check that they apply to the commit --to names.

  $ newclientrepo amendto
  $ printf 'a1\na2\n' > a
  $ sl commit -qAm A
  $ echo b > b
  $ sl commit -qAm B
  $ printf 'A1\nA2\n' > a
  $ sl amend --to 'desc(A)' 'a@@-2+2' --dry-run
  M a  +1 -1  (1 of 1 hunk, 1 partial)
  $ sl amend --to 'desc(A)' 'a@@-2+2'
  $ sl cat -r 'desc(A)' a
  a1
  A2
  $ sl status
  M a

Diff options that hide whitespace changes do not hide them from hunk
patterns: a file whose only change is whitespace can be committed, and an
unselected whitespace change stays pending.

  $ newclientrepo whitespace
  $ printf 'a\nb\n' > f
  $ printf 'old\nkeep\nwhite space\n' > g
  $ sl commit -qAm base
  $ printf ' a\nb\n' > f
  $ printf 'new\nkeep\nwhite  space\n' > g
  $ sl commit f 'g@@-1+1' -m 'f, and line 1 of g' --config diff.ignorews=true
  $ sl cat -r . f g
   a
  b
  new
  keep
  white space
  $ sl status
  M g

With record.hunk-patterns=false, '@@' has no special meaning, and options that only
work with patterns abort.

  $ newclientrepo literal
  $ echo literal > 'raw@@-1+1'
  $ sl add -q 'raw@@-1+1'
  $ sl commit 'raw@@-1+1' -m native --config record.hunk-patterns=false
  $ sl cat -r . 'raw@@-1+1' --config record.hunk-patterns=false
  literal
  $ sl commit 'raw@@-1+1' --dry-run --config record.hunk-patterns=false
  abort: --dry-run cannot be used when record.hunk-patterns is false
  [255]

A list file can give hunk patterns too, as if each were an argument, and
listfile:- reads them from standard input. Only one pattern or option can read
standard input.

  $ newclientrepo listfile
  $ printf 'a1\na2\na3\na4\na5\na6\na7\na8\n' > a
  $ echo b > b
  $ echo c > c
  $ sl commit -qAm base
  $ printf 'A1\na2\na3\na4\na5\na6\na7\nA8\n' > a
  $ echo B > b
  $ echo C > c
  $ printf 'a@@-1+1\nb\n' > $TESTTMP/pats.txt
  $ sl commit listfile:$TESTTMP/pats.txt -m 'From a list file' --dry-run
  M a  +1 -1  (1 of 2 hunks)
  M b  +1 -1
  $ printf 'a@@-8+8\n' | sl commit listfile:- -m 'From standard input'
  $ sl log -r . -T '{desc}: {files}\n'
  From standard input: a
  $ printf 'a@@-1+1=>@-\n' | sl commit listfile:- -m x
  abort: only one of 'listfile:-', '=>@-' and '-l -' can read standard input
  [255]
  $ printf 'a@@-1+1\n' | sl commit listfile:- -l -
  abort: only one of 'listfile:-', '=>@-' and '-l -' can read standard input
  [255]
  $ printf '' | sl commit listfile:- -l -
  abort: only one of 'listfile:-', '=>@-' and '-l -' can read standard input
  [255]
  $ : > $TESTTMP/empty.txt
  $ sl commit listfile:$TESTTMP/empty.txt 'a@@-1+1' -m x --dry-run
  warning: empty listfile $TESTTMP/empty.txt matches nothing
  M a  +1 -1
  $ echo c > $TESTTMP/files.txt
  $ sl commit listfile:$TESTTMP/files.txt -m 'Whole files from a list file'
  $ sl log -r . -T '{desc}: {files}\n'
  Whole files from a list file: c

An empty list file still matches nothing, so a command given only empty list
files changes nothing.

  $ sl commit listfile:$TESTTMP/empty.txt -m x
  warning: empty listfile $TESTTMP/empty.txt matches nothing
  warning: empty listfile $TESTTMP/empty.txt matches nothing
  nothing changed
  [1]
  $ sl amend listfile:$TESTTMP/empty.txt
  warning: empty listfile $TESTTMP/empty.txt matches nothing
  nothing changed
  [1]
  $ sl uncommit listfile:$TESTTMP/empty.txt
  warning: empty listfile $TESTTMP/empty.txt matches nothing
  nothing to uncommit
  [1]
  $ sl absorb listfile:$TESTTMP/empty.txt --config extensions.absorb=
  warning: empty listfile $TESTTMP/empty.txt matches nothing
  nothing to absorb
  [1]
  $ sl log -r . -T '{desc}: {files}\n'
  Whole files from a list file: c
  $ sl status
  M a
  M b
