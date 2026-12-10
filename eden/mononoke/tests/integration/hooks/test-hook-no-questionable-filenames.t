# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

#include "lib-hook-repo.t"

  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"no_questionable_filenames": {"bypasses": [{"pushvar": "ALLOW_CRAZY_FILENAMES=true"}]}}' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"no_questionable_filenames": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

Attempt to add a filename with spaces in it
  $ sl up -q "min(all())"
  $ mkdir -p "test"
  $ echo "bad" > "test/foo bar"
  $ sl ci -Aqm success
  $ sl push -r . --to main
  pushing rev 6e530c466555 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 6e530c466555] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_questionable_filenames for fd8928e3630a092bee770ceac4fe6163de932945c3ca2ed0580a8434e8db7eb1: ABORT: Illegal filename: test/foo bar. The file name cannot include spaces, apostrophes or start with hyphens.
  [255]

Attempt to add a filename with braces in it
  $ sl up -q "min(all())"
  $ mkdir -p "test"
  $ echo "bad" > "test/{foobar}"
  $ sl ci -Aqm success
  $ sl push -r . --to main
  pushing rev 089829221aab to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 089829221aab] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_questionable_filenames for 617d71b2f45d6e27a81d9676a9f0e8298527eaf7957dcf05236b9a5b1b4264e1: ABORT: Illegal filename: "test/{foobar}". The file name cannot include brace(s).
  [255]

Attempt to add a filename with a hyphen at the start
  $ sl up -q "min(all())"
  $ echo "good" > -testfile
  $ sl ci -Aqm good
  $ sl push -r . --to main
  pushing rev 63e8cc599c6f to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, 63e8cc599c6f] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_questionable_filenames for 8758c88771bf66e3e9923ac9138b1aac33cfbd8fd19da98b33b85f3eb20e28ea: ABORT: Illegal filename: -testfile. The file name cannot include spaces, apostrophes or start with hyphens.
  [255]

Attempt to add a filename with an apostrophe in it
  $ sl up -q "min(all())"
  $ echo "bad" > "test'file"
  $ sl ci -Aqm failure
  $ sl push -r . --to main
  pushing rev c82854fd39eb to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (623cdcdd7586, c82854fd39eb] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    no_questionable_filenames for 63e715174995e33c2d352d93d12f1bfe791f6967dbd468ccc16742551ec7a4cd: ABORT: Illegal filename: test'file. The file name cannot include spaces, apostrophes or start with hyphens.
  [255]
