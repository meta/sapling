# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

Pilot for Monolode-driven integration tests: a git-personality repo
created, seeded and served entirely through monolode, then cloned with
a plain git client.

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)

Seed the refs before starting the git server (create-repo pointed HEAD
at main, so a plain clone checks it out):

  $ testtool_drawdag -R repo --derive-all <<'EOF'
  > A-B
  > # bookmark: B heads/main
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658

  $ monolode start git
  git server is up at * (pid *) (glob)

  $ monolode clone repo gitclone 2>/dev/null

  $ git -C gitclone log --format=%s
  B
  A

  $ monolode stop git
  git server stopped
