# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

  $ BYTE_LIMIT=5
  $ OVERRIDE_BYTE_LIMIT=10

#include "lib-hook-repo.t"

  $ cat > limit_commit_size.json <<EOF
  > {
  >   "commit_size_limit": $BYTE_LIMIT,
  >   "path_overrides": [{"path_regex": "b$", "commit_size_limit": 10}],
  >   "too_many_files_message": "Too many files: \${count} > \${limit}.",
  >   "too_large_message": "Too large: \${size} > \${limit}."
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "limit_commit_size": {
  >       "options_json": '"$(jq tojson limit_commit_size.json)"',
  >       "bypasses": [{"commit_message": "@allow-large-files"}]
  >     }
  >   }' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"limit_commit_size": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

A commit within the override limit is accepted.
  $ sl up -q "min(all())"
  $ for x in $(seq $(($OVERRIDE_BYTE_LIMIT))); do echo -n 1 > "${x}_b"; done
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev 39b69ae8d77e to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 10 files for upload
  edenapi: uploaded 10 files
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 39b69ae8d77e] (1 commit) to remote bookmark main
  2 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 9d897aed6c96

A commit over it is rejected.
  $ sl up -q "min(all())"
  $ for x in $(seq $(($OVERRIDE_BYTE_LIMIT + 1))); do echo -n 1 > "${x}_b"; done
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev 87c73373ef62 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 87c73373ef62] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    limit_commit_size for 848634e74fa392b4c022bb767862ae6c6b6b5eabdbf39de935084fae2e7a8d0f: Too large: 11 > 10.
  [255]
