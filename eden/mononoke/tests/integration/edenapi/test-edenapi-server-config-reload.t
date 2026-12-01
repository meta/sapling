# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

# A running server reloads config repo by repo: an edit to a repo's spec
# reaches that repo and rebuilds only it, a change that leaves every repo's
# config as it was rebuilds nothing, and a broken spec leaves its repo serving
# the last config that worked.

  $ . "${TEST_FIXTURES}/library.sh"

  $ setup_common_config
  $ setup_configerator_configs
  $ REPOID=1 setup_mononoke_repo_config "other_repo"

An ACL that lets no one read, for later:
  $ jq '.repos.closed = {"actions": {"read": [], "write": []}}' "$ACL_FILE" > "$TESTTMP/closed_acls.json"
  $ mv "$TESTTMP/closed_acls.json" "$ACL_FILE"

  $ capabilities() {
  >   sslcurlas client0 -s -o /dev/null -w 'HTTP %{http_code}\n' "https://localhost:$MONONOKE_SOCKET/edenapi/$1/capabilities"
  > }
  $ set_callsign() {
  >   config="$TESTTMP/mononoke-config/repos/$1/server.toml"
  >   sed -i '/^phabricator_callsign=/d' "$config"
  >   sed -i "1i phabricator_callsign=\"$2\"" "$config"
  >   render_mononoke_config
  >   force_update_configerator
  > }
  $ mark() {
  >   wc -l < "$TESTTMP/mononoke.out" > "$TESTTMP/mark"
  > }
  $ since_mark() {
  >   tail -n "+$(( $(cat "$TESTTMP/mark") + 1 ))" "$TESTTMP/mononoke.out" | grep "$1"
  > }
  $ wait_since_mark() {
  >   for _ in $(seq 1 60); do since_mark "$1" > /dev/null && return; sleep 1; done
  >   echo "timed out waiting for $1"
  > }

  $ echo 0 > "$TESTTMP/mark"
  $ start_and_wait_for_mononoke_server
  $ wait_since_mark "reconcile:"

Each repo sees edits to its own spec, and only that repo is rebuilt:
  $ mark
  $ set_callsign other_repo ONE
  $ wait_since_mark "rebuilt=1"
  $ since_mark "Updated path"
  [INFO] Updated path scm/mononoke/repos/test/other_repo
  $ since_mark "reconcile:"
  [INFO] reconcile: built=0 rebuilt=1 unchanged=0 dropped=0 failed=0 deferred=0
  $ mark
  $ set_callsign repo TWO
  $ wait_since_mark "rebuilt=1"
  $ since_mark "Updated path"
  [INFO] Updated path scm/mononoke/repos/test/repo
  $ since_mark "reconcile:"
  [INFO] reconcile: built=0 rebuilt=1 unchanged=0 dropped=0 failed=0 deferred=0

A storage config that no repo uses changes no repo's config, and a spec saved
again with the same content changes nothing, so neither rebuilds a repo. The
edit after them shows when the passes have run: it is the only rebuild.
  $ mark
  $ (cd "$TESTTMP/mononoke-config" && setup_mononoke_storage_config blob_files unused)
  $ render_mononoke_config
  $ force_update_configerator
  $ touch "$LOCAL_CONFIGERATOR_PATH/scm/mononoke/repos/test/repo"
  $ force_update_configerator
  $ set_callsign other_repo THREE
  $ wait_since_mark "rebuilt=1"
  $ since_mark "reconcile:"
  [INFO] reconcile: built=0 rebuilt=1 unchanged=0 dropped=0 failed=0 deferred=0

A spec that is not valid JSON is not applied, and its repo keeps serving:
  $ mark
  $ echo "{" > "$LOCAL_CONFIGERATOR_PATH/scm/mononoke/repos/test/repo"
  $ force_update_configerator
  $ set_callsign other_repo FOUR
  $ wait_since_mark "rebuilt=1"
  $ since_mark "reconcile:"
  [INFO] reconcile: built=0 rebuilt=1 unchanged=0 dropped=0 failed=0 deferred=0
  $ capabilities repo
  HTTP 200

A spec whose config does not resolve is not applied either. The pass the edit
to the other repo starts fails to rebuild the repo, which keeps the config it
has:
  $ SERVER_TOML="$TESTTMP/mononoke-config/repos/repo/server.toml"
  $ cp "$SERVER_TOML" "$TESTTMP/server.toml.orig"
  $ mark
  $ sed -i 's/^storage_config = .*/storage_config = "missing"/' "$SERVER_TOML"
  $ render_mononoke_config
  $ force_update_configerator
  $ set_callsign other_repo FIVE
  $ wait_since_mark "rebuilt=1"
  $ since_mark "reconcile:"
  [INFO] reconcile: built=0 rebuilt=1 unchanged=0 dropped=0 failed=1 deferred=0
  $ capabilities repo
  HTTP 200

Restored, the spec matches the config the repo still serves, so it is not
rebuilt:
  $ mark
  $ mv "$TESTTMP/server.toml.orig" "$SERVER_TOML"
  $ render_mononoke_config
  $ force_update_configerator
  $ set_callsign other_repo SIX
  $ wait_since_mark "rebuilt=1"
  $ since_mark "reconcile:"
  [INFO] reconcile: built=0 rebuilt=1 unchanged=0 dropped=0 failed=0 deferred=0
  $ capabilities repo
  HTTP 200

A change to the common config that no repo keeps rebuilds nothing; the edit
after it shows when the passes have run:
  $ COMMON="$TESTTMP/mononoke-config/common/common.toml"
  $ mark
  $ sed -i '1i loadlimiter_category="test"' "$COMMON"
  $ render_mononoke_config
  $ force_update_configerator
  $ set_callsign other_repo SEVEN
  $ wait_since_mark "rebuilt=1"
  $ since_mark "reconcile:"
  [INFO] reconcile: built=0 rebuilt=1 unchanged=0 dropped=0 failed=0 deferred=0

A repo keeps the global allowlist it was built with, so a change to it rebuilds
every repo. With its ACL closed, the client can't read the repo until the
allowlist names it:
  $ mark
  $ sed -i 's/^hipster_acl=.*/hipster_acl="closed"/' "$TESTTMP/mononoke-config/repo_definitions/repo/server.toml"
  $ render_mononoke_config
  $ force_update_configerator
  $ wait_since_mark "rebuilt=1"
  $ capabilities repo
  HTTP 403
  $ mark
  $ cat >> "$COMMON" <<CONF
  > [[global_allowlist]]
  > identity_type = "$CLIENT0_ID_TYPE"
  > identity_data = "$CLIENT0_ID_DATA"
  > CONF
  $ render_mononoke_config
  $ force_update_configerator
  $ wait_since_mark "rebuilt=2"
  $ since_mark "reconcile:"
  [INFO] reconcile: built=0 rebuilt=2 unchanged=0 dropped=0 failed=0 deferred=0
  $ capabilities repo
  HTTP 200
