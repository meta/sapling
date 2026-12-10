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

# Push a branch with the ref-spec referencing a tag name instead of a commit hash
  $ cd repo
  $ git push origin first_tag:refs/heads/new_bookmark
  To https://*/repos/git/ro/repo.git (glob)
   * [new branch]      first_tag -> new_bookmark

# Cloning the repo in a new folder
  $ cd "$TESTTMP"
  $ monolode clone repo new_repo 2>/dev/null
  $ cd new_repo

# List all the known refs. Note that the branch new_bookmark is now parsed correctly as a branch and not as a tag
  $ git show-ref -d | sort
  8963e1f55d1346a07c3aec8c8fc72bf87d0452b1 refs/tags/first_tag
  8ce3eae44760b500bf3f2c3922a95dcd3c908e9e refs/remotes/origin/new_bookmark
  8ce3eae44760b500bf3f2c3922a95dcd3c908e9e refs/tags/first_tag^{}
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/heads/main
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/remotes/origin/HEAD
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/remotes/origin/main
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/tags/empty_tag^{}
  fb02ed046a1e75fe2abb8763f7c715496ae36353 refs/tags/empty_tag

# The bonsai tag mapping table also confirms that we do not treat new_bookmark as a tag
  >>> import sqlite3
  >>> db = sqlite3.connect(getenv("MONOLODE_DIR") + "/data/sqlite/sqlite_dbs")
  >>> for row in db.execute("SELECT tag_name, hex(changeset_id), hex(tag_hash), target_is_tag FROM bonsai_tag_mapping ORDER BY tag_name"):
  ...     print(*(v.decode() if isinstance(v, bytes) else v for v in row), sep="|")
  tags/empty_tag|1910A71753B6A3F0A308C44E85AE28EB57272D5519D53C4577AF4395784EFDB3|FB02ED046A1E75FE2ABB8763F7C715496AE36353|0
  tags/first_tag|5CA579C0E3EBEA708371B65CE559E5A51B231AD1B6F3CDFD874CA27362A2A6A8|8963E1F55D1346A07C3AEC8C8FC72BF87D0452B1|0
