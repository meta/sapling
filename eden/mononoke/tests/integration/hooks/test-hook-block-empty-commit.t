# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

#include "lib-hook-repo.t"

  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"block_empty_commit": {}}' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"block_empty_commit": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

  $ sl up -q tip

  $ echo 1 > 1 && sl -q addremove && sl ci -m empty
  $ sl revert -r ".^" 1 && sl commit --amend
  $ sl push -r . --to main
  pushing rev 86565fe0334c to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 0 trees for upload
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, 86565fe0334c] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_empty_commit for 88c0e778de3278141c2b41a1226caddf51525dc4cff25139b3522c305cee0323: You must include file changes in your commit for it to land
  [255]

  $ echo 1 > 1 && sl addremove && sl ci --amend -m nonempty
  adding 1
  $ sl push -r . --to main
  pushing rev 4d6d9aeac877 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, 4d6d9aeac877] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 4d6d9aeac877
