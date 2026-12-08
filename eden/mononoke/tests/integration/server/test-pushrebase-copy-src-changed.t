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
  $ testtool_drawdag -R repo --no-default-files <<EOF
  > A-B-C-D
  > # modify: A "A" "A\n"
  > # modify: B "B" "B\n"
  > # modify: C "C" "C\n"
  > # modify: D "A" "B\n"
  > # bookmark: D main
  > EOF
  A=f8e66e754c1ddb2ec3372b9614905e2bca804e5ef516750aa2ca83acbfa76942
  B=4b83a91fb7682abf7d84c83fb4711d0ee4a1b45d8c174f576cb46fb9cda42833
  C=dca943b3076fff2c3621c135106ffd6a3dd411a63a249e8d4e6b159a2b2ee829
  D=1bc7e0d047ac1a47d6f83ee794994ca900aae79ed55dd035f7bdfed7dde4fa3d
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

Clone the repo
  $ sl clone -q mono:repo repo2
  $ cd repo2

Copy A on top of C, where D changes A, and push it: the copy source changed
on the destination, so pushrebase reports a conflict
  $ sl up -q main~1
  $ sl cp A D
  $ sl ci -m 'make a copy'
  $ sl push -r . --to main
  pushing rev f2179094725c to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (8ce11a1536a9, f2179094725c] (1 commit) to remote bookmark main
  abort: Server error: Conflicts while pushrebasing: [PushrebaseConflict { left: MPath("A"), right: MPath("A") }]
  [255]
