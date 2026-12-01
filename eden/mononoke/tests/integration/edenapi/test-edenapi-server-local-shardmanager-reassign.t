# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

# A deep-sharded repo that is dropped and later assigned again is built from
# its spec as it is then, with the edits made while it was dropped.

  $ . "${TEST_FIXTURES}/library.sh"

  $ setup_common_config
  $ setup_configerator_configs
  $ REPOID=1 DEEP_SHARDED_SERVICES="EDEN_API" setup_mononoke_repo_config "sharded_repo"
  $ quiet testtool_drawdag -R sharded_repo <<EOF
  > A
  > # bookmark: A master_bookmark
  > EOF
  $ merge_just_knobs <<EOF
  > {"bools": {"scm/mononoke:use_config_reconcile": true}}
  > EOF

An ACL that lets no one read:
  $ jq '.repos.closed = {"actions": {"read": [], "write": []}}' "$ACL_FILE" > "$TESTTMP/closed_acls.json"
  $ mv "$TESTTMP/closed_acls.json" "$ACL_FILE"

  $ capabilities() {
  >   sslcurlas client0 -s -o /dev/null -w 'HTTP %{http_code}\n' "https://localhost:$MONONOKE_SOCKET/edenapi/$1/capabilities"
  > }

  $ SHARDS="$TESTTMP/shards"
  $ set_local_shards "$SHARDS" sharded_repo
  $ start_and_wait_for_mononoke_server --local-shardmanager-path "$SHARDS"
  $ wait_for_local_shards "$SHARDS"
  $ capabilities sharded_repo
  HTTP 200

Drop it, then close its ACL while it is dropped:
  $ set_local_shards "$SHARDS"
  $ wait_for_local_shards "$SHARDS"
  $ capabilities sharded_repo
  HTTP 503
  $ sed -i 's/^hipster_acl=.*/hipster_acl="closed"/' "$TESTTMP/mononoke-config/repo_definitions/sharded_repo/server.toml"
  $ render_mononoke_config
  $ force_update_configerator

Assigned again, it has the closed ACL:
  $ set_local_shards "$SHARDS" sharded_repo
  $ wait_for_local_shards "$SHARDS"
  $ capabilities sharded_repo
  HTTP 403
