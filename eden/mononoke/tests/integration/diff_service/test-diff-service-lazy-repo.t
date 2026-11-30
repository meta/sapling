# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

A repo that ShardManager assigns to the diff service and whose config makes it
lazy there is registered unbuilt, and its first request builds it.

  $ . "${TEST_FIXTURES}/library.sh"

  $ prepend_repo_config() {
  >   local config="repos/$1/server.toml"
  >   shift
  >   { printf '%s\n' "$@"; cat "$config"; } > "$config.new" && mv "$config.new" "$config"
  > }

Two repos that the diff service loads only where they are assigned, one of them
lazy for it:
  $ setup_common_config
  $ REPOID=1 DEEP_SHARDED_SERVICES="DIFF_SERVICE" setup_mononoke_repo_config eager_repo
  $ REPOID=2 DEEP_SHARDED_SERVICES="DIFF_SERVICE" setup_mononoke_repo_config lazy_repo
  $ prepend_repo_config lazy_repo 'lazy_loading_config = { sharded = { "18" = true } }'
  $ quiet testtool_drawdag -R eager_repo <<'EOF'
  > A-B
  > # modify: A "file" "a\n"
  > # modify: B "file" "b\n"
  > EOF
  $ quiet testtool_drawdag -R lazy_repo <<'EOF'
  > A-B
  > # modify: A "file" "a\n"
  > # modify: B "file" "b\n"
  > EOF

  $ diff_file() {
  >   diff_service_client metadata-diff --repo-name "$1" --base-changeset-id "$A" --base-path file --other-changeset-id "$B" --other-path file > /dev/null
  > }

Assign both and diff a file in each:
  $ SHARDS="$TESTTMP/shards"
  $ set_local_shards "$SHARDS" eager_repo lazy_repo
  $ start_and_wait_for_diff_service --local-shardmanager-path "$SHARDS"
  $ wait_for_local_shards "$SHARDS"
  $ diff_file eager_repo
  $ diff_file lazy_repo

FIXME: the diff service builds every repo when it is assigned, so the lazy
repo's first request finds it built:
  $ grep -o "Built repo on first request: [a-z_]*" "$TESTTMP/diff_service.out"
  [1]
