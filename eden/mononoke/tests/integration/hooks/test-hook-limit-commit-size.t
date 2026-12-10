# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

  $ BYTE_LIMIT=10

#include "lib-hook-repo.t"

  $ cat > limit_commit_size.json <<EOF
  > {
  >   "commit_size_limit": $BYTE_LIMIT,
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

A commit within the limit is accepted.
  $ sl up -q "min(all())"
  $ for x in $(seq $BYTE_LIMIT); do echo -n 1 > $x; done
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev a86be3e1945e to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 10 files for upload
  edenapi: uploaded 10 files
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, a86be3e1945e] (1 commit) to remote bookmark main
  2 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 32fe29df09de

A file over the limit is rejected,
  $ LARGE_CONTENT=$(for _ in $(seq $(( $BYTE_LIMIT + 1 ))); do echo -n 1; done)
  $ sl up -q "min(all())"
  $ echo -n "$LARGE_CONTENT" > largefile
  $ sl ci -Aqm largefile
  $ sl push -r . --to main
  pushing rev 1b1ebc46c938 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 1b1ebc46c938] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    limit_commit_size for ab7ecfc2c37128a43520daa2667c44d27f9faf01c4cce9bb67b31c3430fccdd6: Too large: 11 > 10.
  [255]

as are many files that add up to more than the limit.
  $ sl up -q "min(all())"
  $ for x in $(seq $(( $BYTE_LIMIT + 1))); do echo -n 1 > "${x}_b"; done
  $ sl ci -Aqm largecommit
  $ sl push -r . --to main
  pushing rev ec494c5c2916 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, ec494c5c2916] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    limit_commit_size for d631394912fdebd4040f88b8a2a41c9f08ae307ed843a02898bc6b2b743c1c7a: Too large: 11 > 10.
  [255]

The bypass string in the commit message lets it through.
  $ sl commit --amend -m "@allow-large-files"
  $ sl push -r . --to main
  pushing rev 16f05bdad479 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 0 trees for upload
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 16f05bdad479] (1 commit) to remote bookmark main
  12 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to b1fefdff8186

Removing files whose total size is over the limit is accepted.
  $ sl up main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  $ for x in $(seq $(( $BYTE_LIMIT + 1))); do rm "${x}_b"; done
  $ sl ci -Aqm largeremove
  $ sl status --rev ".^::."
  R 10_b
  R 11_b
  R 1_b
  R 2_b
  R 3_b
  R 4_b
  R 5_b
  R 6_b
  R 7_b
  R 8_b
  R 9_b
  $ sl push -r . --to main
  pushing rev 2ba9603286b9 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (b1fefdff8186, 2ba9603286b9] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 2ba9603286b9
