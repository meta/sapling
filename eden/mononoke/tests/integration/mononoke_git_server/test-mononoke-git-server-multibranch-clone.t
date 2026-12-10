# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

# Integration test based on scenario: https://internalfb.com/excalidraw/EX180257
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"
  $ GIT_REPO="${TESTTMP}/repo-git"

# Setup git repository
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
# Add a base commit on main
  $ echo "this is origin" > origin
  $ git add origin
  $ git commit -qam "Add origin"
# Create branch R1 from main and add three commits on it
  $ git checkout -qb R1
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1 in branch R1"
  $ echo "this is file1.1" > file1
  $ git add file1
  $ git commit -qam "Modified file1 -> file1.1 in branch R1"
  $ echo "this is file1.2" > file1
  $ git add file1
  $ git commit -qam "Modified file1.1 -> file1.2 in branch R1"
# Create branch R2 from main and add two commits on it
  $ git checkout -qb R2 main
  $ echo "this is file1.2" > file1
  $ git add file1
  $ git commit -qam "Add file1.2 in branch R2"
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Modified file1.2 -> file1 in branch R2"

  $ cd "$TESTTMP"
  $ git clone --mirror "$GIT_REPO_ORIGIN" repo-git
  Cloning into bare repository 'repo-git'...
  done.

# Capture all the known Git objects from the repo
  $ cd $GIT_REPO
  $ git rev-list --objects --all | git cat-file --batch-check='%(objectname) %(objecttype) %(rest)' | sort > $TESTTMP/object_list

# Import it into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO" --generate-bookmarks full-repo

# Start up the Mononoke Git Service
  $ monolode start git
  git server is up at * (pid *) (glob)
# Clone the Git repo from Mononoke
  $ monolode clone repo repo 2>/dev/null
# Verify that we get the same Git repo back that we started with
  $ cd repo
  $ git rev-list --objects --all | git cat-file --batch-check='%(objectname) %(objecttype) %(rest)' | sort > $TESTTMP/new_object_list
  $ diff -u $TESTTMP/new_object_list $TESTTMP/object_list
