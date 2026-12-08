# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

Override subtree key to enable non-test subtree extra
  $ setconfig subtree.use-prod-subtree-key=True
  $ setconfig subtree.min-path-depth=1
  $ enable amend
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode config set -R repo repo_config.pushrebase.rewritedates=false
  set repo_config.pushrebase.rewritedates in the RepoSpec for repo

  $ testtool_drawdag -R repo --derive-all --no-default-files << EOF
  > A-B-C
  > # modify: A foo/file1 "aaa\n"
  > # modify: A foo/file3 "xxx\n"
  > # copy: B foo/file2 "bbb\n" A foo/file1
  > # delete: B foo/file1
  > # modify: C foo/file2 "ccc\n"
  > # bookmark: C main
  > EOF
  A=bad79679db57d8ca7bdcb80d082d1508f33ca2989652922e2e01b55fb3c27f6a
  B=170dbba760afb7ec239d859e2412a827dd7229cdbdfcd549b7138b2451afad37
  C=e611f471e1f2bd488fee752800983cdbfd38d50247e5d81222e0d620fd2a6120

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ sl clone -q mono:repo repo
  $ cd repo

  $ sl subtree copy -r .^ --from-path foo --to-path bar
  copying foo to bar
  $ ls bar
  file2
  file3
  $ cat bar/file2
  bbb

  $ sl push -r . --to main
  pushing rev d2dacebb0b05 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (3527857ec5dd, d2dacebb0b05] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to d2dacebb0b05

  $ sl subtree copy -r . --from-path foo --to-path baz
  copying foo to baz
  $ echo yyy >> baz/file3
  $ sl amend
  $ ls baz
  file2
  file3
  $ sl push -r . --to main
  pushing rev a3c72378540f to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 2 files for upload
  edenapi: uploaded 2 files
  edenapi: queue 2 trees for upload
  edenapi: uploaded 2 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (d2dacebb0b05, a3c72378540f] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to a3c72378540f
  $ ls
  bar
  baz
  foo
