# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

# A repo whose spec disables it is not listed, so a request for it answers 404,
# and it is not built: not at startup, nor when ShardManager assigns it.
# Disabling a loaded repo drops it, unless the manifest marks it deep-sharded:
# ShardManager drops a disabled repo it assigned, and a repo deep-sharded only
# for another service is served here like any other and kept. Each recovers
# when it is enabled again.

  $ . "${TEST_FIXTURES}/library.sh"

  $ setup_common_config
  $ setup_configerator_configs
  $ REPOID=1 ENABLED=false setup_mononoke_repo_config "disabled_repo"
  $ REPOID=2 DEEP_SHARDED_SERVICES="EDEN_API" setup_mononoke_repo_config "sharded_repo"
  $ REPOID=3 setup_mononoke_repo_config "shallow_repo"
  $ REPOID=4 DEEP_SHARDED_SERVICES="SOURCE_CONTROL_SERVICE" setup_mononoke_repo_config "elsewhere_repo"
  $ for repo in sharded_repo shallow_repo elsewhere_repo; do
  >   quiet testtool_drawdag -R "$repo" <<EOF
  > A
  > # bookmark: A master_bookmark
  > EOF
  > done

  $ capabilities() {
  >   sslcurlas client0 -s -o /dev/null -w 'HTTP %{http_code}\n' "https://localhost:$MONONOKE_SOCKET/edenapi/$1/capabilities"
  > }
  $ set_enabled() {
  >   value="$1"; shift
  >   for repo in "$@"; do
  >     sed -i "s/^enabled=.*/enabled=$value/" "$TESTTMP/mononoke-config/repo_definitions/$repo/server.toml"
  >   done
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

  $ SHARDS="$TESTTMP/shards"
  $ set_local_shards "$SHARDS" sharded_repo
  $ start_and_wait_for_mononoke_server --local-shardmanager-path "$SHARDS"
  $ wait_for_local_shards "$SHARDS"
  $ for repo in disabled_repo sharded_repo shallow_repo elsewhere_repo; do echo "$repo $(capabilities $repo)"; done
  disabled_repo HTTP 404
  sharded_repo HTTP 200
  shallow_repo HTTP 200
  elsewhere_repo HTTP 200

Disabling the repos drops only the shallow one: the others are deep-sharded in
the manifest, one for another service and one assigned here, so they are kept:
  $ mark
  $ set_enabled false shallow_repo elsewhere_repo sharded_repo
  $ wait_since_mark "dropped=1"
  $ since_mark "reconcile:"
  [INFO] reconcile: built=0 rebuilt=0 unchanged=* dropped=1 failed=0 deferred=0 (glob)
  $ for repo in shallow_repo elsewhere_repo sharded_repo; do echo "$repo $(capabilities $repo)"; done
  shallow_repo HTTP 404
  elsewhere_repo HTTP 200
  sharded_repo HTTP 200

ShardManager dropping the disabled repo unloads it, and assigning it again while
it is disabled does not build it:
  $ set_local_shards "$SHARDS"
  $ wait_for_local_shards "$SHARDS"
  $ capabilities sharded_repo
  HTTP 404
  $ set_local_shards "$SHARDS" sharded_repo
  $ wait_for_local_shard_error "$SHARDS" sharded_repo
  $ grep -o "Repo sharded_repo is disabled" "$SHARDS.errors"
  Repo sharded_repo is disabled
  $ capabilities sharded_repo
  HTTP 404

Enabled again, each is served: the shallow repo is built, and the assigned one
is built when ShardManager retries:
  $ mark
  $ set_enabled true shallow_repo elsewhere_repo sharded_repo
  $ wait_since_mark "built=1"
  $ since_mark "reconcile:"
  [INFO] reconcile: built=1 rebuilt=0 unchanged=* dropped=0 failed=0 deferred=0 (glob)
  $ set_local_shards "$SHARDS" sharded_repo
  $ wait_for_local_shards "$SHARDS"
  $ for repo in shallow_repo elsewhere_repo sharded_repo; do echo "$repo $(capabilities $repo)"; done
  shallow_repo HTTP 200
  elsewhere_repo HTTP 200
  sharded_repo HTTP 200
