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

# Push all the changes made so far
  $ git push origin --all --follow-tags
  To https://*/repos/git/ro/repo.git (glob)
     e8615d6..e8b927e  main -> main
   * [new branch]      new_branch -> new_branch
   * [new tag]         past_tag -> past_tag
   * [new tag]         push_tag -> push_tag

# Ensure that all the pushed objects made it to the server
  $ ls $MONOLODE_DIR/data/blobs/blobs | grep "git_object" | wc -l
  12

# Ensure that all the packfile base items corresponding to those objects made it to the server
  $ ls $MONOLODE_DIR/data/blobs/blobs | grep "git_packfile_base_item" | wc -l
  16

# Ensure that we have entry in bonsai_tag_mapping table for the pushed tags
  >>> import sqlite3
  >>> db = sqlite3.connect(getenv("MONOLODE_DIR") + "/data/sqlite/sqlite_dbs")
  >>> for row in db.execute("SELECT tag_name, hex(changeset_id), hex(tag_hash), target_is_tag FROM bonsai_tag_mapping ORDER BY tag_name"):
  ...     print(*(v.decode() if isinstance(v, bytes) else v for v in row), sep="|")
  tags/empty_tag|1910A71753B6A3F0A308C44E85AE28EB57272D5519D53C4577AF4395784EFDB3|FB02ED046A1E75FE2ABB8763F7C715496AE36353|0
  tags/first_tag|5CA579C0E3EBEA708371B65CE559E5A51B231AD1B6F3CDFD874CA27362A2A6A8|8963E1F55D1346A07C3AEC8C8FC72BF87D0452B1|0
  tags/past_tag|42DD560265FB5465B9D5B66265B6C50C4B23A13F503ACAA63181A23CCD7CDB1E|9183B513199288101E5AAFB7F5F90B64092093DE|0
  tags/push_tag|04189410E1F520E08AAA430592C5F2B3DD2746AFBCE5DE80A1282ECA10B36A6E|EC8F5A7483999D8D78203A64786F3734D7737EE7|0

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
