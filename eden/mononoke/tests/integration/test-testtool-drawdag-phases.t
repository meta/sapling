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

Derive-all persists phases for publishing-bookmark ancestry while leaving
unpublished descendants and unrelated commits draft.

  $ testtool_drawdag -R repo --derive-all <<'EOF'
  > A-B-C
  > D
  > # bookmark: B main
  > EOF
  A=aa53d24251ff3f54b1b2c29ae02826701b2abeb0079f1bb13b8434b54cd87675
  B=f8c75e41a0c4d29281df765f39de47bca1dcadfdc55ada4ccc2f6df567201658
  C=e32a1e342cdb1e38e88466b4c1a01ae9f410024017aa21dc0a1c5da6b3963bf2
  D=4879da21c6ce6b7771bbc5b53c5aa13689b4117e7f9361364e15285a8616b076

Read persisted phases without deriving them in the assertion.

  $ admin phases -R repo list-public | sort > actual_public
  $ printf '%s\n' "$A" "$B" | sort > expected_public
  $ diff -u expected_public actual_public
