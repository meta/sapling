# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

# A server that runs from a deployment takes each repo's deep sharding from the
# repo's loading profile, for its own service. A repo that only another service
# deep-shards is built here, even when it is added while the server runs; one
# this service deep-shards waits until it is assigned.

  $ . "${TEST_FIXTURES}/library.sh"

  $ setup_common_config
  $ setup_configerator_configs
  $ REPOID=1 DEEP_SHARDED_FOR="SCS_SERVER" setup_mononoke_repo_config "scs_only"

  $ capabilities() {
  >   sslcurlas client0 -s -o /dev/null -w 'HTTP %{http_code}\n' "https://localhost:$MONONOKE_SOCKET/edenapi/$1/capabilities"
  > }
  $ wait_for() {
  >   for _ in $(seq 1 60); do
  >     [ "$(capabilities "$1")" = "HTTP $2" ] && return
  >     sleep 1
  >   done
  >   echo "timed out waiting for $1 to answer $2"
  > }

  $ SHARDS="$TESTTMP/shards"
  $ set_local_shards "$SHARDS"
  $ MONONOKE_DEPLOYMENT=test start_and_wait_for_mononoke_server --local-shardmanager-path "$SHARDS"
  $ wait_for_local_shards "$SHARDS"

The repo's profile names only the SCS server, so this server builds it at
startup:
  $ jq -c '. as $d | .repos[] | select(.repo_name == "scs_only") | $d.loading_profiles[.loading_profile] | {deep_sharded, lazy_loading}' "$LOCAL_CONFIGERATOR_PATH/scm/mononoke/deployments/test"
  {"deep_sharded":[3],"lazy_loading":[]}
  $ capabilities scs_only
  HTTP 200

A repo added while the server runs, deep-sharded only for the SCS server, is
built without a restart:
  $ REPOID=2 DEEP_SHARDED_FOR="SCS_SERVER" setup_mononoke_repo_config "added"
  $ render_mononoke_config
  $ force_update_configerator
  $ wait_for added 200

One deep-sharded for this server waits for ShardManager:
  $ REPOID=3 DEEP_SHARDED_FOR="SLAPI_SERVER SCS_SERVER" setup_mononoke_repo_config "sharded"
  $ render_mononoke_config
  $ force_update_configerator
  $ wait_for sharded 503
  $ set_local_shards "$SHARDS" sharded
  $ wait_for_local_shards "$SHARDS"
  $ capabilities sharded
  HTTP 200
