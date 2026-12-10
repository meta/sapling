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
  $ GIT_REPO="${TESTTMP}/repo-git"

# Setup git repository
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ git tag -a -m "new tag" first_tag
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qam "Add file2"
# Create a new branch with a commit
  $ git checkout -b new_branch
  Switched to a new branch 'new_branch'
  $ echo "new file on new branch" > another_new_file
  $ git add .
  $ git commit -qam "New commit on new branch"
# Create another new branch with a commit
  $ git checkout -b another_branch
  Switched to a new branch 'another_branch'
  $ echo "another newly added file" > another_new_file
  $ git add .
  $ git commit -qam "Commit with another newly added file"
  $ git checkout main
  Switched to branch 'main'

  $ cd "$TESTTMP"
  $ git clone --mirror "$GIT_REPO_ORIGIN" repo-git
  Cloning into bare repository 'repo-git'...
  done.

# Import it into Mononoke
  $ gitimport -R repo --log-level WARN "$GIT_REPO" --generate-bookmarks full-repo

# Start up the Mononoke Git Service
  $ monolode start git
  git server is up at * (pid *) (glob)
# Clone the Git repo from Mononoke
  $ monolode clone repo repo 2>/dev/null
# List all the known refs
  $ cd repo
  $ git show-ref | sort
  65383a43aea4926032857fa6b08e45736b98ef61 refs/remotes/origin/another_branch
  8963e1f55d1346a07c3aec8c8fc72bf87d0452b1 refs/tags/first_tag
  b714f035ffaef456213df2667c59fd48911854a8 refs/remotes/origin/new_branch
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/heads/main
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/remotes/origin/HEAD
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/remotes/origin/main

# Delete some branches and push to remote
  $ git push origin --delete new_branch another_branch
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   - [deleted]         *_branch (glob)
   - [deleted]         *_branch (glob)

# Clone the repo in a new folder
  $ cd "$TESTTMP"
  $ monolode clone repo new_repo 2>/dev/null
  $ cd new_repo

# List all the known refs. Ensure that the deleted branches do not show up anymore
  $ git show-ref | sort
  8963e1f55d1346a07c3aec8c8fc72bf87d0452b1 refs/tags/first_tag
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/heads/main
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/remotes/origin/HEAD
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/remotes/origin/main
