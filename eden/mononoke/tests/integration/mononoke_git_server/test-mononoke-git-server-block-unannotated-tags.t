# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

#include "lib-git-tagged-repo-setup.t"

  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"block_unannotated_tags": {"options_json": "{}"}}' \
  >   'repo_config.bookmark_rules={"all": {"includes": [{"regex": ".*"}], "hooks": {"block_unannotated_tags": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo
  $ monolode start git
  git server is up at * (pid *) (glob)
  $ monolode clone repo repo 2>/dev/null
  $ cd repo

# Push unannotated tag - should fail
  $ git tag completely_new_tag
  $ git push origin completely_new_tag
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] completely_new_tag -> completely_new_tag (hooks failed:
    block_unannotated_tags for e8615d6f149b876be0a2f30a1c5bf0c42bf8e136: The un-annotated tag "tags/completely_new_tag" is not allowed in this repository.
  Use 'git tag [ -a | -s ]' for tags you want to propagate.
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]

# Push annotated tag - should succeed
  $ git tag -a -m "note" completely_new_annotated_tag
  $ git push origin completely_new_annotated_tag
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new tag]         completely_new_annotated_tag -> completely_new_annotated_tag
