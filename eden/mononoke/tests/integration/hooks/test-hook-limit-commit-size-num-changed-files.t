# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

#include "lib-hook-repo.t"

  $ cat > limit_commit_size.json <<EOF
  > {
  >   "changed_files_limit": 5,
  >   "too_many_files_message": "Too many files: \${count} > \${limit}.",
  >   "too_large_message": "Too large: \${size} > \${limit}."
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"limit_commit_size": {"options_json": '"$(jq tojson limit_commit_size.json)"'}}' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"limit_commit_size": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

A commit that changes one file is accepted.
  $ sl up -q "min(all())"
  $ echo file > file
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev 2102434fc586 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 2102434fc586] (1 commit) to remote bookmark main
  2 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 34ceef74fa18


A commit that changes more files than the limit is rejected.
  $ for x in $(seq 6); do echo $x > $x; done
  $ sl ci -Aqm 2
  $ sl push -r . --to main
  pushing rev 8c02b0fa1e78 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 6 files for upload
  edenapi: uploaded 6 files
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (34ceef74fa18, 8c02b0fa1e78] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    limit_commit_size for 90531a9a0e12c4635ed3a86e384181a59e5cbfecbac14bfa2cc462409bc61dc8: Too many files: 6 > 5.
  [255]
