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
  $ testtool_drawdag -R repo <<'EOF'
  > A-B-C
  > # bookmark: C main
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658
  C=e32a1e342cdb1e38e88466b4c1a01ae9f410024017aa21dc0a1c5da6b3963bf2

Check that SQL reads still work with readonly storage
  $ admin --with-readonly-storage=true bookmarks -R repo log main
  * (main) e32a1e342cdb1e38e88466b4c1a01ae9f410024017aa21dc0a1c5da6b3963bf2 testmove * (glob)

Check that SQL writes are blocked by readonly storage
  $ admin --with-readonly-storage=true bookmarks -R repo set another $B
  Creating publishing bookmark another at f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658
  Error: While executing InsertBookmarksImpl query
  
  Caused by:
      0: attempt to write a readonly database
      1: Error code 8: attempt to write a readonly database
  [1]

Check that the bookmark was not created
  $ admin bookmarks -R repo get another
  (not set)
