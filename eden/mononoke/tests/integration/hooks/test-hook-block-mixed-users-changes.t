# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

#include "lib-hook-repo.t"

  $ cat > block_mixed_users_changes.json <<EOF
  > {
  >  "users_prefix": "users/"
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={
  >     "block_mixed_users_changes": {"options_json": '"$(jq tojson block_mixed_users_changes.json)"'}
  >   }' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"block_mixed_users_changes": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

  $ sl up -q tip

A commit that only changes users/ is accepted,
  $ mkdir -p users/alice
  $ echo "sandbox" > users/alice/test.txt
  $ sl ci -Aqm "users only"
  $ sl push -r . --to main
  pushing rev fe02223a63a5 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 3 trees for upload
  edenapi: uploaded 3 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, fe02223a63a5] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to fe02223a63a5

as is one that only changes paths outside users/.
  $ echo "prod code" > lib.rs
  $ sl ci -Aqm "non-users only"
  $ sl push -r . --to main
  pushing rev d71791e71f23 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (fe02223a63a5, d71791e71f23] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to d71791e71f23

A commit that changes both is rejected.
  $ echo "mixed sandbox" > users/alice/mixed.txt
  $ echo "mixed prod" > mixed_prod.rs
  $ sl ci -Aqm "mixed changes"
  $ sl push -r . --to main
  pushing rev 26fdcc2e535b to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 2 files for upload
  edenapi: uploaded 2 files
  edenapi: queue 3 trees for upload
  edenapi: uploaded 3 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (d71791e71f23, 26fdcc2e535b] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    block_mixed_users_changes for 5c44b071c82e838b321e88c9aa5ba0eacb90f6c00474d204a9221ad7606f5c4e: Your commit contains changes in users/ and non-users/, making this commit unrevertable by anyone but you. This adds friction to incident resolution, so we encourage you to split the users/ changes into a separate diff.
  [255]
