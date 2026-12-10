# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

  $ BYTE_LIMIT=10
  $ LARGE_CONTENT=1234567890123456789

#include "lib-hook-repo.t"

  $ cat > limit_commit_size.json <<EOF
  > {
  >   "commit_size_limit": $BYTE_LIMIT,
  >   "ignore_path_regexes": ["binaries/bin-.*.tgz", ".graphql$"],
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

Files under ignored paths do not count towards the limit.
  $ sl up -q "min(all())"
  $ mkdir -p binaries
  $ echo $LARGE_CONTENT > binaries/bin-0.tgz
  $ mkdir interfaces
  $ echo $LARGE_CONTENT > interfaces/1.graphql
  $ sl commit -Aqm msg
  $ sl push -r . --to main
  pushing rev a6ed0da68659 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 2 files for upload
  edenapi: uploaded 2 files
  edenapi: queue 3 trees for upload
  edenapi: uploaded 3 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, a6ed0da68659] (1 commit) to remote bookmark main
  2 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to a197e5755453

  $ sl up -q "min(all())"
  $ echo $LARGE_CONTENT > bin-1.tgz
  $ sl commit -Aqm msg
  $ sl push -r . --to main
  pushing rev 326b3bee7ea9 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 326b3bee7ea9] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    limit_commit_size for 7d61582efa8fa16aeedadb60aaf2ed9524625717c64466937df953b895950beb: Too large: 20 > 10.
  [255]
