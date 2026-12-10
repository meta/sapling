# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

#include "lib-hook-repo.t"

The hook runs without any config. Register it on bookmarks matching a regex.
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"always_fail_changeset": {}}' \
  >   'repo_config.bookmark_rules={"locked": {
  >     "includes": [{"name": "master"}, {"regex": "release_v[0-9]+"}],
  >     "hooks": {"always_fail_changeset": true}
  >   }}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

  $ sl up tip
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved

A push to a bookmark that does not match the regex succeeds.
  $ echo 1 > 1 && sl add 1 && sl ci -m 1
  $ sl push -r . --to random --create
  pushing rev 562a1c4bd38b to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark random
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  creating remote bookmark random

Pushes to bookmarks that match it fail.
  $ sl up -q "min(all())"
  $ echo 2 > 2 && sl add 2 && sl ci -m 2
  $ sl push -r . --to master --create
  pushing rev 2c1326a02a32 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark master
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  creating remote bookmark master
  abort: failed to create remote bookmark:
    remote server error: hooks failed:
    always_fail_changeset for *: This hook always fails (glob)
  [255]
  $ echo another > another && sl add another && sl ci -m another
  $ sl push -r . --to release_v1 --create
  pushing rev a59f7ad42784 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark release_v1
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  creating remote bookmark release_v1
  abort: failed to create remote bookmark:
    remote server error: hooks failed:
    always_fail_changeset for *: This hook always fails (glob)
    always_fail_changeset for *: This hook always fails (glob)
  [255]

Add a custom rejection message; `--wait` returns once the server has loaded it.
  $ cat > always_fail_changeset.json <<EOF
  > {
  >   "message": "This bookmark is locked and does not accept pushes"
  > }
  > EOF
  $ monolode config set -R repo 'repo_config.hook_definitions.always_fail_changeset.options_json='"$(jq tojson always_fail_changeset.json)" --wait
  set repo_config.hook_definitions.always_fail_changeset.options_json in the RepoSpec for repo
  slapi: reloaded config
  $ sl push -r . --to master --create
  pushing rev a59f7ad42784 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark master
  creating remote bookmark master
  abort: failed to create remote bookmark:
    remote server error: hooks failed:
    always_fail_changeset for *: This bookmark is locked and does not accept pushes (glob)
    always_fail_changeset for *: This bookmark is locked and does not accept pushes (glob)
  [255]
