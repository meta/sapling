# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode create-repo lfs_repo --hg
  created repo lfs_repo (id 2)
  $ monolode config set -R lfs_repo repo_config.lfs.threshold=1000
  set repo_config.lfs.threshold in RepoSpec for lfs_repo; running servers pick this up via config reconcile, no restart needed

Setup testing repos for mononoke:
  $ for repo in repo lfs_repo; do
  >   testtool_drawdag -R "$repo" <<'DRAW_EOF'
  > A-B-C
  > # bookmark: C master_bookmark
  > DRAW_EOF
  > done
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658
  C=e32a1e342cdb1e38e88466b4c1a01ae9f410024017aa21dc0a1c5da6b3963bf2
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658
  C=e32a1e342cdb1e38e88466b4c1a01ae9f410024017aa21dc0a1c5da6b3963bf2

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ SLAPI_PORT="$(monolode port slapi)"
  $ sslcurlas client0 -s "https://localhost:$SLAPI_PORT/edenapi/repo/capabilities"
  ["sapling-common","commit-graph-segments","commit-cloud"] (no-eol)

A repo whose config sets an LFS threshold also reports lfs:
  $ sslcurlas client0 -s "https://localhost:$SLAPI_PORT/edenapi/lfs_repo/capabilities"
  ["sapling-common","commit-graph-segments","commit-cloud","lfs"] (no-eol)

  $ sslcurlas client0 -s "https://localhost:$SLAPI_PORT/slapigit/repo/capabilities"
  [] (no-eol)
  $ sslcurlas client0 -s "https://localhost:$SLAPI_PORT/slapigit/lfs_repo/capabilities"
  [] (no-eol)
