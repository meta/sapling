# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

#include "lib-git-tagged-repo-setup.t"

  $ monolode start git
  git server is up at * (pid *) (glob)
  $ monolode clone repo repo 2>/dev/null

# Push an annotated tag into a ref namespace
  $ cd repo
  $ git tag -a -m "new tag in namespace" tag_in_namespace
  $ git push origin tag_in_namespace:refs/namespaces/some_namespace/refs/tags/tag_in_namespace
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new reference]   tag_in_namespace -> refs/namespaces/some_namespace/refs/tags/tag_in_namespace

# A fresh mirror clone has every branch and tag, the namespaced tag included
  $ cd "$TESTTMP"
  $ monolode clone repo new_repo -- --mirror 2>/dev/null
  $ cd new_repo
  $ git show-ref -d | sort
  0fa7d8077d195319e2889bba0523101ffefa52dd refs/namespaces/some_namespace/refs/tags/tag_in_namespace
  8963e1f55d1346a07c3aec8c8fc72bf87d0452b1 refs/tags/first_tag
  8ce3eae44760b500bf3f2c3922a95dcd3c908e9e refs/tags/first_tag^{}
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/heads/main
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/namespaces/some_namespace/refs/tags/tag_in_namespace^{}
  e8615d6f149b876be0a2f30a1c5bf0c42bf8e136 refs/tags/empty_tag^{}
  fb02ed046a1e75fe2abb8763f7c715496ae36353 refs/tags/empty_tag
