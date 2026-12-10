# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git jq

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"
  $ GIT_REPO="${TESTTMP}/repo-git"
  $ SCUBA="$MONOLODE_DIR/logs/git_scuba.json"

# Setup git repository
  $ mkdir -p "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ git init -q
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ old_head=$(git rev-parse HEAD)
# Create a tag pointing to the first commit
  $ git tag -a -m "new tag" first_tag
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qam "Add file2"
# Create another tag pointing to the second commit
  $ git tag -a -m "second tag" second_tag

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
  $ cd repo

# Add some new commits to the cloned repo and push it to remote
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

# Push all the changes made so far
  $ git push origin --all --follow-tags
  To https://*/repos/git/ro/repo.git (glob)
     e8615d6..e8b927e  main -> main
   * [new branch]      new_branch -> new_branch
   * [new tag]         past_tag -> past_tag
   * [new tag]         push_tag -> push_tag

# Verify that we log the size of the packfile used in push (the value is non-deterministic)
  $ jq -s 'any(.[]; .int.packfile_size > 0)' "$SCUBA"
  true

# Verify the timed futures logged with log tags show up in scuba logs
  $ jq .normal "$SCUBA" | grep -E "Packfile|GitImport|Bookmark movement|Prerequisite|Objects|Prefetched|Content Blob|Bonsai Changeset|Finalize Batch|Push|Import" | sort
    "log_tag": "Bookmark movement completed",
    "log_tag": "Completed Bonsai Changeset creation for all commits",
    "log_tag": "Completed Finalize Batch for all commits",
    "log_tag": "Completed Finalize Batch",
    "log_tag": "Created Bonsai Changeset for Git Commit",
    "log_tag": "Created Bonsai Changeset for Git Commit",
    "log_tag": "Decoded objects from Packfile",
    "log_tag": "Fetched Prerequisite Objects",
    "log_tag": "GitImport, Derivation and Bonsai creation completed",
    "log_tag": "Packfile stats",
    "log_tag": "Parsed complete Packfile",
    "log_tag": "Prefetched existing BonsaiGit Mappings",
    "log_tag": "Sent Packfile OK",
    "log_tag": "Uploaded Content Blob, Git Blob, Commits and Trees for all commits",
    "log_tag": "Uploaded Content Blob, Git Blob, Commits and Trees",
    "log_tag": "Uploaded Content Blob, Git Blob, Commits and Trees",
    "log_tag": "Uploaded Content Blob, Git Blob, Commits and Trees",
    "log_tag": "Verified Packfile Checksum",
    "msg": "Import",
    "msg": "Import",
    "msg": "Import",
    "msg": "Import",
    "msg": "Import",
    "msg": "Import",
    "msg": "Import",
    "msg": "Import",
    "msg": "Import",
    "msg": "Import",
    "msg": "Push",
    "msg": "Push",
    "msg": "Push",
    "msg": "Push",
    "msg": "Push",
    "msg": "Push",
    "msg": "Push",
