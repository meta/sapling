# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

Shared setup for SCS tests: a local deployment (from the binaries the
test runner staged) with one repo, test/repo, and the SCS server up.
Included by test-*.t files; also runnable standalone.

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo test/repo --hg
  created repo test/repo (id 1)
  $ monolode start scs
  scs server is up at * (pid *) (glob)
