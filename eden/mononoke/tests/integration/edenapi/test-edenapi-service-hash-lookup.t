# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible

Set up a local deployment with one repo.
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)

Initialize test repo.
  $ testtool_drawdag -R repo --print-hg-hashes <<EOF
  > D   F
  > |   |
  > C   E
  >  \ /
  >   B
  >   |
  >   A
  > # bookmark: D main
  > EOF
  A=20ca2a4749a439b459125ef0f6a4f26e88ee7538
  B=80521a640a0c8f51dcc128c2658b224d595840ac
  C=d3b399ca8757acdb81c3681b052eb978db6768d8
  D=74dbcd84493ad579ee26bb326c4272983098f69c
  E=a66a30bed387971d9b4505eff1d9599dc16c141a
  F=d6e9a5359dcbb3b00616ebba901199b45d039851

Start up SaplingRemoteAPI server.
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ sl clone -q mono:repo repo
  $ cd repo

Look up hash prefixes: 'd' finds C and F, a full hash finds that commit, the
empty prefix finds every commit and 'ffff' finds none.
  $ sl debugapi -e hashlookup -i "[\"d\", \"$A\", \"\", \"ffff\"]"
  [{"hgids": [bin("d3b399ca8757acdb81c3681b052eb978db6768d8"),
              bin("d6e9a5359dcbb3b00616ebba901199b45d039851")],
    "request": {"InclusiveRange": [bin("d000000000000000000000000000000000000000"),
                                   bin("dfffffffffffffffffffffffffffffffffffffff")]}},
   {"hgids": [bin("20ca2a4749a439b459125ef0f6a4f26e88ee7538")],
    "request": {"InclusiveRange": [bin("20ca2a4749a439b459125ef0f6a4f26e88ee7538"),
                                   bin("20ca2a4749a439b459125ef0f6a4f26e88ee7538")]}},
   {"hgids": [bin("20ca2a4749a439b459125ef0f6a4f26e88ee7538"),
              bin("74dbcd84493ad579ee26bb326c4272983098f69c"),
              bin("80521a640a0c8f51dcc128c2658b224d595840ac"),
              bin("a66a30bed387971d9b4505eff1d9599dc16c141a"),
              bin("d3b399ca8757acdb81c3681b052eb978db6768d8"),
              bin("d6e9a5359dcbb3b00616ebba901199b45d039851")],
    "request": {"InclusiveRange": [bin("0000000000000000000000000000000000000000"),
                                   bin("ffffffffffffffffffffffffffffffffffffffff")]}},
   {"hgids": [],
    "request": {"InclusiveRange": [bin("ffff000000000000000000000000000000000000"),
                                   bin("ffffffffffffffffffffffffffffffffffffffff")]}}]
