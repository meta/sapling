# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

#include "lib-git-tagged-repo-setup.t"

  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"limit_tag_updates": {"options_json": "{}"}}' \
  >   'repo_config.bookmark_rules={"all": {"includes": [{"regex": ".*"}], "hooks": {"limit_tag_updates": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo
  $ monolode start git
  git server is up at * (pid *) (glob)
  $ monolode clone repo repo 2>/dev/null
  $ cd repo

# Recreate first_tag on the latest commit: the hook rejects the moved tag, but
# the forced update of empty_tag (the same tag object) goes through
  $ git tag -a -f -m "recreated tag still called first_tag" first_tag
  Updated tag 'first_tag' (was 8963e1f)
  $ git push --tags --force
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   + e8615d6...fb02ed0 empty_tag -> empty_tag (forced update)
   ! [remote rejected] first_tag -> first_tag (hooks failed:
    limit_tag_updates for *: Commit edits a tag tags/first_tag (glob)
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]
