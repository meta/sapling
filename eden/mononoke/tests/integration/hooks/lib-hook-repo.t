# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

Shared setup for hook tests: a local deployment with one repo, repo, holding
commits a, b and c with main at c. Pushrebase keeps commit dates,
so rebased commits get predictable hashes. Tests include this, register
their hooks, then include lib-hook-client.t.

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode config set -R repo repo_config.pushrebase.rewritedates=false
  set repo_config.pushrebase.rewritedates in the RepoSpec for repo
  $ testtool_drawdag -R repo --derive-all <<'EOF'
  > A-B-C
  > # bookmark: C main
  > # message: A "a"
  > # message: B "b"
  > # message: C "c"
  > EOF
  A=77eb926f235a5ac0053d8f68aeaf7f495f187db872436de4b02f739ff0ee01ac
  B=dc7116a06410b30ccc10edfeffa412cd02557c0a5a53265cbb8c2f3522d76e87
  C=ce8b9595f4291b70b4aa182dff7131d7d322bccedcb87e2c0e4b58c278c43bc6
