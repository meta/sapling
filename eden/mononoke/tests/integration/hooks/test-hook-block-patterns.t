# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

#include "lib-hook-repo.t"

  $ cat > block_content_pattern.json <<EOF
  > {"pattern": "([@]nocommit)", "message": "File contains \${1}"}
  > EOF
  $ cat > block_commit_message_pattern.json <<EOF
  > {"pattern": "([@]nocommit)", "message": "Message contains \${1}"}
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "block_content_pattern": {"options_json": '"$(jq tojson block_content_pattern.json)"'},
  >     "block_commit_message_pattern": {"options_json": '"$(jq tojson block_commit_message_pattern.json)"'}
  >   }' \
  >   'repo_config.bookmark_rules={
  >     "main": {
  >       "includes": [{"name": "main"}],
  >       "hooks": {"block_content_pattern": true, "block_commit_message_pattern": true}
  >     }
  >   }'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

  $ sl up tip
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved

A commit without the marker is accepted.

  $ echo "foo" > foo
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev b27569b9b813 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, b27569b9b813] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to b27569b9b813

A commit message with the marker is rejected.

  $ echo "foo" >> foo
  $ sl ci -Aqm "My imperfect commit\nI've used @""nocommit so it's never commited"
  $ sl push -r . --to main
  pushing rev c47f23c6877c to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (b27569b9b813, c47f23c6877c] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_commit_message_pattern for a37d2b5419cd298ad8dd0c4f1a6e26f521678fbba54f7e0faaa622c6dea44cd5: Message contains [@]nocommit (re)
  [255]
  $ sl hide -q .

So is a file with the marker.

  $ echo "bar @""nocommit" > foo
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev 439123601c36 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (b27569b9b813, 439123601c36] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_content_pattern for a1fbf87464da1af79c010fafb8b3a449eab397df823dab9b28a52142b13b3aae: File contains [@]nocommit: foo (re)
  [255]
