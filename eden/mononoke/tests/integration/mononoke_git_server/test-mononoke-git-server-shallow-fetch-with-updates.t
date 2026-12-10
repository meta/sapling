# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"

# Setup git repository
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ git tag -a -m"new tag" first_tag
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qam "Add file2"
  $ echo "this is file3" > file3
  $ git add file3
  $ git commit -qam "Add file3"
  $ echo "this is file4" > file4
  $ git add file4
  $ git commit -qam "Add file4"
  $ echo "this is file5" > file5
  $ git add file5
  $ git commit -qam "Add file5"
  $ git tag -a empty_tag -m ""

# Import it into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO_ORIGIN" --generate-bookmarks full-repo

# Start up the Mononoke Git Service
  $ monolode start git
  git server is up at * (pid *) (glob)
# Shallow clone the Git repo from Mononoke at depth of 1
  $ monolode clone repo repo -- --depth 1 --single-branch -b main 2>/dev/null

# Fetch for latest commits while maintaining the same shallow depth. Since nothing was pushed, there should be no new commits to fetch
  $ cd repo
  $ git log --format=%H -1
  1b45cf3ca36a5feea675bf45b5fc6e9abb160886
  $ git fetch -k --progress origin +refs/heads/main:refs/remotes/origin/main --depth 1 --no-tags --force > $TESTTMP/actual_fetch 2>&1
  $ grep -q "Receiving objects" $TESTTMP/actual_fetch && echo true
  [1]

# Push a new commit to the repo
  $ cd "$TESTTMP"
  $ monolode clone repo push_repo 2>/dev/null
  $ cd push_repo
  $ echo "this is file6" > file6
  $ git add file6
  $ git commit -qam "Add file6"
  $ git push -q origin main

# Fetch at the same shallow depth. Since there was a new commit, we should see data being fetched
  $ cd "$TESTTMP/repo"
  $ git fetch --progress -k origin +refs/heads/main:refs/remotes/origin/main --depth 1 --no-tags --force > $TESTTMP/actual_fetch 2>&1
  $ grep -q "Receiving objects" $TESTTMP/actual_fetch && echo true
  true
  $ git log --format=%s -1 origin/main
  Add file6

# Push another new commit to the repo
  $ cd "$TESTTMP/push_repo"
  $ echo "this is file7" > file7
  $ git add file7
  $ git commit -qam "Add file7"
  $ git push -q origin main

# Fetch again at the same shallow depth, which receives the new commit
  $ cd "$TESTTMP/repo"
  $ git fetch --progress -k origin +refs/heads/main:refs/remotes/origin/main --depth 1 --no-tags --force > $TESTTMP/actual_fetch 2>&1
  $ grep -q "Receiving objects" $TESTTMP/actual_fetch && echo true
  true
  $ git log --format=%s -1 origin/main
  Add file7

# The local branch stays where it was; fetch only moves the remote-tracking ref
  $ git log --format=%H -1
  1b45cf3ca36a5feea675bf45b5fc6e9abb160886
