# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

#include "lib-git-tagged-repo-setup.t"

  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "block_new_bookmark_creations_by_name": {
  >       "options_json": "{\"blocked_bookmarks\": \".*this_is_blocked.*\"}",
  >       "bypasses": [{"pushvar": "x-git-allow-all-bookmarks=1"}]
  >     }
  >   }' \
  >   'repo_config.bookmark_rules={
  >     "all": {"includes": [{"regex": ".*"}], "hooks": {"block_new_bookmark_creations_by_name": true}}
  >   }'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo
  $ monolode start git
  git server is up at * (pid *) (glob)
  $ monolode clone repo repo 2>/dev/null
  $ cd repo

# Moving an existing branch works
  $ echo new_file > new_file
  $ git add .
  $ git commit -qam "Commit"
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
     e8615d6..8ff9b0a  main -> main

# Creating a branch whose name matches the regex is blocked
  $ git checkout -b this_is_blocked
  Switched to a new branch 'this_is_blocked'
  $ echo branc_new_file > brand_new_file
  $ git add .
  $ git commit -qam "Commit"
  $ git push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   ! [remote rejected] this_is_blocked -> this_is_blocked (hooks failed:
    block_new_bookmark_creations_by_name for 8643610acce921ac6df12107a4e671da0406984f: Creation of bookmark "heads/this_is_blocked" was blocked because it matched the '.*this_is_blocked.*' regular expression
  
  For more information about hooks and bypassing, refer https://fburl.com/wiki/mb4wtk1j)
  error: failed to push some refs to 'https://localhost:$LOCAL_PORT/repos/git/ro/repo.git'
  [1]

# The bypass pushvar lets it through
  $ git -c http.extraHeader="x-git-allow-all-bookmarks: 1" push origin --all
  To https://localhost:$LOCAL_PORT/repos/git/ro/repo.git
   * [new branch]      this_is_blocked -> this_is_blocked
