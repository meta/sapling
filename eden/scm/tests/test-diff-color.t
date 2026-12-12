
#require no-eden


  $ eagerepo
Setup

  $ setconfig ui.color=always ui.paginate=never
  $ setconfig color.mode=ansi
  $ sl init repo
  $ cd repo
  $ cat > a <<EOF
  > c
  > c
  > a
  > a
  > b
  > a
  > a
  > c
  > c
  > EOF
  $ sl ci -Am adda
  adding a
  $ cat > a <<EOF
  > c
  > c
  > a
  > a
  > dd
  > a
  > a
  > c
  > c
  > EOF

default context

  $ sl diff --nodates
  \x1b[0m\x1b[1mdiff -r cf9f4ba66af2 a\x1b[0m (esc)
  \x1b[0m\x1b[1m\x1b[31m--- a/a\x1b[0m (esc)
  \x1b[0m\x1b[1m\x1b[32m+++ b/a\x1b[0m (esc)
  \x1b[35m@@ -2,7 +2,7 @@\x1b[39m (esc)
   c
   a
   a
  \x1b[91m-b\x1b[39m (esc)
  \x1b[92m+dd\x1b[39m (esc)
   a
   a
   c

(check that 'ui.color=yes' match '--color=auto')

  $ sl diff --nodates --config ui.color=yes
  diff -r cf9f4ba66af2 a
  --- a/a
  +++ b/a
  @@ -2,7 +2,7 @@
   c
   a
   a
  -b
  +dd
   a
   a
   c

(check that 'ui.color=no' disable color)

  $ sl diff --nodates --config ui.color=no
  diff -r cf9f4ba66af2 a
  --- a/a
  +++ b/a
  @@ -2,7 +2,7 @@
   c
   a
   a
  -b
  +dd
   a
   a
   c

(check that 'ui.color=always' force color)

  $ sl diff --nodates --config ui.color=always
  \x1b[0m\x1b[1mdiff -r cf9f4ba66af2 a\x1b[0m (esc)
  \x1b[0m\x1b[1m\x1b[31m--- a/a\x1b[0m (esc)
  \x1b[0m\x1b[1m\x1b[32m+++ b/a\x1b[0m (esc)
  \x1b[35m@@ -2,7 +2,7 @@\x1b[39m (esc)
   c
   a
   a
  \x1b[91m-b\x1b[39m (esc)
  \x1b[92m+dd\x1b[39m (esc)
   a
   a
   c

--unified=2

  $ sl diff --nodates -U 2
  \x1b[0m\x1b[1mdiff -r cf9f4ba66af2 a\x1b[0m (esc)
  \x1b[0m\x1b[1m\x1b[31m--- a/a\x1b[0m (esc)
  \x1b[0m\x1b[1m\x1b[32m+++ b/a\x1b[0m (esc)
  \x1b[35m@@ -3,5 +3,5 @@\x1b[39m (esc)
   a
   a
  \x1b[91m-b\x1b[39m (esc)
  \x1b[92m+dd\x1b[39m (esc)
   a
   a

diffstat

  $ sl diff --stat
   a |  2 \x1b[32m+\x1b[39m\x1b[31m-\x1b[39m (esc)
   1 files changed, 1 insertions(+), 1 deletions(-)
  $ cat <<EOF >> $HGRCPATH
  > [ui]
  > interactive = true
  > [diff]
  > git = True
  > EOF

test inline color diff

  $ sl init inline
  $ cd inline
  $ cat > file1 << EOF
  > this is the first line
  > this is the second line
  >     third line starts with space
  > + starts with a plus sign
  > 	this one with one tab
  > 		now with full two tabs
  > 	now tabs		everywhere, much fun
  > 
  > this line won't change
  > 
  > two lines are going to
  > be changed into three!
  > 
  > three of those lines will
  > collapse onto one
  > (to see if it works)
  > EOF
  $ sl add file1
  $ sl ci -m 'commit'

  $ cat > file1 << EOF
  > that is the first paragraph
  >     this is the second line
  > third line starts with space
  > - starts with a minus sign
  > 	this one with two tab
  > 			now with full three tabs
  > 	now there are tabs		everywhere, much fun
  > 
  > this line won't change
  > 
  > two lines are going to
  > (entirely magically,
  >  assuming this works)
  > be changed into four!
  > 
  > three of those lines have
  > collapsed onto one
  > EOF
  $ sl diff --config experimental.worddiff=False --color=debug
  [diff.diffline|diff --git a/file1 b/file1]
  [diff.file_a|--- a/file1]
  [diff.file_b|+++ b/file1]
  [diff.hunk|@@ -1,16 +1,17 @@]
  [diff.deleted|-this is the first line]
  [diff.deleted|-this is the second line]
  [diff.deleted|-    third line starts with space]
  [diff.deleted|-+ starts with a plus sign]
  [diff.deleted|-][diff.tab|	][diff.deleted|this one with one tab]
  [diff.deleted|-][diff.tab|		][diff.deleted|now with full two tabs]
  [diff.deleted|-][diff.tab|	][diff.deleted|now tabs][diff.tab|		][diff.deleted|everywhere, much fun]
  [diff.inserted|+that is the first paragraph]
  [diff.inserted|+    this is the second line]
  [diff.inserted|+third line starts with space]
  [diff.inserted|+- starts with a minus sign]
  [diff.inserted|+][diff.tab|	][diff.inserted|this one with two tab]
  [diff.inserted|+][diff.tab|			][diff.inserted|now with full three tabs]
  [diff.inserted|+][diff.tab|	][diff.inserted|now there are tabs][diff.tab|		][diff.inserted|everywhere, much fun]
   
   this line won't change
   
   two lines are going to
  [diff.deleted|-be changed into three!]
  [diff.inserted|+(entirely magically,]
  [diff.inserted|+ assuming this works)]
  [diff.inserted|+be changed into four!]
   
  [diff.deleted|-three of those lines will]
  [diff.deleted|-collapse onto one]
  [diff.deleted|-(to see if it works)]
  [diff.inserted|+three of those lines have]
  [diff.inserted|+collapsed onto one]
  $ sl diff --config experimental.worddiff=True --color=debug
  [diff.diffline|diff --git a/file1 b/file1]
  [diff.file_a|--- a/file1]
  [diff.file_b|+++ b/file1]
  [diff.hunk|@@ -1,16 +1,17 @@]
  [diff.deleted|-][diff.deleted.changed|this][diff.deleted.unchanged| is the first ][diff.deleted.changed|line]
  [diff.deleted|-][diff.deleted.unchanged|this is the second line]
  [diff.deleted|-][diff.deleted.changed|    ][diff.deleted.unchanged|third line starts with space]
  [diff.deleted|-][diff.deleted.changed|+][diff.deleted.unchanged| starts with a ][diff.deleted.changed|plus][diff.deleted.unchanged| sign]
  [diff.deleted|-][diff.tab|	][diff.deleted.unchanged|this one with ][diff.deleted.changed|one][diff.deleted.unchanged| tab]
  [diff.deleted|-][diff.tab|		][diff.deleted.unchanged|now with full ][diff.deleted.changed|two][diff.deleted.unchanged| tabs]
  [diff.deleted|-][diff.tab|	][diff.deleted.unchanged|now ][diff.deleted.unchanged|tabs][diff.tab|		][diff.deleted.unchanged|everywhere, much fun]
  [diff.inserted|+][diff.inserted.changed|that][diff.inserted.unchanged| is the first ][diff.inserted.changed|paragraph]
  [diff.inserted|+][diff.inserted.changed|    ][diff.inserted.unchanged|this is the second line]
  [diff.inserted|+][diff.inserted.unchanged|third line starts with space]
  [diff.inserted|+][diff.inserted.changed|-][diff.inserted.unchanged| starts with a ][diff.inserted.changed|minus][diff.inserted.unchanged| sign]
  [diff.inserted|+][diff.tab|	][diff.inserted.unchanged|this one with ][diff.inserted.changed|two][diff.inserted.unchanged| tab]
  [diff.inserted|+][diff.tab|			][diff.inserted.unchanged|now with full ][diff.inserted.changed|three][diff.inserted.unchanged| tabs]
  [diff.inserted|+][diff.tab|	][diff.inserted.unchanged|now ][diff.inserted.changed|there are ][diff.inserted.unchanged|tabs][diff.tab|		][diff.inserted.unchanged|everywhere, much fun]
   
   this line won't change
   
   two lines are going to
  [diff.deleted|-][diff.deleted.unchanged|be changed into ][diff.deleted.changed|three][diff.deleted.unchanged|!]
  [diff.inserted|+][diff.inserted.changed|(entirely magically,]
  [diff.inserted|+][diff.inserted.changed| assuming this works)]
  [diff.inserted|+][diff.inserted.unchanged|be changed into ][diff.inserted.changed|four][diff.inserted.unchanged|!]
   
  [diff.deleted|-][diff.deleted.unchanged|three of those lines ][diff.deleted.changed|will]
  [diff.deleted|-][diff.deleted.changed|collapse][diff.deleted.unchanged| onto one]
  [diff.deleted|-][diff.deleted.changed|(to see if it works)]
  [diff.inserted|+][diff.inserted.unchanged|three of those lines ][diff.inserted.changed|have]
  [diff.inserted|+][diff.inserted.changed|collapsed][diff.inserted.unchanged| onto one]

multibyte character shouldn't be broken up in word diff:

  $ $PYTHON <<'EOF'
  > with open("utf8", "wb") as f:
  >     f.write(b"blah \xe3\x82\xa2 blah\n")
  > EOF
  $ sl ci -Am 'add utf8 char' utf8
  $ $PYTHON <<'EOF'
  > with open("utf8", "wb") as f:
  >     f.write(b"blah \xe3\x82\xa4 blah\n")
  > EOF
  $ sl ci -m 'slightly change utf8 char' utf8

  $ sl diff --config experimental.worddiff=True --color=debug -c.
  [diff.diffline|diff --git a/utf8 b/utf8]
  [diff.file_a|--- a/utf8]
  [diff.file_b|+++ b/utf8]
  [diff.hunk|@@ -1,1 +1,1 @@]
  [diff.deleted|-][diff.deleted.unchanged|blah ][diff.deleted.changed|\xe3\x82\xa2][diff.deleted.unchanged| blah] (esc)
  [diff.inserted|+][diff.inserted.unchanged|blah ][diff.inserted.changed|\xe3\x82\xa4][diff.inserted.unchanged| blah] (esc)

word diff is disabled if HGPLAIN=1

  $ HGPLAIN=1 sl diff --config experimental.worddiff=True --color=debug -c.
  diff --git a/utf8 b/utf8
  --- a/utf8
  +++ b/utf8
  @@ -1,1 +1,1 @@
  -blah \xe3\x82\xa2 blah (esc)
  +blah \xe3\x82\xa4 blah (esc)


test trailing spaces color diff

  $ newclientrepo

  $ cat > file1 << EOF
  > this is the first line
  > this is the second line
  > EOF
  $ sl add file1
  $ sl ci -m 'commit'

  $ cat > file1 << EOF
  > this is the first line
  > this is the second line 
  > EOF
the second line should end with diff.trailingwhitespace
  $ sl diff --config experimental.worddiff=True --color=debug
  [diff.diffline|diff --git a/file1 b/file1]
  [diff.file_a|--- a/file1]
  [diff.file_b|+++ b/file1]
  [diff.hunk|@@ -1,2 +1,2 @@]
   this is the first line
  [diff.deleted|-][diff.deleted.unchanged|this is the second line]
  [diff.inserted|+][diff.inserted.unchanged|this is the second line][diff.trailingwhitespace| ]

test that word diff aligns insertions and deletions on line, whitespace, and separator boundaries

  $ newclientrepo

  $ cat > paths << EOF
  > ./a/b/identity/Cargo.toml ./a/b/linux/Cargo.toml
  > src/a/foo.rs,src/a/bar.rs
  > EOF
  $ sl add paths
  $ sl ci -m 'commit'

  $ cat > paths << EOF
  > ./a/b/identity/Cargo.toml ./a/b/jwk/Cargo.toml ./a/b/linux/Cargo.toml
  > src/a/foo.rs,src/a/mid.rs,src/a/bar.rs
  > EOF
  $ sl diff --config experimental.worddiff=True --color=debug
  [diff.diffline|diff --git a/paths b/paths]
  [diff.file_a|--- a/paths]
  [diff.file_b|+++ b/paths]
  [diff.hunk|@@ -1,2 +1,2 @@]
  [diff.deleted|-][diff.deleted.unchanged|./a/b/identity/Cargo.toml ][diff.deleted.unchanged|./a/b/linux/Cargo.toml]
  [diff.deleted|-][diff.deleted.unchanged|src/a/foo.rs,][diff.deleted.unchanged|src/a/bar.rs]
  [diff.inserted|+][diff.inserted.unchanged|./a/b/identity/Cargo.toml ][diff.inserted.changed|./a/b/jwk/Cargo.toml ][diff.inserted.unchanged|./a/b/linux/Cargo.toml]
  [diff.inserted|+][diff.inserted.unchanged|src/a/foo.rs,][diff.inserted.changed|src/a/mid.rs,][diff.inserted.unchanged|src/a/bar.rs]

  $ cat > indented << EOF
  >     a(1)
  >     b(2)
  > EOF
  $ sl add indented
  $ sl ci -m 'indented'

  $ cat > indented << EOF
  >     x(1)
  >     mid()
  >     b(20)
  > EOF
  $ sl diff --config experimental.worddiff=True --color=debug indented
  [diff.diffline|diff --git a/indented b/indented]
  [diff.file_a|--- a/indented]
  [diff.file_b|+++ b/indented]
  [diff.hunk|@@ -1,2 +1,3 @@]
  [diff.deleted|-][diff.deleted.unchanged|    ][diff.deleted.changed|a][diff.deleted.unchanged|(1)]
  [diff.deleted|-][diff.deleted.unchanged|    b(][diff.deleted.changed|2][diff.deleted.unchanged|)]
  [diff.inserted|+][diff.inserted.unchanged|    ][diff.inserted.changed|x][diff.inserted.unchanged|(1)]
  [diff.inserted|+][diff.inserted.changed|    mid()]
  [diff.inserted|+][diff.inserted.unchanged|    b(][diff.inserted.changed|20][diff.inserted.unchanged|)]
