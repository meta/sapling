# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

Monolode smoke test: the 26 Oct startup spike, automated. Creates a local
deployment, starts the servers, derives all data for a Mercurial repo, and
exercises the Sapling (and, in fbcode builds, SCS) clients against it.
This is the drift detector for the derived-data preset in
src/config.rs: if a type stops deriving, `testtool drawdag
--derive-all` is what fails.

Setup stages the Buck-built binaries and resolves certs/knobs:

  $ . "$TESTDIR/setup.sh"

Create the local deployment and a Mercurial repo:

  $ monolode init deployment --bin-dir bins --certs-dir "$CERTS" --just-knobs "$KNOBS" --deployment smoke
  created local deployment */deployment (deployment smoke, binaries: bin-dir) (glob)

  $ monolode create-repo repo --hg
  created repo repo (id 1)

  $ monolode create-repo gitrepo --git
  created repo gitrepo (id 2)

Start the SLAPI and SCS servers:

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

  $ monolode start scs
  scs server is up at * (pid *) (glob)

Derive everything: catches derived-data preset drift.

  $ monolode testtool drawdag -R repo --derive-all <<'EOF'
  > A-B
  > # bookmark: B main
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658

Clone with Sapling, commit, and pushrebase to main:

  $ monolode clone repo clone 2>/dev/null
  Cloning repo into */clone (glob)
  Checking out 'main'
  2 files updated

  $ cd clone
  $ echo "hello from the smoke test" > file.txt
  $ sl add file.txt
  $ sl commit -m "smoke test commit" > /dev/null
  $ sl push --to main 2>/dev/null
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 1 tree for upload
  edenapi: uploaded 1 tree
  edenapi: uploaded 1 (commit|changeset) (re)
  pushrebasing stack * to remote bookmark main (glob)
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  * "smoke test commit" (glob)
  updated remote bookmark main to * (glob)
  $ cd ..

Git: seed the refs (with the HEAD symref a plain clone checks out)
before starting the git server, then clone and check the history:

  $ monolode testtool drawdag -R gitrepo --derive-all <<'EOF'
  > A-B
  > # bookmark: B heads/main
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658

  $ monolode admin git-symref -R gitrepo create --symref-name HEAD --ref-name main --ref-type branch
  Symbolic ref HEAD pointing to branch main has been added

  $ monolode start git
  git server is up at * (pid *) (glob)

  $ monolode clone gitrepo gitclone 2>/dev/null

  $ git -C gitclone log --format=%s
  B
  A

LFS and the land service start on request:

  $ monolode start lfs
  lfs server is up at * (pid *) (glob)

  $ monolode start land_service
  land_service server is up at * (pid *) (glob)

Read the commits back through SCS:

  $ monolode scsc log --repo repo -B main
  Commit: * (glob)
  Date: * (glob)
  Author: Monolode Smoke <monolode-smoke@example.com>
  Summary: smoke test commit
  
  Commit: 80521a640a0c8f51dcc128c2658b224d595840ac
  Date: 1970-01-01 00:00:00 +00:00
  Author: author
  Summary: B
  
  Commit: 20ca2a4749a439b459125ef0f6a4f26e88ee7538
  Date: 1970-01-01 00:00:00 +00:00
  Author: author
  Summary: A
  

Shut everything down:

  $ monolode stop slapi
  slapi server stopped

  $ monolode stop scs
  scs server stopped

  $ monolode stop git
  git server stopped

  $ monolode stop lfs
  lfs server stopped

  $ monolode stop land_service
  land_service server stopped
  $ monolode status
  slapi server: down
  scs server: down
  git server: down
  lfs server: down
  land_service server: down
