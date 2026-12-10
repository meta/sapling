# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

# The git server accepts packfiles of up to 10 MiB
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)
  $ monolode knobs set scm/mononoke:git_server_max_packfile_size 10485760
  set scm/mononoke:git_server_max_packfile_size (ints)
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

# Add a commit with a file that's greater than the maximum request size for Mononoke Git
  $ cd repo
  >>> import os, pathlib
  >>> pathlib.Path(getenv("TESTTMP"), "repo", "large_file").write_bytes(os.urandom(15 * 1024 * 1024)) and None
  $ git add .
  $ git commit -qam "Commit with a very large file"

# The push is rejected
  $ git push origin --all --follow-tags
  error: remote unpack failed: Push rejected: Pushed packfile is too large for repo repo. The limit is 10485760, while the pushed packfile size is *. Try pushing fewer commits at once, or put large binary blobs into LFS. Only if you can't do that, consult the wiki https://fburl.com/git_push_blocked_by_size_limit. (glob)
  To https://*/repos/git/ro/repo.git (glob)
   ! [remote rejected] main -> main (Push rejected: Pushed packfile is too large for repo repo. The limit is 10485760, while the pushed packfile size is *. Try pushing fewer commits at once, or put large binary blobs into LFS. Only if you can't do that, consult the wiki https://fburl.com/git_push_blocked_by_size_limit.) (glob)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
