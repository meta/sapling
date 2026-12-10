# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

  $ export LC_ALL=en_US.UTF-8 LANG=en_US.UTF-8 LANGUAGE=en_US.UTF-8

#include "lib-hook-repo.t"

  $ cat > limit_path_length.json <<EOF
  > {
  >   "length_limit": 10
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"limit_path_length": {"options_json": '"$(jq tojson limit_path_length.json)"'}}' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"limit_path_length": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

  $ sl up tip
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved

A path within the limit is accepted.

  $ touch 123456789
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev f6dd4142eb31 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, f6dd4142eb31] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to f6dd4142eb31

A path over the limit is rejected,

  $ sl up -q "min(all())"
  $ touch 1234567890
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev 9318eba87175 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 9318eba87175] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    limit_path_length for abf07729712d5d9655fc681e6f93b3bfd54f566c2e6fca055cdeccf3d4fcd656: Path length for '1234567890' (10) exceeds length limit (>= 10)
  [255]

also when the length comes from multibyte UTF-8 characters.

  $ sl up -q "min(all())"
  $ touch 12345678€
  $ sl ci -Aqm 1
  $ sl push -r . --to main
  pushing rev a75c9951ef38 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, a75c9951ef38] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    limit_path_length for 73d4cfdeccb079b1105e04bb67695c81a6e8942a9308bd43d78e6755838218d4: Path length for '12345678€' (11) exceeds length limit (>= 10)
  [255]
