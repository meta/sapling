# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

Clients pull over HTTP, using the commit graph.
  $ setconfig pull.httphashprefix=1 pull.use-commit-graph=true clone.use-commit-graph=true

Set up a local deployment with one repo.
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode config set -R repo repo_config.pushrebase.rewritedates=false
  set repo_config.pushrebase.rewritedates in the RepoSpec for repo

Custom smartlog
  $ function smartlog {
  >  sl log -G -T "{node|short} {phase} '{desc|firstline}' {bookmarks} {remotenames}"
  > }

Initialize test repo.
  $ testtool_drawdag -R repo << EOF
  > base_commit
  > # bookmark: base_commit main
  > EOF
  base_commit=555161ff1f9b160e55d741c854581c8a537b6687b225c6257aeae5433110535b

Start up SaplingRemoteAPI server.
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

Clone 1 and 2
  $ sl clone -q mono:repo client1
  $ sl clone mono:repo client2 -q
  $ cd client1
  $ smartlog
  @  eb9c16dd0f62 public 'base_commit'  remote/main
  

  $ sl up remote/main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  $ echo a > a && sl commit -m "new commit" -A a
  $ sl push --to main
  pushing rev 8071ade9a0b0 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (eb9c16dd0f62, 8071ade9a0b0] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 8071ade9a0b0
  $ smartlog
  @  8071ade9a0b0 public 'new commit'  remote/main
  │
  o  eb9c16dd0f62 public 'base_commit'
  

Clone 3
  $ cd $TESTTMP
  $ sl clone -q mono:repo client3
  $ cd client3
  $ sl up remote/main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  $ smartlog
  @  8071ade9a0b0 public 'new commit'  remote/main
  │
  o  eb9c16dd0f62 public 'base_commit'
  

  $ echo b > a && sl commit -m "newer commit"
  $ sl push --to main
  pushing rev 9430ba18cb53 to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 changeset
  pushrebasing stack (8071ade9a0b0, 9430ba18cb53] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 9430ba18cb53

Back to clone 1
  $ cd "$TESTTMP/client1"
  $ sl pull
  pulling from mono:repo
  imported commit graph for 1 commit (1 segment)
  $ smartlog
  o  9430ba18cb53 public 'newer commit'  remote/main
  │
  @  8071ade9a0b0 public 'new commit'
  │
  o  eb9c16dd0f62 public 'base_commit'
  

  $ sl up remote/main
  1 files updated, 0 files merged, 0 files removed, 0 files unresolved

Clone 2 gets both new commits
  $ cd "$TESTTMP/client2"
  $ sl pull
  pulling from mono:repo
  imported commit graph for 2 commits (1 segment)
  $ smartlog
  o  9430ba18cb53 public 'newer commit'  remote/main
  │
  o  8071ade9a0b0 public 'new commit'
  │
  @  eb9c16dd0f62 public 'base_commit'
  
