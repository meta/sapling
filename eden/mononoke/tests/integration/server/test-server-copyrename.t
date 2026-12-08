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
  $ monolode config set -R repo repo_config.pushrebase.rewritedates=false
  set repo_config.pushrebase.rewritedates in the RepoSpec for repo
  $ testtool_drawdag -R repo --no-default-files <<EOF
  > A
  > # modify: A "a" "a\n"
  > # modify: A "b" "b\n"
  > # bookmark: A main
  > EOF
  A=e93503fcfd7e17a6b75dac01b921dbf2bc9648c86e110bbcf3fd99dd62cc44ad
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

Set up repo-push and repo-pull
  $ sl clone -q mono:repo repo-push
  $ sl clone -q mono:repo repo-pull

Push a commit that copies one file and moves another
  $ cd $TESTTMP/repo-push
  $ sl up main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  $ sl cp a a_copy
  $ sl mv b b_move
  $ sl addremove && sl ci -q -mb
  $ sl push --to main
  pushing rev 0c8370c70e36 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 2 files for upload
  edenapi: uploaded 2 files
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (f1acf6b30a86, 0c8370c70e36] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 0c8370c70e36

Pull it
  $ cd $TESTTMP/repo-pull
  $ sl up main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  $ sl log -T '{node}\n'
  f1acf6b30a86b0bba3dbc806d29c910a4e7c245b
  $ sl pull
  pulling from mono:repo
  imported commit graph for 1 commit (1 segment)
  $ sl log -T '{node}\n'
  0c8370c70e3622b7ddf1c0130615586b65e09bc3
  f1acf6b30a86b0bba3dbc806d29c910a4e7c245b

Push a commit that modifies the copied and moved files
  $ cd $TESTTMP/repo-push
  $ echo "aa" >> a_copy
  $ echo "bb" >> b_move
  $ sl addremove && sl ci -q -mc
  $ sl push --to main
  pushing rev c0e2c2487ea1 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 2 files for upload
  edenapi: uploaded 2 files
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (0c8370c70e36, c0e2c2487ea1] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to c0e2c2487ea1

Pull it
  $ cd $TESTTMP/repo-pull
  $ sl log -T '{node}\n'
  0c8370c70e3622b7ddf1c0130615586b65e09bc3
  f1acf6b30a86b0bba3dbc806d29c910a4e7c245b
  $ sl pull
  pulling from mono:repo
  imported commit graph for 1 commit (1 segment)
  $ sl log -T '{node}\n'
  c0e2c2487ea1495342b88fdd4a1a50557ee6c4ab
  0c8370c70e3622b7ddf1c0130615586b65e09bc3
  f1acf6b30a86b0bba3dbc806d29c910a4e7c245b
  $ sl up main
  2 files updated, 0 files merged, 1 files removed, 0 files unresolved
  $ cat a_copy
  a
  aa
  $ cat b_move
  b
  bb
