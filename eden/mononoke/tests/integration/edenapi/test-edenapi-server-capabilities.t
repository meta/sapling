# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"

Set up local hgrc and Mononoke config.
  $ setup_common_config
  $ setup_configerator_configs
  $ REPOID=1 LFS_THRESHOLD=1000 setup_mononoke_repo_config "lfs_repo"

Setup testing repos for mononoke:
  $ for repo in repo lfs_repo; do
  >   quiet testtool_drawdag -R "$repo" <<EOF
  > C
  > |
  > B
  > |
  > A
  > # bookmark: C master_bookmark
  > EOF
  > done

  $ start_and_wait_for_mononoke_server
  $ sslcurlas client0 -s "https://localhost:$MONONOKE_SOCKET/edenapi/repo/capabilities"
  ["sapling-common","commit-graph-segments","commit-cloud"] (no-eol)

A repo whose config sets an LFS threshold also reports lfs:
  $ sslcurlas client0 -s "https://localhost:$MONONOKE_SOCKET/edenapi/lfs_repo/capabilities"
  ["sapling-common","commit-graph-segments","commit-cloud","lfs"] (no-eol)

  $ sslcurlas client0 -s "https://localhost:$MONONOKE_SOCKET/slapigit/repo/capabilities"
  [] (no-eol)
  $ sslcurlas client0 -s "https://localhost:$MONONOKE_SOCKET/slapigit/lfs_repo/capabilities"
  [] (no-eol)
