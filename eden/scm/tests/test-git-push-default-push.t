#require git no-eden

  $ . $TESTDIR/git.sh

Initialize the server repos.

  $ git init -q --bare -b main repo-1.git
  $ git init -q --bare -b main repo-2.git

Initialize the Sapling repo.

  $ sl clone -q --git "$TESTTMP/repo-1.git" client-repo
  $ cd client-repo
  $ sl paths --add default-push "$TESTTMP/repo-2.git"
  $ touch testfile
  $ sl add testfile
  $ sl commit testfile -m testcommit

Pushing without specifying a path pushes to the 'default-push' path.

  $ sl push -q -r . --to main --create

  $ GIT_DIR="$TESTTMP/repo-1.git" git log --pretty=format:%s%n
  fatal: your current branch 'main' does not have any commits yet
  [128]

  $ GIT_DIR="$TESTTMP/repo-2.git" git log --pretty=format:%s%n
  testcommit

After deleting the 'default-push' path,
pushing without specifying a path pushes to the 'default' path

  $ sl paths --delete default-push
  $ sl push -q -r . --to main --create

  $ GIT_DIR="$TESTTMP/repo-1.git" git log --pretty=format:%s%n
  testcommit

  $ GIT_DIR="$TESTTMP/repo-2.git" git log --pretty=format:%s%n
  testcommit

Git pushes never rebase, so --no-rebase is accepted and pushes as usual

  $ echo 1 >> testfile
  $ sl commit -m second
  $ sl push -q -r . --to main --no-rebase
  $ GIT_DIR="$TESTTMP/repo-1.git" git log -1 --pretty=%s
  second

and --rebase is an error

  $ sl push -q -r . --to main --rebase
  abort: Git pushes never rebase, so --rebase is not supported
  [255]

:pushurl is used for Git pushes when defined

  $ git init -q --bare -b main "$TESTTMP/repo-pushurl.git"
  $ cat >> .sl/config << EOF
  > [paths]
  > default:pushurl = file://$TESTTMP/repo-pushurl.git
  > EOF
  $ echo 2 >> testfile
  $ sl commit -m third
  $ sl push -q -r . --to main --create

The push went to the :pushurl repo, not the 'default' repo:

  $ GIT_DIR="$TESTTMP/repo-pushurl.git" git log -1 --pretty=%s
  third

  $ GIT_DIR="$TESTTMP/repo-1.git" git log -1 --pretty=%s
  second

Pull still uses the main 'default' URL, not :pushurl:

  $ cd ..
  $ git clone -q "$TESTTMP/repo-1.git" other-repo
  $ cd other-repo
  $ echo other > otherfile
  $ git add otherfile
  $ git commit -q -m othercommit
  $ git push -q origin main
  $ cd ../client-repo
  $ sl pull -q
  $ sl log -r remote/main -T '{desc}\n'
  othercommit
