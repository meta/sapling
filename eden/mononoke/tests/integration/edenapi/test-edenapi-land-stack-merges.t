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
  $ monolode config set -R repo repo_config.pushrebase.rewritedates=false
  set repo_config.pushrebase.rewritedates in the RepoSpec for repo

Populate test repo. M merges the draft branch D-E into C, and master has moved
on to X. The release branch R is public, and S is a draft commit on it.
  $ testtool_drawdag -R repo --print-hg-hashes << EOF
  > X M
  > |/|
  > C E
  > | |
  > | D
  > |/
  > B S
  > | |
  > | R
  > |/
  > A
  > # bookmark: X main
  > # bookmark: R release
  > EOF
  A=20ca2a4749a439b459125ef0f6a4f26e88ee7538
  B=80521a640a0c8f51dcc128c2658b224d595840ac
  C=d3b399ca8757acdb81c3681b052eb978db6768d8
  D=66b90ab43bf12b5fa49c4940eaaf3edd70ae02ea
  E=c3ec762600b18757898ea4dbae0359ee7e55aec9
  M=18e91daf45943589b0197acf365a2165846c60e3
  R=9319d9bdb2e898d562608a084576ccaa77f5d409
  S=89fc2ef4030447c9c0f820bfef29008576ee019e
  X=3938f7d573414886e4383cea17634d5213ca4fe3

Start up SaplingRemoteAPI server.
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ sl clone -q mono:repo repo
  $ cd repo
  $ sl pull -q -r $M -r $S
  $ sl log -r $M -T '{p1node} {p2node}\n'
  d3b399ca8757acdb81c3681b052eb978db6768d8 c3ec762600b18757898ea4dbae0359ee7e55aec9

`base` must be the merge base of the head and the bookmark, which for M is C.
B is rejected:
  $ sl debugapi -e landstack -i "'main'" -i "'$M'" -i "'$B'"
  {"data": {"Err": {"code": 0,
                    "message": "invalid request: bookmark 'main' has moved incompatibly with this push: the merge base of 'main' and 18e91daf45943589b0197acf365a2165846c60e3 is d3b399ca8757acdb81c3681b052eb978db6768d8, but the push is based on 80521a640a0c8f51dcc128c2658b224d595840ac. Pull and retry"}}}

With C, only M descends from the base, so only M is rebased. D and E land
unchanged as its second parent:
  $ sl debugapi -e landstack -i "'main'" -i "'$M'" -i "'$C'"
  {"data": {"Ok": {"new_head": bin("eb2adec8ae8409210514216dec3122b30daf7232"),
                   "old_to_new_hgids": {bin("18e91daf45943589b0197acf365a2165846c60e3"): bin("eb2adec8ae8409210514216dec3122b30daf7232")}}}}

  $ sl pull -q
  $ sl log -G -T '{desc} {remotenames}\n' -r "sort(all(),topo)"
  o    M
  ├─╮
  │ │ o  M remote/main
  │ ╭─┤
  │ o │  E
  │ │ │
  │ o │  D
  │ │ │
  │ │ @  X
  ├───╯
  o │  C
  ├─╯
  o  B
  │
  │ o  S
  │ │
  │ o  R
  ├─╯
  o  A
  $ sl log -r main -T '{p1node} {p2node}\n'
  3938f7d573414886e4383cea17634d5213ca4fe3 c3ec762600b18757898ea4dbae0359ee7e55aec9
  $ sl files -r main
  A
  B
  C
  D
  E
  M
  X

A head that is already on the bookmark leaves nothing to land:
  $ sl debugapi -e landstack -i "'main'" -i "'$X'" -i "'$X'"
  {"data": {"Err": {"code": 0,
                    "message": "invalid request: nothing to land: 3938f7d573414886e4383cea17634d5213ca4fe3 is already an ancestor of 'main'"}}}

S is on the release branch. Its merge base with master is A, and landing from
there would rebase R, which is public:
  $ sl debugapi -e landstack -i "'main'" -i "'$S'" -i "'$A'"
  {"data": {"Err": {"code": 0,
                    "message": "invalid request: cannot rebase public commits: 9319d9bdb2e898d562608a084576ccaa77f5d409"}}}

Based on R instead, the push is rejected as not based on the merge base:
  $ sl debugapi -e landstack -i "'main'" -i "'$S'" -i "'$R'"
  {"data": {"Err": {"code": 0,
                    "message": "invalid request: bookmark 'main' has moved incompatibly with this push: the merge base of 'main' and 89fc2ef4030447c9c0f820bfef29008576ee019e is 20ca2a4749a439b459125ef0f6a4f26e88ee7538, but the push is based on 9319d9bdb2e898d562608a084576ccaa77f5d409. Pull and retry"}}}
