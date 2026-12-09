#require eden git no-windows

EdenFS checkouts of a git repo: EdenFS reads through Sapling's GitStore, which
fetches file contents from the git remote when they are first read.

  $ . $TESTDIR/git.sh
  $ git init -q -b main sub-repo
  $ cd sub-repo
  $ echo s > s
  $ git add s
  $ git commit -qm sub
  $ cd
  $ git init -q -b main server-repo
  $ cd server-repo
  $ git config uploadpack.allowFilter true
  $ mkdir dir
  $ echo 1 > dir/a
  $ echo 2 > b
  $ git submodule add -q file://$TESTTMP/sub-repo sub
  $ git add -A
  $ git commit -qm A
  $ cd

The backing repo has no file contents.

  $ sl clone -q --git -U --config git.shallow=1 --config clone.use-eden=false file://$TESTTMP/server-repo backing
  $ missing() {
  >   git --git-dir=backing/.sl/store/git rev-list --objects --all --missing=print | grep '^[?]' | wc -l
  > }
  $ missing
  3

  $ eden clone --rev main backing checkout
  Cloning new repository at $TESTTMP/checkout...
  Success.  Checked out commit * (glob)
  $ cat checkout/dir/a
  1
  $ missing
  2

Submodules aren't in the checkout, and sl doesn't report them as removed.

  $ ls checkout
  b
  dir
  $ sl -R checkout status

A non-Git clone doesn't reuse a Git backing repo.

  $ sl clone -q --eden --eden-backing-repo backing mononoke://example.invalid/server-repo hg-client
  abort: backing repo $TESTTMP/backing is a Git repo and cannot be used for this non-Git clone (use --eden-backing-repo to pick another)
  [255]
