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

# Setup git repository
  $ GIT_REPO_ORIGIN="$TESTTMP/origin/repo-git"
  $ git init -q "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qam "Add file2"
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO_ORIGIN" --generate-bookmarks full-repo
  $ monolode start git
  git server is up at * (pid *) (glob)
  $ monolode clone repo repo 2>/dev/null

# Push a new commit to two commit cloud refs. The server accepts them, but
# does not advertise them as refs.
  $ cd repo
  $ echo "newly added file" > new_file
  $ git add .
  $ git commit -qam "Commit with newly added file"
  $ git push origin HEAD:refs/commitcloud/upload_1 HEAD:refs/commitcloud/upload_2
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new reference]   HEAD -> refs/commitcloud/upload_1
   * [new reference]   HEAD -> refs/commitcloud/upload_2
  $ git ls-remote origin
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136	HEAD
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136	refs/heads/main
