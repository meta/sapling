# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

#include "lib-hook-repo.t"

  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"block_noconflict_merge_commits": {}}' \
  >   'repo_config.bookmark_rules={
  >     "main": {"includes": [{"name": "main"}], "hooks": {"block_noconflict_merge_commits": true}}
  >   }'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

  $ sl up -q tip
  $ echo left > left && sl -q addremove && sl commit -m "left"
  $ sl prev -q
  [0a489c] c
  $ echo right > right && sl -q addremove && sl commit -m "right"

A merge created with --noconflict is rejected, even when the client-side push
guard is switched off
  $ sl merge --noconflict -m clean 'desc(left)'
  created conflict-free merge * (glob)
  $ sl push -r . --to main --config push.reject-noconflict-merges=false
  pushing rev 0d5c57bf3f3d to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 3 commits for upload
  edenapi: queue 2 files for upload
  edenapi: uploaded 2 files
  edenapi: queue 3 trees for upload
  edenapi: uploaded 3 trees
  edenapi: uploaded 3 changesets
  pushrebasing stack (0a489c6e2d2c, 0d5c57bf3f3d] (3 commits) to remote bookmark main
  abort: Server error: hooks failed:
    block_noconflict_merge_commits for 7b4e2a4cc7962f5617fd0f2d7204397d24b336f2493b2b98374b94ea92fc6c5f: This merge was created with 'sl merge --noconflict'. It only records that its parents can be merged automatically and must not be landed; land its parents and descendants instead.
  [255]

A plain merge of the same commits is not this hook's concern
  $ sl up -q 'desc(right)'
  $ sl merge -q 'desc(left)'
  $ sl commit -m "plain merge"
  $ sl push -r . --to main
  pushing rev c77be3614f9f to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 0 trees for upload
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, c77be3614f9f] (3 commits) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to c77be3614f9f
