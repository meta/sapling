# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

#include "lib-git-push-setup.t"

  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"

# Setup git repository
  $ monolode clone repo "$GIT_REPO_ORIGIN"
  Cloning into '$TESTTMP/origin/repo-git'...
  warning: You appear to have cloned an empty repository.
  $ cd "$GIT_REPO_ORIGIN"
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qam "Add file2"

# Push Git repository to Mononoke
  $ git push origin --all
  To https://*/repos/git/ro/repo.git (glob)
   * [new branch]      main -> main
