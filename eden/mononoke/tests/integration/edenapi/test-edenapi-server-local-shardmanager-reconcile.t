# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

# A deep-sharded repo's spec is followed only while the repo is assigned here:
# the config store reads it and reconcile rebuilds the repo when it changes. The
# repo is never built before it is assigned or after it is dropped.

  $ . "${TEST_FIXTURES}/library.sh"

  $ setup_common_config
  $ setup_configerator_configs
  $ REPOID=1 DEEP_SHARDED_SERVICES="EDEN_API" setup_mononoke_repo_config "sharded_repo"
  $ quiet testtool_drawdag -R sharded_repo <<EOF
  > A
  > # bookmark: A master_bookmark
  > EOF

  $ capabilities() {
  >   sslcurlas client0 -s -o /dev/null -w 'HTTP %{http_code}\n' "https://localhost:$MONONOKE_SOCKET/edenapi/$1/capabilities"
  > }
  $ change_specs() {
  >   for repo in "$@"; do
  >     config="$TESTTMP/mononoke-config/repos/$repo/server.toml"
  >     sed -i '/^phabricator_callsign=/d' "$config"
  >     sed -i "1i phabricator_callsign=\"$RANDOM\"" "$config"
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
  $ set_local_shards "$SHARDS"
  $ echo 0 > "$TESTTMP/mark"
  $ start_and_wait_for_mononoke_server --local-shardmanager-path "$SHARDS"
  $ wait_for_local_shards "$SHARDS"
  $ wait_since_mark "reconcile:"

While the deep-sharded repo isn't assigned, its spec isn't read and a change
to it builds nothing. A change to the shallow repo's spec shows when the pass
has run:
  $ mark
  $ change_specs sharded_repo repo
  $ wait_since_mark "rebuilt=1"
  $ since_mark "Updated path"
  [INFO] Updated path scm/mononoke/repos/test/repo
  $ since_mark "reconcile:"
  [INFO] reconcile: built=0 rebuilt=1 unchanged=0 dropped=0 failed=0 deferred=0
  $ capabilities sharded_repo
  HTTP 503

Once it is assigned, a change to its spec rebuilds it:
  $ set_local_shards "$SHARDS" sharded_repo
  $ wait_for_local_shards "$SHARDS"
  $ capabilities sharded_repo
  HTTP 200
  $ mark
  $ change_specs sharded_repo
  $ wait_since_mark "rebuilt=1"
  $ since_mark "Updated path"
  [INFO] Updated path scm/mononoke/repos/test/sharded_repo
  $ since_mark "rebuilt=1"
  [INFO] reconcile: built=0 rebuilt=1 unchanged=0 dropped=0 failed=0 deferred=0

Dropping it ends its subscription, so a later change to its spec isn't read
and builds nothing:
  $ set_local_shards "$SHARDS"
  $ wait_for_local_shards "$SHARDS"
  $ capabilities sharded_repo
  HTTP 503
  $ mark
  $ change_specs sharded_repo repo
  $ wait_since_mark "rebuilt=1"
  $ since_mark "Updated path"
  [INFO] Updated path scm/mononoke/repos/test/repo
  $ since_mark "reconcile:"
  [INFO] reconcile: built=0 rebuilt=1 unchanged=0 dropped=0 failed=0 deferred=0
  $ capabilities sharded_repo
  HTTP 503
