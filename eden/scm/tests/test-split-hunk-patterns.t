#require no-eden

Split a commit without prompting: file patterns choose a new first commit, or a
plan lists several.

  $ eagerepo
  $ enable amend rebase
  $ setconfig diff.git=true

  $ newclientrepo repo
  $ cat > client.py << 'EOF'
  > TIMEOUT = 5
  > def fetch(url):
  >     return get(url)
  > LEVEL = "debug"
  > EOF
  $ echo 'test_fetch()' > test.py
  $ echo old > moveme
  $ sl commit -Aqm base
  $ cat > client.py << 'EOF'
  > TIMEOUT = 30
  > def fetch(url):
  >     return get(url, retries=3)
  > LEVEL = "info"
  > EOF
  $ echo 'test_fetch_retries()' > test.py
  $ sl mv -q moveme moved
  $ sl commit -qm 'WIP: mixed'
  $ sl bookmark -qi mixed
  $ echo child > child
  $ sl commit -Aqm child
  $ sl prev -q
  [7f69b6] (mixed) WIP: mixed
  $ echo dirty >> test.py

With -r, the file patterns choose the changes of a new first commit, which
needs a message; the changes no pattern selects stay in a second commit.

  $ sl split -r . moved
  abort: give the first part a message with -m or -l
  (the changes no pattern selects keep the original message)
  [255]
  $ sl split -r . moved client.py test.py -m one
  abort: split needs at least two parts
  (the patterns select every change, so nothing is left)
  [255]
  $ sl split -r . moved missing -m one
  abort: missing matches no changed file
  (with -r, the other arguments are file patterns (see 'sl help split'))
  [255]
  $ sl split -r . 0 1
  abort: 0 matches no changed file
  (with -r, the other arguments are file patterns (see 'sl help split'))
  [255]
  $ sl split -r . -r .^ moved -m one
  abort: more than one revset is given
  (give one -r; with -r, the other arguments are file patterns)
  [255]
  $ sl split moved -m one
  abort: interactive split does not support --message or --logfile
  (to split with given messages and no prompts, give -r REV and file patterns, or --plan (see 'sl help split'))
  [255]

With record.hunk-patterns=false, split takes no file patterns or plan, as
before.

  $ sl split -r . moved --config record.hunk-patterns=false
  abort: more than one revset is given
  (use either `sl split <rs>` or `sl split --rev <rs>`, not both)
  [255]
  $ sl split -r . moved -m one --config record.hunk-patterns=false
  abort: interactive split does not support --message or --logfile
  (each new commit's message is edited in your editor)
  [255]
  $ sl split -r . moved --dry-run --config record.hunk-patterns=false
  abort: --dry-run cannot be used when record.hunk-patterns is false
  [255]
  $ sl split --plan $TESTTMP/none.json --config record.hunk-patterns=false
  abort: --plan cannot be used when record.hunk-patterns is false
  [255]

Preview the split: each part shows what it changes on top of the part before
it, and the last part has the changes no pattern selected.

  $ sl split -r . 'client.py@@-1+1' -m 'Use a longer timeout' --dry-run
  part 1/2: Use a longer timeout
    M client.py  +1 -1
  part 2/2: (original message) WIP: mixed
    M client.py            +2 -2
    R moved (from moveme)  +0 -0
    M test.py              +1 -1

A plan gives several parts, from parent to child, each with its file patterns
and message.

  $ cat > $TESTTMP/plan.json << 'EOF'
  > {"version": 1,
  >  "parts": [{"hunks": "client.py@@-1+1", "message": "Use a longer timeout"},
  >            {"hunks": ["moved"], "message": "Move the file"}]}
  > EOF
  $ sl split -r . --plan $TESTTMP/plan.json --dry-run
  part 1/3: Use a longer timeout
    M client.py  +1 -1
  part 2/3: Move the file
    R moved (from moveme)  +0 -0
  part 3/3: (original message) WIP: mixed
    M client.py  +2 -2
    M test.py    +1 -1
  $ sl split -r . --plan - --dry-run -v < $TESTTMP/plan.json
  part 1/3: Use a longer timeout
  diff --git a/client.py b/client.py
  --- a/client.py
  +++ b/client.py
  @@ -1,4 +1,4 @@
  -TIMEOUT = 5
  +TIMEOUT = 30
   def fetch(url):
       return get(url)
   LEVEL = "debug"
  part 2/3: Move the file
  diff --git a/moveme b/moved
  rename from moveme
  rename to moved
  part 3/3: (original message) WIP: mixed
  diff --git a/client.py b/client.py
  --- a/client.py
  +++ b/client.py
  @@ -1,4 +1,4 @@
   TIMEOUT = 30
   def fetch(url):
  -    return get(url)
  -LEVEL = "debug"
  +    return get(url, retries=3)
  +LEVEL = "info"
  diff --git a/test.py b/test.py
  --- a/test.py
  +++ b/test.py
  @@ -1,1 +1,1 @@
  -test_fetch()
  +test_fetch_retries()

Split it. The descendant is rebased, and the bookmark and working copy move to
the last part, which has exactly the file contents of the original commit.
Pending changes stay.

Plans need well-formed parts, and parts cannot select the same change. File
patterns go in the plan, and the arguments, or the plan's "rev", name the
commit.

  $ echo '{"version": 1, "parts": [{"hunks": "client.py", "message": "one"}, {"hunks": "client.py@@-1+1", "message": "two"}]}' > $TESTTMP/overlap.json
  $ sl split --plan $TESTTMP/overlap.json --dry-run
  abort: client.py@@-1,1+1,1 is selected by part 1 and part 2
  [255]
  $ echo '{"version": 1, "parts": [{"hunks": [], "message": "one"}]}' | sl split --plan - --dry-run
  abort: part 1 selects nothing
  [255]
  $ echo '{"version": 1, "parts": [{"hunks": "moved"}, {"hunks": "client.py", "message": "two"}]}' | sl split --plan - --dry-run
  abort: part 1 has no "message" (only the last part may omit it)
  [255]
  $ echo '{"version": 1, "parts": [{"hunks": "rest", "message": "one"}, {"hunks": "moved", "message": "two"}]}' | sl split --plan - --dry-run
  abort: only the last of several parts can be "rest"
  [255]
  $ echo '{"version": 1, "parts": [{"hunks": "moved", "message": "one", "to": "."}]}' | sl split --plan - --dry-run
  abort: part 1: split does not take "to"
  [255]
  $ echo '{"version": 2, "parts": []}' | sl split --plan - --dry-run
  abort: the plan must have "version": 1
  [255]
  $ echo '{"version": 1, "parts": [' | sl split --plan - --dry-run
  abort: invalid JSON in -: Expecting value: line 2 column 1 (char 26)
  [255]
  $ sl split --plan $TESTTMP/plan.json -m other
  abort: --plan cannot be used with --message
  (give each part a "message" in the plan)
  [255]
  $ sl split -r . moved --plan $TESTTMP/plan.json
  abort: more than one revset is given
  (with --plan, give only the commit to split; the plan has the file patterns)
  [255]
  $ echo '{"version": 1, "rev": ".", "parts": [{"hunks": "moved", "message": "one"}]}' | sl split -r . --plan - --dry-run
  abort: the commit to split is given both in the plan and as an argument
  (give it with -r or as "rev" in the plan, not both)
  [255]
  $ echo '{"version": 1, "rev": 1, "parts": [{"hunks": "moved", "message": "one"}]}' | sl split --plan - --dry-run
  abort: "rev" in the plan must be a revision
  [255]
  $ sl split --plan $TESTTMP/missing.json
  abort: cannot read $TESTTMP/missing.json: $ENOENT$
  [255]

  $ sl log -r . -T '{node}' > $TESTTMP/orig
  $ sl split --plan $TESTTMP/plan.json
  split 7f69b6d8479d into 3 commits:
    e96d0557afb3 Use a longer timeout
    9ddd1192655c Move the file
    6e306bdf5c8f WIP: mixed
  rebased 1 descendants
  $ sl log -G -r 'all()' -T '{desc}: {files} {bookmarks}\n'
  o  child: child
  │
  @  WIP: mixed: client.py test.py mixed
  │
  o  Move the file: moved moveme
  │
  o  Use a longer timeout: client.py
  │
  o  base: client.py moveme test.py
  $ sl diff --hidden -r $(cat $TESTTMP/orig) -r .
  $ sl status
  M test.py
  $ sl debugmutation -r . | grep 'split by'
   *  6e306bdf5c8f688c0c9840625d7af6528ac330ad split by test at 1970-01-01T00:00:00 (split into this and: e96d0557afb33f5452b09b31bbde37b1da118cdd, 9ddd1192655c638dd3a0f8fbae315182e3de5116) from:

A later part can take some lines of a block, too. Here the first part takes
the log level, the second the retry argument, and the test stays for the
last part with the original message.

  $ sl revert -q --no-backup test.py
  $ sl diff -c . client.py
  diff --git a/client.py b/client.py
  --- a/client.py
  +++ b/client.py
  @@ -1,4 +1,4 @@
   TIMEOUT = 30
   def fetch(url):
  -    return get(url)
  -LEVEL = "debug"
  +    return get(url, retries=3)
  +LEVEL = "info"
  $ cat > $TESTTMP/lines.json << 'EOF'
  > {"version": 1,
  >  "parts": [{"hunks": "client.py@@-4+4", "message": "Log at info"},
  >            {"hunks": "client.py@@{retries}", "message": "Retry"}]}
  > EOF
  $ sl split --plan $TESTTMP/lines.json
  abort: client.py@@-4,1+4,1 is selected by part 1 and part 2
  [255]
  $ cat > $TESTTMP/lines.json << 'EOF'
  > {"version": 1,
  >  "parts": [{"hunks": "client.py@@-4+4", "message": "Log at info"},
  >            {"hunks": "client.py@@-3+3", "message": "Retry"}]}
  > EOF
  $ sl split --plan $TESTTMP/lines.json --dry-run
  part 1/3: Log at info
    M client.py  +1 -1
  part 2/3: Retry
    M client.py  +1 -1
  part 3/3: (original message) WIP: mixed
    M test.py  +1 -1
  $ sl split --plan $TESTTMP/lines.json
  split 6e306bdf5c8f into 3 commits:
    aedd6cac2fb7 Log at info
    aefff48ae2c0 Retry
    c1dc3b0cb71f WIP: mixed
  rebased 1 descendants
  $ sl log -r '.^^::.' -T '{desc|firstline}: {files}\n'
  Log at info: client.py
  Retry: client.py
  WIP: mixed: test.py
  $ sl cat -r '.^^' client.py
  TIMEOUT = 30
  def fetch(url):
      return get(url)
  LEVEL = "info"
  $ sl cat -r '.^' client.py
  TIMEOUT = 30
  def fetch(url):
      return get(url, retries=3)
  LEVEL = "info"

File histories follow the parts: each part, the last part and a rebased
descendant that edits the same file get new file revisions on top of the
part before, as if the parts had been committed one by one. Like the parts,
the descendant gets the date rebase would give it.

  $ newclientrepo history
  $ printf 'a1\na2\na3\n' > f
  $ echo g > g
  $ sl commit -qAm base
  $ printf 'A1\na2\nA3\n' > f
  $ echo G > g
  $ sl commit -qm both -d '2002-02-02 00:00 +0000'
  $ printf 'A1\nB2\nA3\n' > f
  $ sl commit -qm child -d '2003-03-03 00:00 +0000'
  $ echo '{"version": 1, "rev": "desc(both)", "parts": [{"hunks": "f@@-1+1", "message": "one"}, {"hunks": "g", "message": "two"}]}' | sl split --plan - -q
  $ sl log -f f -r . -T '{desc}\n'
  child
  both
  one
  base
  $ sl log -r 'desc(one)::.' -T '{desc}: {date|isodate}\n'
  one: 1970-01-01 00:00 +0000
  two: 1970-01-01 00:00 +0000
  both: 1970-01-01 00:00 +0000
  child: 1970-01-01 00:00 +0000
  $ sl log -r 'desc(one)::.' -T '{manifest}\n' > $TESTTMP/split-manifests
  $ newclientrepo linear
  $ printf 'a1\na2\na3\n' > f
  $ echo g > g
  $ sl commit -qAm base
  $ printf 'A1\na2\na3\n' > f
  $ sl commit -qm one
  $ echo G > g
  $ sl commit -qm two
  $ printf 'A1\na2\nA3\n' > f
  $ sl commit -qm both
  $ printf 'A1\nB2\nA3\n' > f
  $ sl commit -qm child
  $ sl log -r 'desc(one)::.' -T '{manifest}\n' > $TESTTMP/linear-manifests
  $ cmp $TESTTMP/split-manifests $TESTTMP/linear-manifests

A part can give a change new content that a later part replaces, for example
a stub of code the later part needs.

  $ newclientrepo stub
  $ echo 'main()' > app.py
  $ sl commit -qAm base
  $ printf 'def helper():\n    return compute()\n' > lib.py
  $ printf 'helper()\nmain()\n' > app.py
  $ sl commit -qAm 'Add helper and use it'
  $ sl split -r . 'lib.py@@{compute}=>@-' -m 'Add a helper stub' --dry-run -v << 'EOF'
  > def helper():
  >     return None
  > EOF
  part 1/2: Add a helper stub
  diff --git a/lib.py b/lib.py
  new file mode 100644
  --- /dev/null
  +++ b/lib.py
  @@ -0,0 +1,2 @@
  +def helper():
  +    return None
  part 2/2: (original message) Add helper and use it
  diff --git a/app.py b/app.py
  --- a/app.py
  +++ b/app.py
  @@ -1,1 +1,2 @@
  +helper()
   main()
  diff --git a/lib.py b/lib.py
  --- a/lib.py
  +++ b/lib.py
  @@ -1,2 +1,2 @@
   def helper():
  -    return None
  +    return compute()
  $ echo '{"version": 1, "parts": [{"hunks": "lib.py", "message": "Add the helper"}, {"replace": [{"hunk": "lib.py@@{compute}", "lines": ["x"]}], "message": "Stub it"}]}' | sl split --plan -
  abort: lib.py@@-0,0+1,2 is given new content in part 2 after part 1 selected it
  [255]
  $ echo '{"version": 1, "parts": [{"replace": [{"hunk": "lib.py@@{compute}", "lines": ["x"]}], "message": "Stub it"}, {"replace": [{"hunk": "lib.py@@{compute}", "lines": ["y"]}], "message": "Stub it again"}]}' | sl split --plan -
  abort: lib.py@@-0,0+1,2 is given new content by part 1 and part 2
  [255]
  $ cat > $TESTTMP/stub.json << 'EOF'
  > {"version": 1,
  >  "parts": [{"replace": [{"hunk": "lib.py@@{compute}",
  >                          "lines": ["def helper():", "    return None"]}],
  >             "message": "Add a helper stub"},
  >            {"hunks": "app.py", "message": "Use the helper"}]}
  > EOF
  $ sl split --plan $TESTTMP/stub.json --dry-run -v
  part 1/3: Add a helper stub
  diff --git a/lib.py b/lib.py
  new file mode 100644
  --- /dev/null
  +++ b/lib.py
  @@ -0,0 +1,2 @@
  +def helper():
  +    return None
  part 2/3: Use the helper
  diff --git a/app.py b/app.py
  --- a/app.py
  +++ b/app.py
  @@ -1,1 +1,2 @@
  +helper()
   main()
  part 3/3: (original message) Add helper and use it
  diff --git a/lib.py b/lib.py
  --- a/lib.py
  +++ b/lib.py
  @@ -1,2 +1,2 @@
   def helper():
  -    return None
  +    return compute()
  $ sl split --plan $TESTTMP/stub.json --dry-run
  part 1/3: Add a helper stub
    A lib.py  +2 -0
  part 2/3: Use the helper
    M app.py  +1 -0
  part 3/3: (original message) Add helper and use it
    M lib.py  +1 -1
  $ sl split --plan $TESTTMP/stub.json
  split c79447dfbcb3 into 3 commits:
    56be5b0a72ae Add a helper stub
    5cdb7a121fec Use the helper
    d48c00f09507 Add helper and use it
  $ sl log -r 'all()' -T '{desc}: {files}\n'
  base: app.py
  Add a helper stub: lib.py
  Use the helper: app.py
  Add helper and use it: lib.py
  $ sl cat -r 'desc(stub)' lib.py
  def helper():
      return None
  $ sl cat -r 'desc("Use the helper")' lib.py
  def helper():
      return None
  $ sl cat -r . lib.py
  def helper():
      return compute()

A part cannot be left with no change, as when an earlier part already gave its
changes their final content.

  $ newclientrepo empty
  $ echo x > a
  $ sl commit -qAm base
  $ echo y > a
  $ sl commit -qm 'Change a'
  $ sl split -r . 'a@@-1+1=>"y"' -m 'Change a in one go' --dry-run
  abort: part 2 changes nothing
  (an earlier part already gives its changes this content with '=>')
  [255]

A copy belongs to its destination, so the copy's source and the copy can go to
different parts.

  $ newclientrepo copy
  $ printf 'old\nkeep\n' > src
  $ sl commit -qAm base
  $ sl cp src dst
  $ printf 'new\nkeep\n' > src
  $ sl commit -qm 'Edit src and copy it'
  $ sl split -r . 'src@@-1+1' -m 'Edit src' --dry-run
  part 1/2: Edit src
    M src  +1 -1
  part 2/2: (original message) Edit src and copy it
    C dst (from src)  +1 -1
  $ sl split -r . 'src@@-1+1' -m 'Edit src' --dry-run -v
  part 1/2: Edit src
  diff --git a/src b/src
  --- a/src
  +++ b/src
  @@ -1,2 +1,2 @@
  -old
  +new
   keep
  part 2/2: (original message) Edit src and copy it
  diff --git a/src b/dst
  copy from src
  copy to dst
  --- a/src
  +++ b/dst
  @@ -1,2 +1,2 @@
  -new
  +old
   keep
  $ sl split -r . 'src@@-1+1' -m 'Edit src' -q
  $ sl diff -c .
  diff --git a/src b/dst
  copy from src
  copy to dst
  --- a/src
  +++ b/dst
  @@ -1,2 +1,2 @@
  -new
  +old
   keep

A copy in a middle part leaves its source as the parts before made it, and the
last part ends with the original content.

  $ newclientrepo copymiddle
  $ printf 'old\nkeep\n' > src
  $ echo old > g
  $ sl commit -qAm base
  $ sl cp src dst
  $ printf 'new\nkeep\n' > src
  $ echo new > g
  $ sl commit -qm 'Edit src, copy it and edit g'
  $ sl log -r . -T '{node}' > $TESTTMP/copymiddle-orig
  $ cat > $TESTTMP/copymiddle.json << 'EOF'
  > {"version": 1,
  >  "parts": [{"hunks": "src", "message": "Edit source"},
  >            {"hunks": "dst", "message": "Copy source"}]}
  > EOF
  $ sl split --plan $TESTTMP/copymiddle.json --dry-run
  part 1/3: Edit source
    M src  +1 -1
  part 2/3: Copy source
    C dst (from src)  +1 -1
  part 3/3: (original message) Edit src, copy it and edit g
    M g  +1 -1
  $ sl split --plan $TESTTMP/copymiddle.json -q
  $ sl log -r 'desc(Edit)::' -T '{desc|firstline}: {files}\n'
  Edit source: src
  Copy source: dst
  Edit src, copy it and edit g: g
  $ sl cat -r 'desc("Copy source")' src
  new
  keep
  $ sl cat -r 'desc("Copy source")' dst
  old
  keep
  $ sl diff --hidden -r $(cat $TESTTMP/copymiddle-orig) -r .
  $ sl status

An uncommitted merge aborts, as for interactive split, so that the rewritten
commits cannot lose its second parent.

  $ newclientrepo splitmerge
  $ echo a > a
  $ sl commit -qAm base
  $ echo b > b
  $ sl commit -qAm B
  $ sl goto -q 'desc(base)'
  $ echo c > c
  $ echo d > d
  $ sl commit -qAm 'Add c and d'
  $ sl merge -q 'desc(B)'
  $ sl split -r . c -m 'Add c' --dry-run
  abort: cannot split while merging
  [255]
  $ echo '{"version": 1, "parts": [{"hunks": "c", "message": "Add c"}]}' | sl split --plan -
  abort: cannot split while merging
  [255]

A root commit can be split.

  $ newclientrepo root
  $ echo a > a
  $ echo b > b
  $ sl commit -qAm 'Add a and b'
  $ sl split -r . a -m 'Add a' -q
  $ sl log -r 'all()' -T '{desc}: {files}\n'
  Add a: a
  Add a and b: b

The second commit keeps the original message, including its Differential
Revision. Several -m are joined into paragraphs, as for commit.

  $ newclientrepo lastmessage
  $ echo 1 > a
  $ echo 2 > b
  $ echo 3 > c
  $ sl commit -Aqm 'Add three files' -m 'Differential Revision: https://example.com/D1234'
  $ sl split -r . a -m 'Add a' -m 'The first file.'
  split 98dfba92292a into 2 commits:
    e33484740006 Add a
    3ff898bd14a3 Add three files
  $ sl log -r 'all()' -T '{desc}\n--\n'
  Add a
  
  The first file.
  --
  Add three files
  
  Differential Revision: https://example.com/D1234
  --

Messages can come from files, and cannot be empty. An agent's -m is checked as
-l is, for escaped newlines.

  $ echo 'Add b' > $TESTTMP/b.msg
  $ printf '\n  \n' > $TESTTMP/empty.msg
  $ sl split -r . b -l $TESTTMP/empty.msg
  abort: part 1 has an empty message
  [255]
  $ echo '{"version": 1, "parts": [{"hunks": "b", "message": "Add b"}, {"hunks": "rest", "message": " "}]}' | sl split --plan -
  abort: part 2 has an empty message
  (omit the last part's message to keep the original message)
  [255]
  $ CODING_AGENT_METADATA=id=test_agent sl split -r . b -m 'Add b\nSummary: b' --config committemplate.commit-message-fields=Summary
  abort: commit message title contains a '\n' escape sequence before 'Summary:'
  (use literal newlines instead of '\n' escape sequences, which Sapling does not interpret)
  [255]
  $ sl split -r . b -l $TESTTMP/b.msg
  split 3ff898bd14a3 into 2 commits:
    c9296487cd2e Add b
    962692889e8d Add three files
  $ sl log -r 'all()' -T '{desc|firstline}: {files}\n'
  Add a: a
  Add b: b
  Add three files: c

--no-rebase leaves descendants on the old commit.

  $ newclientrepo norebase
  $ echo 1 > a
  $ echo 2 > b
  $ sl commit -Aqm 'Add a and b'
  $ echo 3 > c
  $ sl commit -Aqm 'Add c'
  $ sl split -r 'desc("Add a and b")' a -m 'Add a' --no-rebase
  split 0c51ca6b70d6 into 2 commits:
    1ae11b5cf632 Add a
    d3981ee673ff Add a and b
  hint[amend-restack]: descendants of 0c51ca6b70d6 are left behind - use 'sl restack' to rebase them
  hint[hint-ack]: use 'sl hint --ack amend-restack' to silence these hints
  $ sl log -G -r 'all()' -T '{desc}\n' --hidden
  o  Add a and b
  │
  o  Add a
  
  @  Add c
  │
  x  Add a and b

A commit whose descendants include a merge cannot be split with them rebased.

  $ newclientrepo mergedescendant
  $ echo 1 > a
  $ echo 2 > b
  $ sl commit -Aqm 'Add a and b'
  $ echo 3 > c
  $ sl commit -Aqm 'Add c'
  $ sl goto -q 'desc("Add a and b")'
  $ echo 4 > d
  $ sl commit -Aqm 'Add d'
  $ sl merge -q 'desc("Add c")'
  $ sl commit -qm merge
  $ sl split -r 'desc("Add a and b")' a -m 'Add a'
  abort: cannot split a commit with merge descendants
  (use --no-rebase to leave the descendants on the original commit)
  [255]

Diff options that hide whitespace changes do not hide them from split: the
last part keeps a change that is only whitespace.

  $ newclientrepo whitespace
  $ printf 'a\nb\n' > f
  $ echo old > g
  $ echo old > h
  $ sl commit -qAm base
  $ printf ' a\nb\n' > f
  $ echo new > g
  $ echo new > h
  $ sl commit -qm change
  $ sl split -q -r . g -m first --config diff.ignorews=true
  $ sl log -r 'desc(base)::' -T '{desc}: {files}\n'
  base: f g h
  first: g
  change: f h
  $ sl cat -r . f
   a
  b
  $ sl status

An agent can keep the commit's diff on any part.

  $ enable fbcodereview
  $ newclientrepo keepdiff
  $ echo 1 > a
  $ echo 2 > b
  $ HGPLAIN=1 sl commit -Aqm "$(printf 'Add a and b\n\nDifferential Revision: https://phabricator.intern.facebook.com/D12345')"
  $ cat > $TESTTMP/keepdiff.json << 'EOF'
  > {"version": 1,
  >  "parts": [{"hunks": "a",
  >             "message": "Add a\n\nDifferential Revision: https://phabricator.intern.facebook.com/D12345"},
  >            {"hunks": "rest", "message": "Add b"}]}
  > EOF
  $ CODING_AGENT_METADATA=id=test_agent sl split --plan $TESTTMP/keepdiff.json
  split fa138e7b541e into 2 commits:
    59682a2eec79 Add a
    eeb961be4d82 Add b
  $ sl log -r 'all()' -T '{desc}\n---\n'
  Add a
  
  Differential Revision: https://phabricator.intern.facebook.com/D12345
  ---
  Add b
  ---

The first part's patterns can come from a list file. With --plan, the
arguments name the commit, and are not list files.

  $ newclientrepo splitlist
  $ echo a > a
  $ echo b > b
  $ echo c > c
  $ sl commit -qAm 'Add a, b and c'
  $ printf 'a\nb\n' > $TESTTMP/part1.txt
  $ sl split -r . listfile:$TESTTMP/part1.txt -m 'Add a and b' --dry-run
  part 1/2: Add a and b
    A a  +1 -0
    A b  +1 -0
  part 2/2: (original message) Add a, b and c
    A c  +1 -0
  $ echo '{"version": 1, "parts": [{"hunks": "a", "message": "Add a"}]}' | sl split --plan - listfile:$TESTTMP/part1.txt --dry-run
  sl: parse error at *: syntax error in revset 'listfile:$TESTTMP/part1.txt' (glob)
  (listfile:$TESTTMP/part1.txt
  *^ here) (glob)
  [255]
