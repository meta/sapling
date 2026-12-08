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
  $ testtool_drawdag -R repo << EOF
  > A
  > # bookmark: A main
  > # modify: A base "base"
  > EOF
  A=46ac7d290bd2d2bcb9329136bb980807c3253fe7fd18ef8db501e4ea909e4f59
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

Clone the repo
  $ sl clone -q mono:repo client
  $ cd client

Create a commit with mutation extras
  $ sl up -q "min(all())"
  $ echo 1 > 1 && sl add 1 && sl commit -m 1
  $ echo 1a > 1 && sl amend -m 1a --config mutation.record=true
  $ sl debugmutation
   *  700ced5d29aefe3930c87087f1b54ad4e1dc2e75 amend by test at 1970-01-01T00:00:00 from:
      a16777904428595a82e6b4cc8aeab9f03e39fe3b
  

Pushrebase it directly onto main: it is rewritten without the mutation extras
  $ sl push -r . --to main --config push.skip-cleanup-commits=true
  pushing rev 700ced5d29ae to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (f1b8d92077ea, 700ced5d29ae] (1 commit) to remote bookmark main
  updated remote bookmark main to a4b963b04373

  $ tglog
  @  700ced5d29ae '1a'
  │
  │ o  a4b963b04373 '1a'
  ├─╯
  o  f1b8d92077ea 'A'
  

  $ sl debugmutation -r main
   *  a4b963b04373159e73986a6d89449e8f24576afc
  

Create another commit with mutation extras on the base commit
  $ sl up 'min(all())'
  0 files updated, 0 files merged, 1 files removed, 0 files unresolved
  $ echo 2 > 2 && sl add 2 && sl commit -m 2
  $ echo 2a > 2 && sl amend -m 2a --config mutation.record=true
  $ sl debugmutation
   *  a0cd0d36df7f298998f3ab38e26d317283287587 amend by test at 1970-01-01T00:00:00 from:
      0f83d58b0e77f97d18ba8c8932f89fa50aa453f3
  

Pushrebase it onto main: it is rebased and rewritten without the mutation extras
  $ sl push -r . --to main --config push.skip-cleanup-commits=true
  pushing rev a0cd0d36df7f to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (f1b8d92077ea, a0cd0d36df7f] (1 commit) to remote bookmark main
  updated remote bookmark main to 8215b47f1213

  $ tglog
  @  a0cd0d36df7f '2a'
  │
  │ o  700ced5d29ae '1a'
  ├─╯
  │ o  8215b47f1213 '2a'
  │ │
  │ o  a4b963b04373 '1a'
  ├─╯
  o  f1b8d92077ea 'A'
  

  $ sl debugmutation -r main
   *  8215b47f1213d1021665e85feaeeb4efc3d8fb0c
  
