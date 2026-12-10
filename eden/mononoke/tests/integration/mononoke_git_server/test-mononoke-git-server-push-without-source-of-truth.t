# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

# `create-repo --git` records Mononoke as the repo's git source of truth:
# remove that record, so the git server refuses pushes
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  >>> import sqlite3
  >>> db = sqlite3.connect(getenv("MONOLODE_DIR") + "/data/sqlite/sqlite_dbs")
  >>> with db: db.execute("DELETE FROM git_repositories_source_of_truth") and None
  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"
  $ GIT_REPO="${TESTTMP}/repo-git"

# Setup git repository
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ old_head=$(git rev-parse HEAD)
  $ git tag -a -m "new tag" first_tag
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qam "Add file2"
  $ git tag -a empty_tag -m ""
  $ cd "$TESTTMP"
  $ git clone "$GIT_REPO_ORIGIN"
  Cloning into 'repo-git'...
  done.

# Import it into Mononoke
  $ gitimport -R repo --log-level WARN "$GIT_REPO" --generate-bookmarks full-repo

# Start up the Mononoke Git Service
  $ monolode start git
  git server is up at * (pid *) (glob)
# Clone the Git repo from Mononoke
  $ monolode clone repo repo 2>/dev/null

# Add some new commits to the cloned repo and push it to remote
  $ cd repo
  $ echo "newly added file" > new_file
  $ git add .
  $ git commit -qam "Commit with newly added file"
  $ git checkout -b new_branch
  Switched to a new branch 'new_branch'
  $ echo "new file on new branch" > another_new_file
  $ git add .
  $ git commit -qam "New commit on new branch"
  $ git tag -a -m "Tag for push" push_tag
  $ git tag -a -m "Tag pointing in the past" past_tag $old_head

# Push all the changes made so far. This push should fail since Mononoke is not the Source of Truth for this repo
  $ git push origin --all --follow-tags
  error: remote unpack failed: Push rejected: Mononoke is not the source of truth for repo repo
  To https://*/repos/git/ro/repo.git (glob)
   ! [remote rejected] main -> main (Push rejected: Mononoke is not the source of truth for repo repo)
   ! [remote rejected] new_branch -> new_branch (Push rejected: Mononoke is not the source of truth for repo repo)
   ! [remote rejected] past_tag -> past_tag (Push rejected: Mononoke is not the source of truth for repo repo)
   ! [remote rejected] push_tag -> push_tag (Push rejected: Mononoke is not the source of truth for repo repo)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]

# Set Mononoke to be the Source of Truth for this repo
  >>> with db: db.execute("INSERT INTO git_repositories_source_of_truth (repo_id, repo_name, source_of_truth) VALUES (1, CAST('repo' AS BLOB), 'mononoke')") and None

# Retry the push now, it should succeed
  $ git push origin --all --follow-tags
  To https://*/repos/git/ro/repo.git (glob)
     e8615d6..e8b927e  main -> main
   * [new branch]      new_branch -> new_branch
   * [new tag]         past_tag -> past_tag
   * [new tag]         push_tag -> push_tag

# Clone the repo in a new folder and list all the known refs. Ensure that the
# new branches and tags are present in the repo
  $ cd "$TESTTMP"
  $ monolode clone repo new_repo 2>/dev/null
  $ cd new_repo
  $ git show-ref | sort
  8963e1f55d1346a07c3aec8c8fc72bf87d0452b1 refs/tags/first_tag
  9183b513199288101e5aafb7f5f90b64092093de refs/tags/past_tag
  ad1d25082e63405c284b9dc2d4b63fd2c39bcc7e refs/remotes/origin/new_branch
  e8b927ed84aa5ab33aeada81770a2aaa94f111be refs/heads/main
  e8b927ed84aa5ab33aeada81770a2aaa94f111be refs/remotes/origin/HEAD
  e8b927ed84aa5ab33aeada81770a2aaa94f111be refs/remotes/origin/main
  ec8f5a7483999d8d78203a64786f3734d7737ee7 refs/tags/push_tag
  fb02ed046a1e75fe2abb8763f7c715496ae36353 refs/tags/empty_tag
