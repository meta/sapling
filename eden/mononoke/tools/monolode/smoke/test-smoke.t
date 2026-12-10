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

A git repo for gitimport, created before the git server starts: the
server reads a repo's symrefs once, when it loads the repo.

  $ monolode create-repo imported --git
  created repo imported (id 3)

Start the SLAPI and SCS servers:

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

  $ monolode start scs
  scs server is up at * (pid *) (glob)

A RepoSpec change reaches the running servers before `config set --wait`
returns:

  $ monolode config set -R repo repo_config.pushrebase.rewritedates=false --wait
  set repo_config.pushrebase.rewritedates in the RepoSpec for repo
  slapi: reloaded config
  scs: reloaded config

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

Commit cloud: a draft in one clone reaches a second clone through the
workspace:

  $ cd clone
  $ sl cloud join > /dev/null 2>&1
  $ echo "draft" > draft.txt
  $ sl add draft.txt
  $ sl commit -m "smoke draft" > /dev/null
  $ sl cloud sync > /dev/null 2>&1
  $ cd ..
  $ monolode clone repo clone2 > /dev/null 2>&1
  $ cd clone2
  $ sl cloud join > /dev/null 2>&1
  $ sl log -r "draft()" -T "{desc}\n"
  smoke draft
  $ cd ..

A plain `sl clone` works through the config for every repo:

  $ sl --configfile "$MONOLODE_DIR/client/saplingrc" clone mono:repo clone3 2>/dev/null
  Cloning repo into */clone3 (glob)
  Checking out 'main'
  3 files updated
  $ cd clone3
  $ sl pull
  pulling from mono:repo
  $ sl log -r main -T "{desc}\n"
  smoke test commit
  $ cd ..

Git: seed the refs before starting the git server (create-repo pointed
HEAD at main, so a plain clone checks it out), then clone and check the
history:

  $ monolode testtool drawdag -R gitrepo --derive-all <<'EOF'
  > A-B
  > # bookmark: B heads/main
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658

  $ monolode start git
  git server is up at * (pid *) (glob)

  $ monolode clone gitrepo gitclone 2>/dev/null

  $ git -C gitclone log --format=%s
  B
  A

gitimport fills the second git repo from a local git repo; the running git
server serves the imported refs at once:

  $ git init -q -b main origin
  $ echo one > origin/file
  $ git -C origin add file
  $ git -C origin -c user.name=smoke -c user.email=smoke@example.com commit -q -m "first import"
  $ monolode gitimport -R imported --generate-bookmarks "$PWD/origin" full-repo 2>&1 | grep -o 'Ref: "refs/heads/main"'
  Ref: "refs/heads/main"
  $ monolode clone imported importclone 2>/dev/null
  $ git -C importclone log --format=%s
  first import

gitexport writes a path's history from the Mercurial repo, up to the derived
commit B, as a git bundle:

  $ monolode gitexport -R repo -i f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658 -p B -o "$PWD/exported.bundle" --log-level WARN
  $ git -c transfer.bundleURI=false clone -q exported.bundle exported
  $ git -C exported log --format=%s
  B

LFS and the land service start on request:

  $ monolode start lfs
  lfs server is up at * (pid *) (glob)
  $ monolode debug reload config
  slapi: reloaded config
  scs: reloaded config
  git: reloaded config
  lfs: reloaded config

While its killswitch is on, the LFS server applies no config changes, and a
reload says so:

  $ monolode knobs set scm/mononoke:lfs_server_disable_config_reconcile true --wait
  set scm/mononoke:lfs_server_disable_config_reconcile (bools)
  slapi: reloaded knobs
  scs: reloaded knobs
  git: reloaded knobs
  lfs: reloaded knobs
  $ monolode debug reload config
  Error: lfs: config: Repo config reloading is switched off by scm/mononoke:lfs_server_disable_config_reconcile
  [1]
  $ monolode knobs set scm/mononoke:lfs_server_disable_config_reconcile false --wait
  set scm/mononoke:lfs_server_disable_config_reconcile (bools)
  slapi: reloaded knobs
  scs: reloaded knobs
  git: reloaded knobs
  lfs: reloaded knobs
  $ monolode debug reload config
  slapi: reloaded config
  scs: reloaded config
  git: reloaded config
  lfs: reloaded config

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

  $ monolode stop
  slapi server stopped
  scs server stopped
  git server stopped
  lfs server stopped
  land_service server stopped
  $ monolode status
  slapi server: down
  scs server: down
  git server: down
  lfs server: down
  land_service server: down
