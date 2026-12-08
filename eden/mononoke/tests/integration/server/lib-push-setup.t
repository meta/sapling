# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

Shared setup for push tests: a local deployment with one repo, repo, holding
A-B-C with main at C, the SLAPI server up, and a clone of repo
that pushes over SLAPI as the current directory. Pushrebase keeps commit
dates, so rebased commits have stable hashes. Included by test-*.t files.

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode config set -R repo repo_config.pushrebase.rewritedates=false
  set repo_config.pushrebase.rewritedates in the RepoSpec for repo
  $ testtool_drawdag -R repo --derive-all <<'EOF'
  > A-B-C
  > # bookmark: C main
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658
  C=e32a1e342cdb1e38e88466b4c1a01ae9f410024017aa21dc0a1c5da6b3963bf2
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

  $ sl clone -q mono:repo repo
  $ cd repo
