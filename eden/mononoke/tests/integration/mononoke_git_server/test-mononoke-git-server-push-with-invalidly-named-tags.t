# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

#include "lib-git-push-setup.t"

  $ GIT_REPO_ORIGIN="${TESTTMP}/origin/repo-git"
  $ GIT_REPO="${TESTTMP}/repo-git"

# Setup git repository, with an annotated tag outside refs/tags
  $ monolode clone repo "$GIT_REPO_ORIGIN" 2>/dev/null
  $ cd "$GIT_REPO_ORIGIN"
  $ echo "this is file1" > file1
  $ git add file1
  $ git commit -qam "Add file1"
  $ git tag -a -m "incorrectly named tag" incorrect_tag
  $ mv .git/refs/tags/incorrect_tag .git/refs/incorrect_tag
  $ echo "this is file2" > file2
  $ git add file2
  $ git commit -qam "Add file2"

# Push Git repository to Mononoke
  $ git push origin refs/heads/main:refs/heads/main refs/incorrect_tag:refs/incorrect_tag
  To https://*/repos/git/ro/repo.git (glob)
   * [new branch]      main -> main
   * [new reference]   refs/incorrect_tag -> refs/incorrect_tag

# Clone the pushed Git repository from Mononoke (`monolode clone` makes no
# mirror clones, so include its generated git config by hand)
  $ monolode clone repo "$GIT_REPO" -- --mirror 2>/dev/null

  $ cd "$GIT_REPO"
  $ git show-ref
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/heads/main
  6f5d55eb96433995aca8f272263ae2ea50e40ec7 refs/incorrect_tag
