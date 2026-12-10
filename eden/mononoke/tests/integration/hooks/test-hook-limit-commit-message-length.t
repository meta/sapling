# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

#include "lib-hook-repo.t"

  $ cat > limit_commit_message_length.json <<EOF
  > {
  >   "length_limit": 10,
  >   "display_title_length": 5
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "limit_commit_message_length": {"options_json": '"$(jq tojson limit_commit_message_length.json)"'}
  >   }' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"limit_commit_message_length": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

  $ sl up tip
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved

A short commit message is accepted.

  $ touch file1
  $ sl ci -Aqm 123456789
  $ sl push -r . --to main
  pushing rev e2f5d34d7bba to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, e2f5d34d7bba] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to e2f5d34d7bba

A message over the limit is rejected,

  $ sl up -q "min(all())"
  $ touch file2
  $ sl ci -Aqm "$(printf "%s\n%s" "foo" "123456")"
  $ sl push -r . --to main
  pushing rev 1575344098f0 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 1575344098f0] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    limit_commit_message_length for b18c034ae99ef40512570743c88dc6a96cff32588d007136cb0a4ce718e9cbed: Commit message length for 'foo' (10) exceeds length limit (>= 10)
  [255]

also when the length comes from multibyte UTF-8 characters.

  $ sl up -q "min(all())"
  $ touch file3
  $ sl ci -Aqm "$(printf "%s\n%s" "title_SHOULD BE STRIPPED IN MSG" "1234€")"
  $ sl push -r . --to main
  pushing rev a2202a3e7b6d to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, a2202a3e7b6d] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    limit_commit_message_length for ab7b992d921f4ddc75d002d1112b201a279f3763e6784037e71ed376e035619c: Commit message length for 'title' (39) exceeds length limit (>= 10)
  [255]
