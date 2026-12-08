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

Populate test repo
  $ testtool_drawdag -R repo --print-hg-hashes << EOF
  >   E
  >   |
  >   D
  >   |
  >   C
  >   |
  >   B
  >   |
  >   A
  > # bookmark: C main
  > # bookmark: E to_delete
  > EOF
  A=20ca2a4749a439b459125ef0f6a4f26e88ee7538
  B=80521a640a0c8f51dcc128c2658b224d595840ac
  C=d3b399ca8757acdb81c3681b052eb978db6768d8
  D=74dbcd84493ad579ee26bb326c4272983098f69c
  E=2576855b2ced4f17d5cf3daa80dd1b9d4b35ddce

Start up SaplingRemoteAPI server.
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)

Clone the repo, pulling the bookmarks the test changes
  $ sl clone -q mono:repo repo2
  $ cd repo2
  $ setconfig remotenames.selectivepulldefault=main,to_delete,create_bookmark

Test move bookmark
  $ sl debugapi -e setbookmark -i "'main'" -i "'$E'" -i "'$C'"
  {"data": {"Ok": None}}

Inspect results
  $ sl pull -q
  $ sl log -G -T '{node} {desc} {remotenames}\n' -r "all()"
  o  2576855b2ced4f17d5cf3daa80dd1b9d4b35ddce E remote/main remote/to_delete
  │
  o  74dbcd84493ad579ee26bb326c4272983098f69c D
  │
  @  d3b399ca8757acdb81c3681b052eb978db6768d8 C
  │
  o  80521a640a0c8f51dcc128c2658b224d595840ac B
  │
  o  20ca2a4749a439b459125ef0f6a4f26e88ee7538 A

Test delete bookmark
  $ sl debugapi -e setbookmark -i "'to_delete'" -i "None" -i "'$E'"
  {"data": {"Ok": None}}

Inspect results
  $ sl pull -q
  $ sl log -G -T '{node} {desc} {remotenames}\n' -r "all()"
  o  2576855b2ced4f17d5cf3daa80dd1b9d4b35ddce E remote/main
  │
  o  74dbcd84493ad579ee26bb326c4272983098f69c D
  │
  @  d3b399ca8757acdb81c3681b052eb978db6768d8 C
  │
  o  80521a640a0c8f51dcc128c2658b224d595840ac B
  │
  o  20ca2a4749a439b459125ef0f6a4f26e88ee7538 A

Test create bookmark
  $ sl debugapi -e setbookmark -i "'create_bookmark'" -i "'$B'" -i "None"
  {"data": {"Ok": None}}

Inspect results
  $ sl pull -q
  $ sl log -G -T '{node} {desc} {remotenames}\n' -r "all()"
  o  2576855b2ced4f17d5cf3daa80dd1b9d4b35ddce E remote/main
  │
  o  74dbcd84493ad579ee26bb326c4272983098f69c D
  │
  @  d3b399ca8757acdb81c3681b052eb978db6768d8 C
  │
  o  80521a640a0c8f51dcc128c2658b224d595840ac B remote/create_bookmark
  │
  o  20ca2a4749a439b459125ef0f6a4f26e88ee7538 A

Test bookmark failure (empty from and to)
  $ sl debugapi -e setbookmark -i "'main'" -i "None" -i "None"
  {"data": {"Err": {"code": 0,
                    "message": "invalid SetBookmarkRequest, must specify at least one of 'to' or 'from'"}}}

Test move bookmark failure (invalid from)
  $ sl debugapi -e setbookmark -i "'main'" -i "'$D'" -i "'$C'"
  {"data": {"Err": {"code": 0,
                    "message": "invalid request: Bookmark transaction failed"}}}

Inspect results
  $ sl pull -q
  $ sl log -G -T '{node} {desc} {remotenames}\n' -r "all()"
  o  2576855b2ced4f17d5cf3daa80dd1b9d4b35ddce E remote/main
  │
  o  74dbcd84493ad579ee26bb326c4272983098f69c D
  │
  @  d3b399ca8757acdb81c3681b052eb978db6768d8 C
  │
  o  80521a640a0c8f51dcc128c2658b224d595840ac B remote/create_bookmark
  │
  o  20ca2a4749a439b459125ef0f6a4f26e88ee7538 A

Test delete bookmark failure (invalid from)
  $ sl debugapi -e setbookmark -i "'create_bookmark'" -i "None" -i "'$D'"
  {"data": {"Err": {"code": 0,
                    "message": "invalid request: Bookmark transaction failed"}}}

Inspect results
  $ sl pull -q
  $ sl log -G -T '{node} {desc} {remotenames}\n' -r "all()"
  o  2576855b2ced4f17d5cf3daa80dd1b9d4b35ddce E remote/main
  │
  o  74dbcd84493ad579ee26bb326c4272983098f69c D
  │
  @  d3b399ca8757acdb81c3681b052eb978db6768d8 C
  │
  o  80521a640a0c8f51dcc128c2658b224d595840ac B remote/create_bookmark
  │
  o  20ca2a4749a439b459125ef0f6a4f26e88ee7538 A

Test create bookmark failure (already exists)
  $ sl debugapi -e setbookmark -i "'create_bookmark'" -i "'$D'" -i "None"
  {"data": {"Err": {"code": 0,
                    "message": "invalid request: Bookmark transaction failed"}}}

Inspect results
  $ sl pull -q
  $ sl log -G -T '{node} {desc} {remotenames}\n' -r "all()"
  o  2576855b2ced4f17d5cf3daa80dd1b9d4b35ddce E remote/main
  │
  o  74dbcd84493ad579ee26bb326c4272983098f69c D
  │
  @  d3b399ca8757acdb81c3681b052eb978db6768d8 C
  │
  o  80521a640a0c8f51dcc128c2658b224d595840ac B remote/create_bookmark
  │
  o  20ca2a4749a439b459125ef0f6a4f26e88ee7538 A
