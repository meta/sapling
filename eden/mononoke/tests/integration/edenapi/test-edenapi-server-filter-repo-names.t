# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

# A server given repos by name (--filter-repo-name) knows only those: the others
# are not in its manifest. It does not start if one of the names is not
# configured, or if ShardManager assigns its repos.

  $ . "${TEST_FIXTURES}/library.sh"
  $ setup_common_config
  $ setup_configerator_configs
  $ REPOID=1 setup_mononoke_repo_config "second_repo"
  $ REPOID=2 DEEP_SHARDED_SERVICES="EDEN_API" setup_mononoke_repo_config "unloaded_repo"

  $ capabilities() {
  >   sslcurlas client0 -s -o /dev/null -w 'HTTP %{http_code}\n' "https://localhost:$MONONOKE_SOCKET/edenapi/$1/capabilities"
  > }

A name that is not configured stops the server:
  $ mononoke --filter-repo-name repo,missing --filter-repo-name also_missing
  $ for _ in $(seq 1 60); do grep -q "not configured" "$TESTTMP/mononoke.out" && break; sleep 1; done
  $ grep -o "The repo filter names repos that are not configured: .*" "$TESTTMP/mononoke.out"
  The repo filter names repos that are not configured: also_missing, missing

A server that ShardManager assigns repos to refuses a repo filter:
  $ SHARDS="$TESTTMP/shards"
  $ set_local_shards "$SHARDS"
  $ mononoke --filter-repo-name repo --local-shardmanager-path "$SHARDS"
  $ for _ in $(seq 1 60); do grep -q "sharded job" "$TESTTMP/mononoke.out" && break; sleep 1; done
  $ grep -o "A repo filter can't be used on a sharded job.*" "$TESTTMP/mononoke.out"
  A repo filter can't be used on a sharded job: ShardManager decides its repos

Two repos by name. The repo neither names is unknown here:
  $ start_and_wait_for_mononoke_server --filter-repo-name repo --filter-repo-name second_repo
  $ capabilities repo
  HTTP 200
  $ capabilities second_repo
  HTTP 200
  $ capabilities unloaded_repo
  HTTP 404
