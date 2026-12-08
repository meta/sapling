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

Check filestore store & fetch

  $ echo foo > "$TESTTMP/blob"

  $ admin filestore -R repo store "$TESTTMP/blob"
  Wrote 2ff003c268263a870defffe9afdccd3a72e501bbd892f24cac7ca944ac240eb1 (4 bytes)

  $ admin filestore -R repo fetch -i 2ff003c268263a870defffe9afdccd3a72e501bbd892f24cac7ca944ac240eb1
  foo
