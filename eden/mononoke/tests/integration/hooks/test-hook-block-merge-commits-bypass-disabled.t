# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

#include "lib-hook-repo.t"

  $ cat > block_merge_commits.json <<EOF
  > {
  >  "disable_merge_bypass": true,
  >  "disable_merge_bypass_on_bookmarks": [
  >     "main"
  >  ],
  >  "commit_message_bypass_tag": "@merge-commit"
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"block_merge_commits": {"options_json": '"$(jq tojson block_merge_commits.json)"'}}' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"block_merge_commits": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

  $ setconfig remotenames.selectivepulldefault=main,feature


  $ sl up -q tip
  $ echo file1 > file1 && sl -q addremove && sl commit -m "file1"
  $ sl push -r . --to main
  pushing rev 3c7ceb974a6f to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, 3c7ceb974a6f] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 3c7ceb974a6f
 

  $ sl prev
  0 files updated, 0 files merged, 1 files removed, 0 files unresolved
  [0a489c] c
  $ echo file2 > file2 && sl -q addremove && sl commit -m "file2"
  $ sl push -r . --to feature --create
  pushing rev 71d10e5fbc60 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark feature
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  creating remote bookmark feature

  $ sl checkout main
  1 files updated, 0 files merged, 1 files removed, 0 files unresolved
  $ sl merge feature
  1 files updated, 0 files merged, 0 files removed, 0 files unresolved
  (branch merge, don't forget to commit)
  $ sl commit -m "merge commit"
The merge commit is rejected.
  $ sl push -r . --to main
  pushing rev 3b564bf6febc to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (3c7ceb974a6f, 3b564bf6febc] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_merge_commits for 045c30cf13a7ae933d7c173a0ca1cc382e8e42505e59a961e2541a5eac710e14: You must not commit merge commits
  [255]

  $ sl metaedit -m "commit message with bypass @merge-commit in message"
  $ sl push -r . --to main
  pushing rev 1275765c7903 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 0 trees for upload
  edenapi: uploaded 1 changeset
  pushrebasing stack (3c7ceb974a6f, 1275765c7903] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_merge_commits for 51446a935a031750698885b8418c0486bd46d856e24bb27ebf511c47b76a85ad: This repository can't have merge commits
  [255]

Allow the bypass repository-wide but keep it disabled on main, and
restart the server to load the new hook config.
  $ cat > block_merge_commits.json <<EOF
  > {
  >  "disable_merge_bypass": false,
  >  "disable_merge_bypass_on_bookmarks": [
  >     "main"
  >  ],
  >  "commit_message_bypass_tag": "@merge-commit"
  > }
  > EOF
  $ monolode config set -R repo 'repo_config.hook_definitions.block_merge_commits.options_json='"$(jq tojson block_merge_commits.json)" --wait
  set repo_config.hook_definitions.block_merge_commits.options_json in the RepoSpec for repo
  slapi: reloaded config

  $ sl push -r . --to main
  pushing rev 1275765c7903 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  pushrebasing stack (3c7ceb974a6f, 1275765c7903] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_merge_commits for 51446a935a031750698885b8418c0486bd46d856e24bb27ebf511c47b76a85ad: This bookmark can't have merge commits
  [255]

