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
  $ git tag -a empty_tag -m ""

# Import it into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO_ORIGIN" --generate-bookmarks full-repo

# Start up the Mononoke Git Service
  $ monolode start git
  git server is up at * (pid *) (glob)
# Shallow clone the Git repo from Mononoke at depth of 1
  $ monolode clone repo repo -- --depth 1 --single-branch -b main 2>/dev/null

# Fetch at the same shallow depth, twice. Nothing was pushed, so neither fetch receives any objects
  $ cd repo
  $ git fetch -k --progress origin +refs/heads/main:refs/remotes/origin/main --depth 1 --no-tags --force > $TESTTMP/actual_fetch 2>&1
  $ grep -q "Receiving objects" $TESTTMP/actual_fetch && echo true
  [1]
  $ git fetch -k --progress origin +refs/heads/main:refs/remotes/origin/main --depth 1 --no-tags --force > $TESTTMP/actual_fetch 2>&1
  $ grep -q "Receiving objects" $TESTTMP/actual_fetch && echo true
  [1]
