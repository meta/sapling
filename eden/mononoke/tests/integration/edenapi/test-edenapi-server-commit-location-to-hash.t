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
  $ testtool_drawdag -R repo --print-hg-hashes <<'EOF'
  > COMMIT_1-COMMIT_2-COMMIT_B1-COMMIT_MERGE-COMMIT_M1
  >                  \          /
  >                   COMMIT_B2-
  > # modify: COMMIT_1 "test.txt" "my commit message\n"
  > # modify: COMMIT_2 "copy.txt" "my commit message\n"
  > # modify: COMMIT_B1 "test2.txt" "this is the second file\n"
  > # modify: COMMIT_B2 "test.txt" "this is the first file\n"
  > # modify: COMMIT_MERGE "test.txt" "this is the first file\n"
  > # modify: COMMIT_M1 "test3.txt" "third file\n"
  > # message: COMMIT_1 "add test.txt"
  > # message: COMMIT_2 "copy test.txt to test2.txt"
  > # message: COMMIT_B1 "update test2.txt"
  > # message: COMMIT_B2 "update test.txt"
  > # message: COMMIT_MERGE "merge commit!!!"
  > # message: COMMIT_M1 "add test3.txt"
  > # bookmark: COMMIT_M1 main
  > EOF
  COMMIT_1=2c73711572dcc5fba150bc86885bed40a3950176
  COMMIT_2=87d56d8162fe716b567ccf245ad56fa9a90b5069
  COMMIT_B1=356dd8c2d65699b1b43e2be32547e33c80dca639
  COMMIT_B2=ced872fe2fc04ab9ef94b9e9f58add06b28eaa7a
  COMMIT_M1=f7f6441c38d53c4b0fca939e03428d5c775386d6
  COMMIT_MERGE=5eb8a5d65190848c43eef4bd49680de972c14472

Start up SaplingRemoteAPI server.
  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ sl clone -q mono:repo repo
  $ cd repo

Prepare request.
  $ cat > req <<EOF
  > [
  >   ("$COMMIT_B1", 1, 2),
  >   ("$COMMIT_B1", 2, 1),
  >   ("$COMMIT_M1", 1, 1),
  > ]
  > EOF

Check files in response.
  $ sl debugapi -e commitlocationtohash -f req --sort
  [{"count": 2,
    "hgids": [bin("87d56d8162fe716b567ccf245ad56fa9a90b5069"),
              bin("2c73711572dcc5fba150bc86885bed40a3950176")],
    "location": {"distance": 1,
                 "descendant": bin("356dd8c2d65699b1b43e2be32547e33c80dca639")}},
   {"count": 1,
    "hgids": [bin("2c73711572dcc5fba150bc86885bed40a3950176")],
    "location": {"distance": 2,
                 "descendant": bin("356dd8c2d65699b1b43e2be32547e33c80dca639")}},
   {"count": 1,
    "hgids": [bin("5eb8a5d65190848c43eef4bd49680de972c14472")],
    "location": {"distance": 1,
                 "descendant": bin("f7f6441c38d53c4b0fca939e03428d5c775386d6")}}]
